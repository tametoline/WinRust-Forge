#![allow(unsafe_op_in_unsafe_fn)]
//! A Windows 11 style file-operation dialog for background jobs (copy, move, delete, packing, unpacking).
//! Multiple concurrent jobs each get their own cascaded window so starting a 2nd move while a 1st is running
//! shows both operations independently with their own progress bar, speed, remaining time, Pause/Resume, and Cancel.
use super::*;
mod panel;
use panel::{Action, Panel};
mod paint;
use paint::{draw_button, hit, paint};
use std::{
    cell::RefCell,
    collections::HashMap,
    mem::zeroed,
    ptr,
    sync::Mutex,
    time::{Duration, Instant},
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::{
    Foundation::{HWND, LRESULT, RECT},
    Graphics::Gdi::{GetSysColorBrush, InvalidateRect},
    UI::{
        Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent},
        WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetWindowRect,
            HWND_NOTOPMOST, HWND_TOPMOST, IDC_ARROW, IsIconic, IsWindow, KillTimer, LoadCursorW, LoadIconW, MSG,
            PostMessageW, PostQuitMessage, RegisterClassW, SPI_GETWORKAREA, SW_RESTORE, SW_SHOW, SWP_NOACTIVATE,
            SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow,
            SystemParametersInfoW, TranslateMessage, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN,
            WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_PAINT, WM_TIMER, WNDCLASSW, WS_CAPTION, WS_EX_APPWINDOW,
            WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU,
        },
    },
};

const CLASS: &str = "RxProgress";
const PROGRESS_STYLE: u32 = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
const TIMER: usize = 1;
const POLL_MS: u32 = 100; // polling interval while a job runs
const SHOW_DELAY_MS: u64 = 400; // Windows 11-style delay: quick copies, moves, and deletes finish without flashing a popup
const LINGER_MS: u64 = 250; // once shown, the completed state stays this long before the window closes itself
const WM_MOUSELEAVE: u32 = 0x02A3; // not exported under the enabled features
const WM_JOB_ENDED: u32 = 0x8000 + 0x51; // posted by a job's worker when it finishes, so the dialog does not wait for its timer

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RevealAction {
    /// Job finished before the dialog ever appeared: close silently with no linger.
    CloseSilently,
    /// Grace period elapsed or an interactive prompt (e.g. file-in-use) appeared: show now.
    RevealNow,
    /// Still within the grace window with no interactive prompt: keep hidden.
    StayHidden,
    /// Already visible: follow the normal live-paint and post-completion linger lifecycle.
    Visible,
}

fn reveal_action(shown: bool, done: bool, has_panel: bool, elapsed: Duration) -> RevealAction {
    if shown {
        RevealAction::Visible
    } else if done {
        RevealAction::CloseSilently
    } else if has_panel || elapsed >= Duration::from_millis(SHOW_DELAY_MS) {
        RevealAction::RevealNow
    } else {
        RevealAction::StayHidden
    }
}

#[derive(Clone)]
struct Snap {
    what: String,
    mode: String,
    current: String,
    files: u64,
    total_files: u64,
    bytes: u64,
    total_bytes: u64,
    pct: u32,
    done: bool,
    failed: bool,
    cancelled: bool,
    paused: bool,
    finalizing: bool,
    speed: u64,
    eta: Option<u64>,
    panel: Option<Panel>,
}

struct WinState {
    job_id: u64,
    snap: Snap,
    hover: Action,
    tracking: bool,
    created_at: Instant,
    shown: bool,
    done_at: Option<Instant>,
}

// Worker threads look up their own dialog HWND by job_id to wake it immediately on completion.
static JOB_HWNDS: Mutex<Option<HashMap<u64, isize>>> = Mutex::new(None);
thread_local! {
    static WINDOWS: RefCell<HashMap<isize, WinState>> = RefCell::new(HashMap::new());
}

fn with_job_hwnds<R>(f: impl FnOnce(&mut HashMap<u64, isize>) -> R) -> R {
    let mut g = JOB_HWNDS.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(HashMap::new))
}

fn snap_of(hw: HWND) -> Option<Snap> {
    WINDOWS.with_borrow(|m| m.get(&(hw as isize)).map(|w| w.snap.clone()))
}

fn hover_of(hw: HWND) -> Action {
    WINDOWS.with_borrow(|m| m.get(&(hw as isize)).map_or(Action::None, |w| w.hover))
}

/// Raises the dialog in front of the current foreground window without leaving it always-on-top.
unsafe fn bring_to_front(h: HWND) {
    SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    SetWindowPos(h, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
    SetForegroundWindow(h);
}

#[cfg(test)]
fn reuse_show_cmd(iconic: bool) -> i32 {
    if iconic { SW_RESTORE } else { SW_SHOW }
}

/// Computes a cascaded `(x, y)` inside `work` so concurrent progress windows don't sit directly on top of each other.
fn cascade_pos(work: RECT, ww: i32, wh: i32, step: i32, occupied: &[(i32, i32)]) -> (i32, i32) {
    let base_x = (work.right - work.left - ww) / 2 + work.left;
    let base_y = (work.bottom - work.top - wh) / 2 + work.top;
    let max_x = (work.right - ww).max(work.left);
    let max_y = (work.bottom - wh).max(work.top);
    let step = step.max(16);
    for slot in 0..16 {
        let mut x = base_x + slot * step;
        let mut y = base_y + slot * step;
        if x > max_x || y > max_y {
            let wrap = (slot % 6) * step;
            x = (work.left + step + wrap).clamp(work.left, max_x);
            y = (work.top + step + wrap).clamp(work.top, max_y);
        }
        if !occupied.iter().any(|&(ox, oy)| (ox - x).abs() < step / 2 && (oy - y).abs() < step / 2) {
            return (x, y);
        }
    }
    (base_x.clamp(work.left, max_x), base_y.clamp(work.top, max_y))
}

/// Creates a dedicated progress window for `job_id`, kept hidden for `SHOW_DELAY_MS`
/// so quick operations complete silently without flashing a dialog or stealing focus.
pub(super) unsafe fn show(job_id: u64, what: &str) -> bool {
    let inst = GetModuleHandleW(ptr::null());
    let cls = w(CLASS);
    RegisterClassW(&WNDCLASSW {
        lpfnWndProc: Some(proc),
        hInstance: inst,
        lpszClassName: cls.as_ptr(),
        hCursor: LoadCursorW(0 as _, IDC_ARROW),
        hIcon: LoadIconW(inst, 1 as _),
        hbrBackground: GetSysColorBrush(1) as _,
        ..std::mem::zeroed()
    });
    let (ww, wh) = (ui::sc(500), ui::sc(236));
    let mut rc: RECT = zeroed();
    SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut rc as *mut _ as _, 0);
    let (x, y) = cascade_pos(rc, ww, wh, ui::sc(34), &[]);
    let hw = CreateWindowExW(
        WS_EX_APPWINDOW,
        cls.as_ptr(),
        w(what).as_ptr(),
        PROGRESS_STYLE,
        x,
        y,
        ww,
        wh,
        0 as _,
        0 as _,
        inst,
        ptr::null(),
    );
    if hw.is_null() { return false; }
    let snap = Snap {
        what: what.to_string(),
        mode: String::new(),
        current: String::new(),
        files: 0,
        total_files: 0,
        bytes: 0,
        total_bytes: 0,
        pct: 0,
        done: false,
        failed: false,
        cancelled: false,
        paused: false,
        finalizing: false,
        speed: 0,
        eta: None,
        panel: None,
    };
    WINDOWS.with_borrow_mut(|m| {
        m.insert(
            hw as isize,
            WinState {
                job_id,
                snap,
                hover: Action::None,
                tracking: false,
                created_at: Instant::now(),
                shown: false,
                done_at: None,
            },
        );
    });
    with_job_hwnds(|m| { m.insert(job_id, hw as isize); });
    ui::dark_title(hw);
    if SetTimer(hw, TIMER, POLL_MS, None) == 0 {
        DestroyWindow(hw);
        return false;
    }
    true
}

/// Cascades `hw` against currently visible progress dialogs and reveals it.
unsafe fn reveal(hw: HWND) {
    let mut cur: RECT = zeroed();
    let (ww, wh) = if GetWindowRect(hw, &mut cur) != 0 && cur.right > cur.left && cur.bottom > cur.top {
        (cur.right - cur.left, cur.bottom - cur.top)
    } else {
        (ui::sc(500), ui::sc(236))
    };
    let mut work: RECT = zeroed();
    SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut _ as _, 0);
    let occupied: Vec<(i32, i32)> = WINDOWS.with_borrow(|m| {
        m.iter()
            .filter_map(|(&raw, st)| {
                if raw == hw as isize || !st.shown { return None; }
                let h = raw as HWND;
                if IsWindow(h) == 0 || IsIconic(h) != 0 { return None; }
                let mut r: RECT = zeroed();
                (GetWindowRect(h, &mut r) != 0).then_some((r.left, r.top))
            })
            .collect()
    });
    let (x, y) = cascade_pos(work, ww, wh, ui::sc(34), &occupied);
    SetWindowPos(hw, ptr::null_mut(), x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    WINDOWS.with_borrow_mut(|m| {
        if let Some(w) = m.get_mut(&(hw as isize)) {
            w.shown = true;
        }
    });
    ShowWindow(hw, SW_SHOW);
    bring_to_front(hw);
}

/// OLE Drop and Undo need an answer before returning to their caller. Keep only
/// `job_id`'s dialog responsive without dispatching another operation in the owner.
pub(super) fn wait_for_result(job_id: u64, finished: impl Fn() -> bool) {
    let hw = with_job_hwnds(|m| m.get(&job_id).copied().unwrap_or(0)) as HWND;
    unsafe {
        let mut msg = MSG::default();
        while !finished() && IsWindow(hw) != 0 {
            let got = GetMessageW(&mut msg, hw, 0, 0);
            if got < 0 && IsWindow(hw) != 0 { // one failed call at a UAC prompt (#1533) must not cancel the copy
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            }
            if got <= 0 {
                jobs::cancel_job(job_id);
                if got == 0 { PostQuitMessage(msg.wParam as i32); }
                break;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Called from a job's worker thread when job `job_id` is over: wakes its dialog at once.
pub(super) unsafe fn job_ended(job_id: u64) {
    let h = with_job_hwnds(|m| m.get(&job_id).copied().unwrap_or(0)) as HWND;
    if !h.is_null() {
        PostMessageW(h, WM_JOB_ENDED, 0, 0);
    }
}

/// Refresh the snapshot for dialog `hw` from its job; once the job is gone, latch its final state.
unsafe fn tick(hw: HWND) -> bool {
    let Some((job_id, previous)) = WINDOWS.with_borrow_mut(|m| {
        let w = m.get_mut(&(hw as isize))?;
        Some((w.job_id, w.snap.panel.take()))
    }) else {
        return false;
    };
    if let Some(s) = jobs::progress_of(job_id) {
        let expanded = s.notice.is_some();
        let resize = expanded != previous.is_some();
        let panel_changed = previous.as_ref().map(|p| &p.notice) != s.notice.as_ref();
        let mut panel = if panel_changed { s.notice.map(Panel::new) } else { previous };
        let checked = panel.as_mut().is_some_and(Panel::poll_close);
        let changed = WINDOWS.with_borrow_mut(|m| {
            let Some(w) = m.get_mut(&(hw as isize)) else { return false };
            let o = &w.snap;
            let diff = o.pct != s.pct || o.files != s.files || o.bytes != s.bytes || o.done || o.paused != s.paused
                || o.finalizing != s.finalizing || o.eta != s.eta || o.speed != s.speed || o.current != s.current
                || o.mode != s.mode;
            w.snap = Snap {
                what: s.what,
                mode: s.mode,
                current: s.current,
                files: s.files,
                total_files: s.total_files,
                bytes: s.bytes,
                total_bytes: s.total_bytes,
                pct: s.pct,
                done: false,
                failed: false,
                cancelled: false,
                paused: s.paused,
                finalizing: s.finalizing,
                speed: s.speed,
                eta: s.eta,
                panel,
            };
            if panel_changed { w.hover = Action::None; }
            diff
        });
        if resize { panel::resize(hw, expanded); }
        changed || panel_changed || checked
    } else {
        if previous.is_some() { panel::resize(hw, false); }
        let fin = jobs::finished_of(job_id);
        WINDOWS.with_borrow_mut(|m| {
            let Some(w) = m.get_mut(&(hw as isize)) else { return false };
            if w.snap.done { return false; }
            let (cancelled, failed) = if let Some(f) = fin {
                w.snap.what = f.snap.what;
                w.snap.mode = f.snap.mode;
                w.snap.files = f.snap.files;
                w.snap.total_files = f.snap.total_files;
                w.snap.bytes = f.snap.bytes;
                w.snap.total_bytes = f.snap.total_bytes;
                w.snap.pct = f.snap.pct;
                (f.cancelled, f.failed)
            } else {
                (false, false)
            };
            w.snap.done = true;
            w.snap.finalizing = false;
            if cancelled { w.snap.cancelled = true; }
            else if failed { w.snap.failed = true; }
            else { w.snap.pct = 100; }
            w.snap.paused = false;
            w.snap.current.clear();
            w.snap.eta = None;
            w.snap.speed = 0;
            true
        })
    }
}

/// Refreshes dialog `hw` from its job: closes silently if finished before being revealed,
/// reveals once `SHOW_DELAY_MS` elapses or a conflict prompt appears, and lingers `LINGER_MS`
/// once shown so the user sees the completed state.
unsafe fn refresh(hw: HWND) {
    let dirty = tick(hw);
    let state = WINDOWS.with_borrow(|m| {
        m.get(&(hw as isize)).map(|w| (w.shown, w.snap.done, w.snap.panel.is_some(), w.created_at.elapsed()))
    });
    let Some((shown, done, has_panel, elapsed)) = state else { return; };
    match reveal_action(shown, done, has_panel, elapsed) {
        RevealAction::CloseSilently => {
            DestroyWindow(hw);
            return;
        }
        RevealAction::StayHidden => return,
        RevealAction::RevealNow => {
            reveal(hw);
            InvalidateRect(hw, ptr::null(), 0);
        }
        RevealAction::Visible => {
            if dirty {
                InvalidateRect(hw, ptr::null(), 0);
            }
        }
    }
    let done_since = WINDOWS.with_borrow_mut(|m| {
        let w = m.get_mut(&(hw as isize))?;
        if !w.snap.done { return None; }
        Some(*w.done_at.get_or_insert_with(Instant::now))
    });
    if let Some(since) = done_since {
        let linger = Duration::from_millis(LINGER_MS);
        let elapsed = since.elapsed();
        if elapsed >= linger {
            DestroyWindow(hw);
        } else {
            SetTimer(hw, TIMER, (linger - elapsed).as_millis().max(1) as u32, None);
        }
    }
}

unsafe extern "system" fn proc(hw: HWND, msg: u32, wp: usize, lp: isize) -> LRESULT {
    let (x, y) = ((lp & 0xFFFF) as i16 as i32, ((lp >> 16) & 0xFFFF) as i16 as i32);
    match msg {
        WM_PAINT => { paint(hw); 0 }
        WM_ERASEBKGND => 1,
        WM_TIMER | WM_JOB_ENDED => { refresh(hw); 0 }
        WM_MOUSEMOVE => {
            let h = hit(hw, x, y);
            let (changed, start_track) = WINDOWS.with_borrow_mut(|m| {
                let Some(w) = m.get_mut(&(hw as isize)) else { return (false, false) };
                let changed = std::mem::replace(&mut w.hover, h) != h;
                let start = !std::mem::replace(&mut w.tracking, true);
                (changed, start)
            });
            if changed { InvalidateRect(hw, ptr::null(), 0); }
            if start_track {
                TrackMouseEvent(&mut TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hw,
                    dwHoverTime: 0,
                });
            }
            0
        }
        WM_MOUSELEAVE => {
            let changed = WINDOWS.with_borrow_mut(|m| {
                let Some(w) = m.get_mut(&(hw as isize)) else { return false };
                w.tracking = false;
                std::mem::replace(&mut w.hover, Action::None) != Action::None
            });
            if changed { InvalidateRect(hw, ptr::null(), 0); }
            0
        }
        WM_LBUTTONDOWN => {
            let Some((job_id, done)) = WINDOWS.with_borrow(|m| m.get(&(hw as isize)).map(|w| (w.job_id, w.snap.done))) else { return 0 };
            match hit(hw, x, y) {
                Action::None => return 0,
                Action::Cancel if done => { DestroyWindow(hw); return 0; }
                Action::Cancel => jobs::cancel_job(job_id),
                Action::Pause => { jobs::toggle_pause_job(job_id); }
                action => {
                    let panel = WINDOWS.with_borrow(|m| m.get(&(hw as isize)).and_then(|w| w.snap.panel.clone()));
                    if let Some(mut panel) = panel {
                        panel.click(job_id, action);
                        WINDOWS.with_borrow_mut(|m| {
                            if let Some(w) = m.get_mut(&(hw as isize)) { w.snap.panel = Some(panel); }
                        });
                    }
                }
            }
            WINDOWS.with_borrow_mut(|m| { if let Some(w) = m.get_mut(&(hw as isize)) { w.hover = Action::None; } });
            tick(hw);
            InvalidateRect(hw, ptr::null(), 0);
            0
        }
        WM_KEYDOWN if wp == 0x1b => {
            let cancel_id = WINDOWS.with_borrow_mut(|m| {
                let w = m.get_mut(&(hw as isize))?;
                let back = w.snap.panel.as_mut().is_some_and(Panel::back);
                (!back).then_some(w.job_id)
            });
            if let Some(id) = cancel_id { jobs::cancel_job(id); }
            InvalidateRect(hw, ptr::null(), 0);
            0
        }
        WM_CLOSE => {
            let cancel_id = WINDOWS.with_borrow(|m| {
                m.get(&(hw as isize)).filter(|w| !w.snap.done).map(|w| w.job_id)
            });
            if let Some(id) = cancel_id { jobs::cancel_job(id); }
            DestroyWindow(hw);
            0
        }
        WM_DESTROY => {
            KillTimer(hw, TIMER);
            if let Some(w) = WINDOWS.with_borrow_mut(|m| m.remove(&(hw as isize))) {
                with_job_hwnds(|m| { m.remove(&w.job_id); });
                jobs::drop_finished(w.job_id);
            }
            0
        }
        _ => DefWindowProcW(hw, msg, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_window_style_allows_minimize_without_resize_or_maximize() {
        let required = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        assert_eq!(PROGRESS_STYLE & required, required);
        assert_eq!(PROGRESS_STYLE & (WS_MAXIMIZEBOX | WS_THICKFRAME), 0);
    }

    #[test]
    fn reusing_minimized_dialog_restores_instead_of_sw_show() {
        assert_eq!(reuse_show_cmd(true), SW_RESTORE);
        assert_eq!(reuse_show_cmd(false), SW_SHOW);
    }

    #[test]
    fn concurrent_progress_dialogs_cascade_without_overlapping() {
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        let p1 = cascade_pos(work, 500, 236, 34, &[]);
        let p2 = cascade_pos(work, 500, 236, 34, &[p1]);
        let p3 = cascade_pos(work, 500, 236, 34, &[p1, p2]);
        assert_ne!(p1, p2);
        assert_ne!(p2, p3);
        assert_eq!((p2.0 - p1.0, p2.1 - p1.1), (34, 34));
        assert!(p3.0 + 500 <= work.right && p3.1 + 236 <= work.bottom);
    }

    #[test]
    fn reveal_action_defers_fast_jobs_and_surfaces_slow_or_prompting_jobs() {
        let short = Duration::from_millis(SHOW_DELAY_MS - 1);
        let ready = Duration::from_millis(SHOW_DELAY_MS);
        assert_eq!(reveal_action(false, false, false, short), RevealAction::StayHidden);
        assert_eq!(reveal_action(false, true, false, short), RevealAction::CloseSilently);
        assert_eq!(reveal_action(false, true, true, ready), RevealAction::CloseSilently);
        assert_eq!(reveal_action(false, false, true, Duration::ZERO), RevealAction::RevealNow);
        assert_eq!(reveal_action(false, false, false, ready), RevealAction::RevealNow);
        assert_eq!(reveal_action(true, false, false, short), RevealAction::Visible);
        assert_eq!(reveal_action(true, true, false, short), RevealAction::Visible);
    }

    #[test]
    fn fast_job_progress_window_closes_without_ever_becoming_visible() {
        use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;
        let job_id = 900_001;
        unsafe {
            assert!(show(job_id, "Quick copy"));
            let hw = with_job_hwnds(|m| m.get(&job_id).copied().unwrap_or(0)) as HWND;
            assert!(!hw.is_null() && IsWindow(hw) != 0);
            assert_eq!(IsWindowVisible(hw), 0, "dialog must start hidden during the grace window");

            // Refresh while job is absent (finished immediately) -> destroys silently with no linger.
            refresh(hw);
            assert_eq!(IsWindow(hw), 0, "fast job dialog must destroy immediately without showing");
            assert!(with_job_hwnds(|m| m.get(&job_id).copied()).is_none());
        }
    }
}
