//! macOS-style Quick Look (`Space` key) floating preview window for Rust Explorer.
//! Supports Images (WIC + zoom/pan), Videos (Media Foundation `MFPlay` with seek/volume),
//! Audio (MFPlay + album cover + tags), PDF (WinRT `Windows.Data.Pdf` multi-page + zoom),
//! Text/Code (scrollable monospace), and generic file info cards.
#![allow(unsafe_op_in_unsafe_fn)]
mod media;
mod render;

use crate::*;
use media::{AudioFade, FADE_ATTACK_MS, FADE_RELEASE_MS, FADE_SEEK_TIMEOUT_MS, MediaEvent, MediaEventKind, MediaSession, PlayerHandle, attack_gain, format_time, release_gain};
use render::{AudioInfo, DecodedBitmap, InfoData, Kind, Payload, PdfPageData, TextData, classify};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    ptr,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};
use windows_sys::Win32::{
    Graphics::Gdi::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::Input::KeyboardAndMouse::*,
};

const QL_CLASS: &str = "RxQuickLook";
const TIMER_MEDIA: usize = 1;
const TIMER_FADE: usize = 2;
const FADE_TICK_MS: u32 = 10;
const WM_MOUSELEAVE: u32 = 0x02A3;

static REQ_GEN: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    None,
    OpenBtn,
    CloseBtn,
    PlayBtn,
    SeekBar,
    MuteBtn,
    VolBar,
    PdfPrev,
    PdfNext,
}

enum ViewContent {
    Loading,
    Image(DecodedBitmap),
    Video,
    Audio(Option<AudioInfo>),
    Pdf(PdfPageData),
    Text(TextData),
    Info(InfoData),
    Error(String, Option<DecodedBitmap>),
}

struct QlState {
    hwnd: HWND,
    owner: HWND,
    path: PathBuf,
    kind: Kind,
    req_gen: u64,
    content: ViewContent,
    media: Option<MediaSession>,
    // Image / PDF zoom & pan
    zoom: f64, // 0.0 = fit
    pan: (f64, f64),
    pan_drag: Option<(i32, i32)>,
    // PDF paging
    pdf_page: u32,
    pdf_total: u32,
    pdf_scroll: i32,
    // Text scroll
    text_scroll: i32,
    // Media UI interaction
    scrub_seek: bool,
    scrub_pos: Option<f64>,
    scrub_vol: bool,
    volume: f32,
    muted: bool,
    hover: Hit,
    tracking: bool,
}

thread_local! {
    static QL: RefCell<Option<QlState>> = const { RefCell::new(None) };
    static SAVED_SIZE: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
    static STEPPING: Cell<bool> = const { Cell::new(false) };
    static OPENING: Cell<bool> = const { Cell::new(false) };
    static DISMISS_EPOCH: Cell<Option<u64>> = const { Cell::new(None) };
}

struct FlagGuard(&'static std::thread::LocalKey<Cell<bool>>);
impl FlagGuard {
    fn enter(flag: &'static std::thread::LocalKey<Cell<bool>>) -> Self {
        flag.set(true);
        Self(flag)
    }
}
impl Drop for FlagGuard {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

struct LoadedMsg {
    epoch: u64,
    payload: Payload,
}

/// Whether the Quick Look preview window is currently open and visible.
pub(crate) fn is_open() -> bool {
    QL.with_borrow(|q| q.as_ref().is_some_and(|s| !s.hwnd.is_null() && unsafe { IsWindow(s.hwnd) != 0 && IsWindowVisible(s.hwnd) != 0 }))
}

/// Closes Quick Look if open and releases any active media playback (outside any `QL` borrow).
pub(crate) fn close() {
    DISMISS_EPOCH.set(None);
    let hwnd = QL.with_borrow(|q| q.as_ref().map(|s| s.hwnd));
    if let Some(h) = hwnd {
        if !h.is_null() && unsafe { IsWindow(h) != 0 } {
            unsafe { DestroyWindow(h) };
        }
    }
}

/// Toggles Quick Look on `path` (`Space` key): opens if closed, closes if already showing `path`,
/// or switches immediately to `path` if showing another item.
pub(crate) unsafe fn toggle(owner: HWND, path: PathBuf) {
    if is_open() {
        let same = QL.with_borrow(|q| q.as_ref().is_some_and(|s| crate::pins::same_path(&s.path, &path)));
        if same {
            close();
            if !owner.is_null() {
                SetForegroundWindow(owner);
                let list = ST.with_borrow(|st| st.list);
                if !list.is_null() { SetFocus(list); }
            }
            return;
        }
    }
    show_path(owner, path, true);
}

/// When Quick Look is open and the user moves selection in the Explorer list, update Quick Look seamlessly.
pub(crate) unsafe fn sync_selection(owner: HWND, path: PathBuf) {
    if !is_open() || STEPPING.get() {
        return;
    }
    let same = QL.with_borrow(|q| q.as_ref().is_some_and(|s| crate::pins::same_path(&s.path, &path)));
    if !same {
        show_path(owner, path, false);
    }
}

fn bg_bgr() -> [u8; 3] {
    let c = ui::pal().bg; // COLORREF 0x00BBGGRR
    [((c >> 16) & 0xFF) as u8, ((c >> 8) & 0xFF) as u8, (c & 0xFF) as u8]
}

fn ensure_class() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let inst = GetModuleHandleW(ptr::null());
        let cls = w(QL_CLASS);
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(proc),
            hInstance: inst,
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
            hIcon: LoadIconW(inst, 1 as _),
            lpszClassName: cls.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
    });
}

fn header_h() -> i32 { ui::sc(42) }
fn bar_h(kind: Kind) -> i32 {
    match kind {
        Kind::Video | Kind::Audio | Kind::Pdf => ui::sc(52),
        _ => 0,
    }
}

fn content_rect(rc: RECT, kind: Kind) -> RECT {
    RECT {
        left: 0,
        top: header_h(),
        right: rc.right,
        bottom: (rc.bottom - bar_h(kind)).max(header_h()),
    }
}

struct BarLayout {
    open_btn: RECT,
    close_btn: RECT,
    play_btn: RECT,
    seek_bar: RECT,
    mute_btn: RECT,
    vol_bar: RECT,
    pdf_prev: RECT,
    pdf_next: RECT,
}

fn compute_layout(rc: RECT, kind: Kind) -> BarLayout {
    let hh = header_h();
    let pad = ui::sc(12);
    let close_w = ui::sc(34);
    let close_btn = RECT { left: rc.right - pad - close_w, top: ui::sc(6), right: rc.right - pad, bottom: hh - ui::sc(6) };
    let open_w = ui::sc(78);
    let open_btn = RECT { left: close_btn.left - ui::sc(8) - open_w, top: ui::sc(6), right: close_btn.left - ui::sc(8), bottom: hh - ui::sc(6) };

    let empty = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    let bh = bar_h(kind);
    let bt = rc.bottom - bh;

    let (mut play_btn, mut seek_bar, mut mute_btn, mut vol_bar) = (empty, empty, empty, empty);
    let (mut pdf_prev, mut pdf_next) = (empty, empty);

    if matches!(kind, Kind::Video | Kind::Audio) {
        let btn = ui::sc(34);
        let cy = bt + bh / 2;
        play_btn = RECT { left: pad, top: cy - btn / 2, right: pad + btn, bottom: cy + btn / 2 };
        let vol_w = ui::sc(72);
        vol_bar = RECT { left: rc.right - pad - vol_w, top: bt, right: rc.right - pad, bottom: rc.bottom };
        mute_btn = RECT { left: vol_bar.left - ui::sc(6) - btn, top: cy - btn / 2, right: vol_bar.left - ui::sc(6), bottom: cy + btn / 2 };
        let time_l = play_btn.right + ui::sc(56);
        let time_r = mute_btn.left - ui::sc(58);
        if time_r > time_l + ui::sc(40) {
            seek_bar = RECT { left: time_l, top: bt, right: time_r, bottom: rc.bottom };
        }
    } else if kind == Kind::Pdf {
        let btn = ui::sc(34);
        let cy = bt + bh / 2;
        let cx = rc.right / 2;
        let label_half = ui::sc(60);
        pdf_prev = RECT { left: cx - label_half - btn, top: cy - btn / 2, right: cx - label_half, bottom: cy + btn / 2 };
        pdf_next = RECT { left: cx + label_half, top: cy - btn / 2, right: cx + label_half + btn, bottom: cy + btn / 2 };
    }

    BarLayout { open_btn, close_btn, play_btn, seek_bar, mute_btn, vol_bar, pdf_prev, pdf_next }
}

fn pt_in(r: RECT, x: i32, y: i32) -> bool {
    r.right > r.left && x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn hit_test(rc: RECT, kind: Kind, x: i32, y: i32) -> Hit {
    let l = compute_layout(rc, kind);
    if pt_in(l.close_btn, x, y) { Hit::CloseBtn }
    else if pt_in(l.open_btn, x, y) { Hit::OpenBtn }
    else if pt_in(l.play_btn, x, y) { Hit::PlayBtn }
    else if pt_in(l.seek_bar, x, y) { Hit::SeekBar }
    else if pt_in(l.mute_btn, x, y) { Hit::MuteBtn }
    else if pt_in(l.vol_bar, x, y) { Hit::VolBar }
    else if pt_in(l.pdf_prev, x, y) { Hit::PdfPrev }
    else if pt_in(l.pdf_next, x, y) { Hit::PdfNext }
    else { Hit::None }
}

unsafe fn create_window(owner: HWND) -> HWND {
    ensure_class();
    let inst = GetModuleHandleW(ptr::null());
    let cls = w(QL_CLASS);
    let (mut ww, mut wh) = SAVED_SIZE.get();
    if ww < ui::sc(480) || wh < ui::sc(340) {
        (ww, wh) = (ui::sc(920), ui::sc(660));
    }
    // Center cleanly over the owner's monitor work area.
    let mut mi: MONITORINFO = std::mem::zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    let mon = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
    let work = if !mon.is_null() && GetMonitorInfoW(mon, &mut mi) != 0 {
        mi.rcWork
    } else {
        RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: GetSystemMetrics(SM_CYSCREEN) }
    };
    ww = ww.min((work.right - work.left - ui::sc(48)).max(ui::sc(480)));
    wh = wh.min((work.bottom - work.top - ui::sc(48)).max(ui::sc(360)));
    let x = work.left + (work.right - work.left - ww) / 2;
    let y = work.top + (work.bottom - work.top - wh) / 2;
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW,
        cls.as_ptr(),
        w("Quick Look").as_ptr(),
        WS_POPUP | WS_THICKFRAME | WS_CLIPCHILDREN,
        x, y, ww, wh,
        owner,
        ptr::null_mut(),
        inst,
        ptr::null(),
    );
    if !hwnd.is_null() {
        ui::dark_title(hwnd);
        SetTimer(hwnd, TIMER_MEDIA, 100, None);
    }
    hwnd
}

unsafe fn show_path(owner: HWND, path: PathBuf, focus_ql: bool) {
    crate::preview::hide();
    DISMISS_EPOCH.set(None);
    let is_dir = crate::exact::metadata(&path).is_ok_and(|m| m.is_dir());
    let kind = classify(&path, is_dir);
    let epoch = REQ_GEN.fetch_add(1, Relaxed) + 1;

    // Extract any previous media session before releasing the QL borrow so COM shutdown never re-enters RefCell.
    let (old_media, hwnd, prev_vol, prev_muted) = QL.with_borrow_mut(|slot| {
        if let Some(s) = slot.as_mut() {
            let old = s.media.take();
            let h = if !s.hwnd.is_null() && IsWindow(s.hwnd) != 0 { s.hwnd } else { ptr::null_mut() };
            (old, h, s.volume, s.muted)
        } else {
            (None, ptr::null_mut(), 0.85f32, false)
        }
    });
    if let Some(m) = old_media {
        m.shutdown();
    }

    let _opening = FlagGuard::enter(&OPENING);
    let hwnd = if hwnd.is_null() { create_window(owner) } else { hwnd };
    if hwnd.is_null() {
        return;
    }

    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut cr);
    let crect = content_rect(cr, kind);

    let mut media_session = None;
    let mut initial_content = ViewContent::Loading;
    if matches!(kind, Kind::Video | Kind::Audio) {
        match MediaSession::open(hwnd, &path, kind == Kind::Video, crect, prev_vol, prev_muted) {
            Ok(sess) => {
                media_session = Some(sess);
                initial_content = if kind == Kind::Video { ViewContent::Video } else { ViewContent::Audio(None) };
            }
            Err(e) => {
                initial_content = ViewContent::Error(e, None);
            }
        }
    }

    QL.with_borrow_mut(|slot| {
        *slot = Some(QlState {
            hwnd,
            owner,
            path: path.clone(),
            kind,
            req_gen: epoch,
            content: initial_content,
            media: media_session,
            zoom: 0.0,
            pan: (0.0, 0.0),
            pan_drag: None,
            pdf_page: 0,
            pdf_total: 0,
            pdf_scroll: 0,
            text_scroll: 0,
            scrub_seek: false,
            scrub_pos: None,
            scrub_vol: false,
            volume: prev_vol,
            muted: prev_muted,
            hover: Hit::None,
            tracking: false,
        });
    });

    ShowWindow(hwnd, if focus_ql { SW_SHOW } else { SW_SHOWNOACTIVATE });
    if focus_ql {
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
    }
    InvalidateRect(hwnd, ptr::null(), 0);

    spawn_load(hwnd as isize, path, kind, epoch, 0, (crect.right - crect.left).max(900) as u32);
}

fn spawn_load(hwnd_raw: isize, path: PathBuf, kind: Kind, epoch: u64, pdf_page: u32, target_w: u32) {
    let bg = bg_bgr();
    std::thread::spawn(move || {
        if REQ_GEN.load(Relaxed) != epoch {
            return;
        }
        let payload = match kind {
            Kind::Image => Payload::Image(render::decode_image(&path, bg)),
            Kind::Pdf => Payload::Pdf(render::render_pdf_page(&path, pdf_page, target_w)),
            Kind::Audio => Payload::Audio(render::load_audio_info(&path, bg)),
            Kind::Video => Payload::VideoFallback(render::shell_thumbnail(&path, 900, false, bg)),
            Kind::Text => Payload::Text(render::load_text_preview(&path)),
            Kind::Info => Payload::Info(render::load_info_card(&path, bg)),
        };
        if REQ_GEN.load(Relaxed) != epoch {
            return;
        }
        let raw = Box::into_raw(Box::new(LoadedMsg { epoch, payload }));
        if unsafe { PostMessageW(hwnd_raw as HWND, wm::WM_QL_READY, raw as usize, 0) } == 0 {
            unsafe { drop(Box::from_raw(raw)) };
        }
    });
}

unsafe fn request_pdf_page(delta: i32) {
    let req = QL.with_borrow_mut(|slot| {
        let s = slot.as_mut()?;
        if s.kind != Kind::Pdf || s.pdf_total == 0 { return None; }
        let next = (s.pdf_page as i64 + delta as i64).clamp(0, s.pdf_total.saturating_sub(1) as i64) as u32;
        if next == s.pdf_page { return None; }
        s.pdf_page = next;
        s.pdf_scroll = 0;
        let epoch = REQ_GEN.fetch_add(1, Relaxed) + 1;
        s.req_gen = epoch;
        let mut cr: RECT = std::mem::zeroed();
        GetClientRect(s.hwnd, &mut cr);
        let tw = ((cr.right - cr.left) as f64 * if s.zoom > 0.0 { s.zoom } else { 1.0 }).round() as u32;
        Some((s.hwnd as isize, s.path.clone(), epoch, next, tw.max(900)))
    });
    if let Some((hw, path, epoch, page, tw)) = req {
        spawn_load(hw, path, Kind::Pdf, epoch, page, tw);
    }
}

/// Steps selection in the Explorer list by `delta` (`-1` prev / `+1` next) and previews the new item.
unsafe fn step_explorer_selection(delta: i32) {
    let owner = QL.with_borrow(|slot| slot.as_ref().map(|s| s.owner)).unwrap_or(ptr::null_mut());
    if owner.is_null() || IsWindow(owner) == 0 {
        return;
    }
    let _step = FlagGuard::enter(&STEPPING);
    let next_path = ST.with_borrow(|st| {
        let list = st.list;
        if list.is_null() || st.rows.is_empty() { return None; }
        let cur = put(list, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize).max(0) as usize;
        let len = st.rows.len();
        let mut idx = cur as isize + delta as isize;
        while idx >= 0 && (idx as usize) < len {
            let r = &st.rows[idx as usize];
            if !r.hdr {
                let target = idx as usize;
                let mut clear: LVITEMW = std::mem::zeroed();
                clear.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
                put(list, LVM_SETITEMSTATE, usize::MAX, &clear as *const _ as isize);
                let mut set: LVITEMW = std::mem::zeroed();
                set.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
                set.state = LVIS_SELECTED | LVIS_FOCUSED;
                put(list, LVM_SETITEMSTATE, target, &set as *const _ as isize);
                put(list, LVM_ENSUREVISIBLE, target, 0);
                return Some(crate::exact::row_path(&st.dir, &r.name));
            }
            idx += delta as isize;
        }
        None
    });
    if let Some(p) = next_path {
        show_path(owner, p, true);
    }
}

unsafe fn blit_bitmap(dc: HDC, bmp: &DecodedBitmap, dest: RECT) {
    let dw = dest.right - dest.left;
    let dh = dest.bottom - dest.top;
    if dw <= 0 || dh <= 0 || bmp.w == 0 || bmp.h == 0 {
        return;
    }
    let bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: bmp.w as i32,
            biHeight: -(bmp.h as i32), // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        },
        bmiColors: [std::mem::zeroed()],
    };
    SetStretchBltMode(dc, HALFTONE);
    SetBrushOrgEx(dc, 0, 0, ptr::null_mut());
    StretchDIBits(
        dc,
        dest.left,
        dest.top,
        dw,
        dh,
        0,
        0,
        bmp.w as i32,
        bmp.h as i32,
        bmp.px.as_ptr().cast(),
        &bi,
        DIB_RGB_COLORS,
        SRCCOPY,
    );
}

fn fitted_rect(area: RECT, bw: u32, bh: u32, zoom: f64, pan: (f64, f64), margin: i32) -> RECT {
    let aw = (area.right - area.left - margin * 2).max(1) as f64;
    let ah = (area.bottom - area.top - margin * 2).max(1) as f64;
    let (fw, fh) = (bw.max(1) as f64, bh.max(1) as f64);
    let base = (aw / fw).min(ah / fh).min(1.0);
    let scale = if zoom > 0.0 { zoom } else { base };
    let w = (fw * scale).round() as i32;
    let h = (fh * scale).round() as i32;
    let cx = (area.left + area.right) / 2 + pan.0.round() as i32;
    let cy = (area.top + area.bottom) / 2 + pan.1.round() as i32;
    RECT { left: cx - w / 2, top: cy - h / 2, right: cx + (w - w / 2), bottom: cy + (h - h / 2) }
}

/// Polls MFPlay status outside any `QL` borrow and updates cached timeline state.
unsafe fn refresh_media_status() {
    let snap = QL.with_borrow(|slot| {
        let s = slot.as_ref()?;
        let m = s.media.as_ref()?;
        if !m.ready || s.scrub_seek {
            return None;
        }
        Some((m.epoch, m.handle(), m.duration_secs, m.playing, m.ended))
    });
    let Some((epoch, handle, dur, was_playing, was_ended)) = snap else { return };
    let (pos, playing, ended) = handle.query_status(dur, was_playing, was_ended);
    QL.with_borrow_mut(|slot| {
        if let Some(s) = slot.as_mut()
            && let Some(m) = s.media.as_mut()
            && m.epoch == epoch
        {
            m.cached_pos = pos;
            m.playing = playing;
            m.ended = ended;
        }
    });
}

/// Runs play/pause toggle with smooth 150 ms release/attack and COM calls outside any `QL` borrow.
unsafe fn do_toggle_play(hwnd: HWND) {
    enum Action {
        None,
        StartFadeTimer,
        ResumeWithAttack(PlayerHandle, bool),
        DirectToggle(PlayerHandle, bool, bool, u64),
    }
    let now = Instant::now();
    let act = QL.with_borrow_mut(|slot| {
        let Some(m) = slot.as_mut().and_then(|s| s.media.as_mut()) else { return Action::None };
        if !m.ready {
            return Action::None;
        }
        if matches!(m.fade, AudioFade::PauseRelease { .. }) {
            m.fade = AudioFade::Attack { from_gain: m.fade_gain, started: now };
            return Action::StartFadeTimer;
        }
        if m.ended || !m.playing {
            m.playing = true;
            let was_ended = m.ended;
            m.ended = false;
            if was_ended {
                m.cached_pos = 0.0;
            }
            if !m.muted && m.volume > 0.001 {
                m.fade_gain = 0.0;
                m.fade = AudioFade::Attack { from_gain: 0.0, started: now };
                return Action::ResumeWithAttack(m.handle(), was_ended);
            }
            return Action::DirectToggle(m.handle(), false, was_ended, m.epoch);
        }
        if m.is_audible() {
            m.fade = AudioFade::PauseRelease { from_gain: m.fade_gain, started: now, zero_held: false };
            return Action::StartFadeTimer;
        }
        Action::DirectToggle(m.handle(), true, false, m.epoch)
    });
    match act {
        Action::None => {}
        Action::StartFadeTimer => {
            SetTimer(hwnd, TIMER_FADE, FADE_TICK_MS, None);
        }
        Action::ResumeWithAttack(handle, was_ended) => {
            handle.set_raw_volume(0.0);
            if was_ended {
                let _ = handle.seek_secs(0.0, 0.0);
            }
            handle.play();
            SetTimer(hwnd, TIMER_FADE, FADE_TICK_MS, None);
        }
        Action::DirectToggle(handle, was_playing, ended, epoch) => {
            let (playing, new_ended) = handle.toggle_play(was_playing, ended);
            QL.with_borrow_mut(|slot| {
                if let Some(m) = slot.as_mut().and_then(|s| s.media.as_mut())
                    && m.epoch == epoch
                {
                    m.playing = playing;
                    m.ended = new_ended;
                    if ended {
                        m.cached_pos = 0.0;
                    }
                }
            });
        }
    }
}

/// Immediately sends `SetPosition` at silence (or while paused) outside any `QL` borrow.
unsafe fn send_seek_now(hwnd: HWND, target_secs: f64, enter_wait_ready: bool) {
    let now = Instant::now();
    let job = QL.with_borrow_mut(|slot| {
        let m = slot.as_mut()?.media.as_mut()?;
        if !m.ready {
            return None;
        }
        let clamped = if m.duration_secs > 0.0 { target_secs.clamp(0.0, m.duration_secs) } else { target_secs.max(0.0) };
        m.cached_pos = clamped;
        m.seek_in_flight = true;
        m.last_seek_at = Some(now);
        m.ended = false;
        if enter_wait_ready {
            m.fade_gain = 0.0;
            m.fade = AudioFade::SeekWaitReady { started: now };
        }
        Some((m.epoch, m.handle(), clamped, m.duration_secs))
    });
    let Some((epoch, handle, secs, dur)) = job else { return };
    if enter_wait_ready {
        SetTimer(hwnd, TIMER_FADE, FADE_TICK_MS, None);
    }
    let sent = handle.seek_secs(secs, dur);
    if !sent {
        let start_attack = QL.with_borrow_mut(|slot| {
            let Some(m) = slot.as_mut().and_then(|s| s.media.as_mut()) else { return false };
            if m.epoch != epoch {
                return false;
            }
            m.seek_in_flight = false;
            if matches!(m.fade, AudioFade::SeekWaitReady { .. }) {
                m.fade = AudioFade::Attack { from_gain: m.fade_gain, started: Instant::now() };
                return true;
            }
            false
        });
        if start_attack {
            SetTimer(hwnd, TIMER_FADE, FADE_TICK_MS, None);
        }
    }
}

/// Begins a click-free seek (150 ms smooth release to 0.0 -> silent `SetPosition` -> 150 ms smooth attack fade-in).
unsafe fn do_seek_secs(hwnd: HWND, target_secs: f64) {
    enum Plan {
        None,
        DirectSilent(f64, bool),
        StartRelease,
        UpdatePending,
    }
    let now = Instant::now();
    let plan = QL.with_borrow_mut(|slot| {
        let m = slot.as_mut()?.media.as_mut()?;
        if !m.ready {
            return Some(Plan::None);
        }
        let clamped = if m.duration_secs > 0.0 { target_secs.clamp(0.0, m.duration_secs) } else { target_secs.max(0.0) };
        m.cached_pos = clamped;
        if !m.is_audible() {
            return Some(Plan::DirectSilent(clamped, false));
        }
        match m.fade {
            // Already faded down to 0.0: seek immediately and wait for PositionSet before fading back in.
            AudioFade::SeekWaitReady { .. } | AudioFade::ScrubSilent { silenced: true, .. } => {
                Some(Plan::DirectSilent(clamped, true))
            }
            // Already smoothly releasing toward 0.0: keep the ongoing curve and just update the target timestamp.
            AudioFade::SeekRelease { from_gain, started, zero_held, .. } => {
                m.fade = AudioFade::SeekRelease { target: clamped, from_gain, started, zero_held };
                Some(Plan::UpdatePending)
            }
            AudioFade::ScrubSilent { from_gain, started, silenced: false, zero_held, .. } => {
                m.fade = AudioFade::SeekRelease { target: clamped, from_gain, started, zero_held };
                Some(Plan::StartRelease)
            }
            // Currently audible (Idle / Attack / PauseRelease): smoothly release from current gain.
            _ => {
                m.fade = AudioFade::SeekRelease { target: clamped, from_gain: m.fade_gain, started: now, zero_held: false };
                Some(Plan::StartRelease)
            }
        }
    });
    match plan.unwrap_or(Plan::None) {
        Plan::None | Plan::UpdatePending => {}
        Plan::DirectSilent(secs, wait_attack) => send_seek_now(hwnd, secs, wait_attack),
        Plan::StartRelease => {
            SetTimer(hwnd, TIMER_FADE, FADE_TICK_MS, None);
        }
    }
}

fn seek_target_from_x(cr: RECT, x: i32) -> Option<f64> {
    QL.with_borrow(|slot| {
        let s = slot.as_ref()?;
        let m = s.media.as_ref()?;
        if !m.ready || m.duration_secs <= 0.0 {
            return None;
        }
        let l = compute_layout(cr, s.kind);
        let w = (l.seek_bar.right - l.seek_bar.left).max(1);
        let frac = ((x - l.seek_bar.left) as f64 / w as f64).clamp(0.0, 1.0);
        Some(m.duration_secs * frac)
    })
}

/// Starts interactive scrub-bar dragging: glides audio smoothly down to 0.0 so sliding never clicks or crackles.
unsafe fn begin_scrub_at_x(hwnd: HWND, cr: RECT, x: i32) {
    let Some(target) = seek_target_from_x(cr, x) else { return };
    enum Start { None, DirectPaused(f64), Duck }
    let now = Instant::now();
    let start = QL.with_borrow_mut(|slot| {
        let Some(s) = slot.as_mut() else { return Start::None };
        let Some(m) = s.media.as_mut() else { return Start::None };
        s.scrub_pos = Some(target);
        m.cached_pos = target;
        if !m.is_audible() {
            return Start::DirectPaused(target);
        }
        let already_silent = matches!(m.fade, AudioFade::SeekWaitReady { .. } | AudioFade::ScrubSilent { silenced: true, .. });
        if already_silent {
            m.fade_gain = 0.0;
            m.fade = AudioFade::ScrubSilent { target, from_gain: 0.0, started: now, silenced: true, zero_held: true };
            return Start::None;
        }
        m.fade = AudioFade::ScrubSilent { target, from_gain: m.fade_gain, started: now, silenced: false, zero_held: false };
        Start::Duck
    });
    match start {
        Start::None => {}
        Start::DirectPaused(t) => send_seek_now(hwnd, t, false),
        Start::Duck => {
            SetTimer(hwnd, TIMER_FADE, FADE_TICK_MS, None);
        }
    }
}

/// Updates scrub thumb position during drag; audio glides cleanly to silence and video previews throttled frames.
unsafe fn update_scrub_at_x(hwnd: HWND, cr: RECT, x: i32) {
    let Some(target) = seek_target_from_x(cr, x) else { return };
    let now = Instant::now();
    let preview_video = QL.with_borrow_mut(|slot| {
        let s = slot.as_mut()?;
        let m = s.media.as_mut()?;
        s.scrub_pos = Some(target);
        m.cached_pos = target;
        if let AudioFade::ScrubSilent { target: t, .. } = &mut m.fade {
            *t = target;
        }
        let can_preview = m.is_video
            && (!m.is_audible() || matches!(m.fade, AudioFade::ScrubSilent { silenced: true, .. }))
            && m.can_send_scrub_seek(now);
        can_preview.then_some(target)
    });
    if let Some(t) = preview_video {
        send_seek_now(hwnd, t, false);
    }
}

/// Advances the smooth 150 ms release/attack envelope cleanly outside any `QL` borrow.
unsafe fn on_fade_timer(hwnd: HWND) {
    enum Step {
        Stop,
        SetVol(PlayerHandle, f32, bool),
        RunSeek(f64),
        FinishPause(PlayerHandle, f32),
    }
    let now = Instant::now();
    let step = QL.with_borrow_mut(|slot| {
        let Some(m) = slot.as_mut().and_then(|s| s.media.as_mut()) else { return Step::Stop };
        if !m.ready {
            m.fade = AudioFade::Idle;
            return Step::Stop;
        }
        let target_v = if m.muted { 0.0 } else { m.volume };
        match m.fade {
            AudioFade::Idle => Step::Stop,
            AudioFade::SeekRelease { target, from_gain, started, zero_held } => {
                let elapsed = now.saturating_duration_since(started).as_secs_f32() * 1000.0;
                if elapsed < FADE_RELEASE_MS {
                    let g = release_gain(from_gain, elapsed, FADE_RELEASE_MS);
                    m.fade_gain = g;
                    Step::SetVol(m.handle(), target_v * g, false)
                } else if !zero_held {
                    m.fade_gain = 0.0;
                    m.fade = AudioFade::SeekRelease { target, from_gain, started, zero_held: true };
                    Step::SetVol(m.handle(), 0.0, false)
                } else {
                    m.fade_gain = 0.0;
                    Step::RunSeek(target)
                }
            }
            AudioFade::ScrubSilent { target, from_gain, started, silenced, zero_held } => {
                if silenced {
                    return Step::Stop;
                }
                let elapsed = now.saturating_duration_since(started).as_secs_f32() * 1000.0;
                if elapsed < FADE_RELEASE_MS {
                    let g = release_gain(from_gain, elapsed, FADE_RELEASE_MS);
                    m.fade_gain = g;
                    Step::SetVol(m.handle(), target_v * g, false)
                } else if !zero_held {
                    m.fade_gain = 0.0;
                    m.fade = AudioFade::ScrubSilent { target, from_gain, started, silenced: false, zero_held: true };
                    Step::SetVol(m.handle(), 0.0, false)
                } else {
                    m.fade_gain = 0.0;
                    m.fade = AudioFade::ScrubSilent { target, from_gain, started, silenced: true, zero_held: true };
                    Step::Stop
                }
            }
            AudioFade::SeekWaitReady { started } => {
                m.fade_gain = 0.0;
                if now.saturating_duration_since(started).as_millis() >= FADE_SEEK_TIMEOUT_MS {
                    m.seek_in_flight = false;
                    m.fade = AudioFade::Attack { from_gain: 0.0, started: now };
                }
                Step::SetVol(m.handle(), 0.0, false)
            }
            AudioFade::Attack { from_gain, started } => {
                let elapsed = now.saturating_duration_since(started).as_secs_f32() * 1000.0;
                let g = attack_gain(from_gain, elapsed, FADE_ATTACK_MS);
                m.fade_gain = g;
                let done = g >= 0.999 || target_v <= 0.001;
                if done {
                    m.fade_gain = 1.0;
                    m.fade = AudioFade::Idle;
                }
                Step::SetVol(m.handle(), target_v * g, done)
            }
            AudioFade::PauseRelease { from_gain, started, zero_held } => {
                let elapsed = now.saturating_duration_since(started).as_secs_f32() * 1000.0;
                if elapsed < FADE_RELEASE_MS {
                    let g = release_gain(from_gain, elapsed, FADE_RELEASE_MS);
                    m.fade_gain = g;
                    Step::SetVol(m.handle(), target_v * g, false)
                } else if !zero_held {
                    m.fade_gain = 0.0;
                    m.fade = AudioFade::PauseRelease { from_gain, started, zero_held: true };
                    Step::SetVol(m.handle(), 0.0, false)
                } else {
                    m.fade_gain = 0.0;
                    m.fade = AudioFade::Idle;
                    m.playing = false;
                    Step::FinishPause(m.handle(), m.volume)
                }
            }
        }
    });
    match step {
        Step::Stop => { KillTimer(hwnd, TIMER_FADE); }
        Step::SetVol(handle, vol, done) => {
            handle.set_raw_volume(vol);
            if done {
                KillTimer(hwnd, TIMER_FADE);
            }
        }
        Step::RunSeek(target) => {
            send_seek_now(hwnd, target, true);
        }
        Step::FinishPause(handle, restore_vol) => {
            KillTimer(hwnd, TIMER_FADE);
            handle.pause();
            handle.set_raw_volume(restore_vol);
            InvalidateRect(hwnd, ptr::null(), 0);
        }
    }
}

unsafe fn do_seek_relative(hwnd: HWND, delta: f64) {
    refresh_media_status();
    let target = QL.with_borrow(|slot| {
        let m = slot.as_ref()?.media.as_ref()?;
        m.ready.then_some(m.cached_pos + delta)
    });
    if let Some(t) = target {
        do_seek_secs(hwnd, t);
    }
}

unsafe fn do_set_volume(vol: f32) {
    let vol = vol.clamp(0.0, 1.0);
    let handle = QL.with_borrow_mut(|slot| {
        let s = slot.as_mut()?;
        s.volume = vol;
        s.muted = vol <= 0.001;
        let m = s.media.as_mut()?;
        m.volume = vol;
        if vol > 0.0 {
            m.muted = false;
        }
        if matches!(m.fade, AudioFade::Attack { .. }) {
            m.fade = AudioFade::Idle;
            m.fade_gain = 1.0;
        }
        // Only apply live volume immediately when not ducked for an active seek/scrub/pause release.
        matches!(m.fade, AudioFade::Idle).then(|| m.handle())
    });
    if let Some(h) = handle {
        h.set_volume(vol);
    }
}

unsafe fn do_toggle_mute() {
    let job = QL.with_borrow_mut(|slot| {
        let s = slot.as_mut()?;
        s.muted = !s.muted;
        let muted = s.muted;
        let handle = s.media.as_mut().map(|m| {
            m.muted = muted;
            m.handle()
        });
        Some((muted, handle))
    });
    if let Some((muted, Some(h))) = job {
        h.set_mute(muted);
    }
}

unsafe fn do_vol_at_x(cr: RECT, x: i32) {
    let vol = QL.with_borrow(|slot| {
        let s = slot.as_ref()?;
        let l = compute_layout(cr, s.kind);
        let w = (l.vol_bar.right - l.vol_bar.left).max(1);
        Some(((x - l.vol_bar.left) as f32 / w as f32).clamp(0.0, 1.0))
    });
    if let Some(v) = vol {
        do_set_volume(v);
    }
}

unsafe fn paint(hwnd: HWND) {
    // Poll live MFPlay playback position BEFORE borrowing QL mutably so STA COM calls never re-enter RefCell.
    refresh_media_status();

    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let wdc = BeginPaint(hwnd, &mut ps);
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut cr);
    if cr.right <= 0 || cr.bottom <= 0 {
        EndPaint(hwnd, &ps);
        return;
    }
    let mem = CreateCompatibleDC(wdc);
    let bmp = CreateCompatibleBitmap(wdc, cr.right, cr.bottom);
    let old_bmp = SelectObject(mem, bmp);

    QL.with_borrow_mut(|slot| {
        let Some(s) = slot.as_mut() else { return };
        let p = ui::pal();
        ui::fill_rect_solid(mem, &cr, p.bg);
        SetBkMode(mem, TRANSPARENT as i32);

        let hh = header_h();
        let l = compute_layout(cr, s.kind);

        // Header strip
        let hdr_bg = winrust_common::style::mix(p.bg, p.text, 0.04);
        ui::fill_rect_solid(mem, &RECT { left: 0, top: 0, right: cr.right, bottom: hh }, hdr_bg);
        ui::fill_rect_solid(mem, &RECT { left: 0, top: hh - 1, right: cr.right, bottom: hh }, p.line);

        let f_title = ui::font(14, 600, ui::ui_face()) as HFONT;
        let f_sub = ui::font(12, 400, ui::ui_face()) as HFONT;
        let f_icon = ui::font(14, 400, winrust_common::style::icon_face()) as HFONT;
        let f_mono = ui::font(13, 400, "Consolas") as HFONT;
        let old_f = SelectObject(mem, f_title);

        let name = s.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| s.path.display().to_string());
        let subtitle = match &s.content {
            ViewContent::Image(img) => {
                let sz = crate::exact::metadata(&s.path).map(|m| crate::size_text(m.len())).unwrap_or_default();
                format!("{} × {}  ·  {sz}", img.orig_w, img.orig_h)
            }
            ViewContent::Pdf(pdf) => format!("{} / {} {}", pdf.page + 1, pdf.total_pages, t!("стр.", "pages", ja: "ページ")),
            ViewContent::Text(txt) => format!("{}{} {}", txt.lines.len(), if txt.truncated { "+" } else { "" }, t!("строк", "lines", ja: "行")),
            _ => crate::exact::metadata(&s.path).ok().filter(|m| m.is_file()).map(|m| crate::size_text(m.len())).unwrap_or_default(),
        };
        let pad = ui::sc(14);
        let name_r = RECT { left: pad, top: 0, right: (l.open_btn.left - ui::sc(12)).max(pad), bottom: hh };
        let title_str = if subtitle.is_empty() { name } else { format!("{name}   —   {subtitle}") };
        ui::text(mem, &title_str, name_r, p.text, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);

        // Header buttons: Open + Close
        let open_bg = if s.hover == Hit::OpenBtn { winrust_common::style::mix(p.bg, p.text, 0.16) } else { winrust_common::style::mix(p.bg, p.text, 0.09) };
        ui::fill(mem, l.open_btn, open_bg, ui::sc(6));
        SelectObject(mem, f_sub);
        ui::text(mem, t!("Открыть", "Open", ja: "開く"), l.open_btn, p.text, DT_CENTER | DT_SINGLELINE | DT_VCENTER);

        let close_bg = if s.hover == Hit::CloseBtn { winrust_common::style::rgb(196, 43, 28) } else { hdr_bg };
        if s.hover == Hit::CloseBtn { ui::fill(mem, l.close_btn, close_bg, ui::sc(6)); }
        SelectObject(mem, f_icon);
        ui::text(mem, "\u{E711}", l.close_btn, if s.hover == Hit::CloseBtn { 0x00FF_FFFF } else { p.text }, DT_CENTER | DT_SINGLELINE | DT_VCENTER);

        // Content area
        let area = content_rect(cr, s.kind);
        let save_dc = SaveDC(mem);
        IntersectClipRect(mem, area.left, area.top, area.right, area.bottom);
        match &s.content {
            ViewContent::Loading => {
                SelectObject(mem, f_sub);
                ui::text(mem, t!("Загрузка…", "Loading…", ja: "読み込み中…"), area, p.dim, DT_CENTER | DT_SINGLELINE | DT_VCENTER);
            }
            ViewContent::Image(img) => {
                let dest = fitted_rect(area, img.w, img.h, s.zoom, s.pan, ui::sc(12));
                blit_bitmap(mem, img, dest);
            }
            ViewContent::Video => {
                ui::fill_rect_solid(mem, &area, 0x0010_1012);
            }
            ViewContent::Audio(info) => {
                let cx = (area.left + area.right) / 2;
                let cy = (area.top + area.bottom) / 2;
                let art_sz = ui::sc(220).min((area.bottom - area.top - ui::sc(120)).max(ui::sc(100)));
                let art_r = RECT { left: cx - art_sz / 2, top: cy - art_sz / 2 - ui::sc(36), right: cx + art_sz / 2, bottom: cy + art_sz / 2 - ui::sc(36) };
                if let Some(cover) = info.as_ref().and_then(|i| i.cover.as_ref()) {
                    let dest = fitted_rect(art_r, cover.w, cover.h, 0.0, (0.0, 0.0), 0);
                    blit_bitmap(mem, cover, dest);
                } else {
                    ui::fill(mem, art_r, winrust_common::style::mix(p.bg, p.accent, 0.16), ui::sc(18));
                    let f_big = ui::font(64, 400, winrust_common::style::icon_face()) as HFONT;
                    SelectObject(mem, f_big);
                    ui::text(mem, "\u{E8D6}", art_r, p.accent, DT_CENTER | DT_SINGLELINE | DT_VCENTER);
                    DeleteObject(f_big as _);
                }
                let fallback_name = s.path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let track = info.as_ref().filter(|i| !i.title.is_empty()).map(|i| i.title.as_str()).unwrap_or(&fallback_name);
                let sub = match info.as_ref() {
                    Some(i) if !i.artist.is_empty() && !i.album.is_empty() => format!("{}  ·  {}", i.artist, i.album),
                    Some(i) if !i.artist.is_empty() => i.artist.clone(),
                    Some(i) if !i.album.is_empty() => i.album.clone(),
                    _ => String::new(),
                };
                SelectObject(mem, f_title);
                ui::text(mem, track, RECT { left: ui::sc(28), top: art_r.bottom + ui::sc(18), right: cr.right - ui::sc(28), bottom: art_r.bottom + ui::sc(44) }, p.text, DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
                if !sub.is_empty() {
                    SelectObject(mem, f_sub);
                    ui::text(mem, &sub, RECT { left: ui::sc(28), top: art_r.bottom + ui::sc(44), right: cr.right - ui::sc(28), bottom: art_r.bottom + ui::sc(68) }, p.dim, DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
                }
            }
            ViewContent::Pdf(pdf) => {
                let mut dest = fitted_rect(area, pdf.bmp.w, pdf.bmp.h, s.zoom, (s.pan.0, s.pan.1 - s.pdf_scroll as f64), ui::sc(14));
                if s.zoom > 0.0 && dest.bottom - dest.top > area.bottom - area.top {
                    let h = dest.bottom - dest.top;
                    dest.top = area.top + ui::sc(14) - s.pdf_scroll;
                    dest.bottom = dest.top + h;
                }
                blit_bitmap(mem, &pdf.bmp, dest);
            }
            ViewContent::Text(txt) => {
                SelectObject(mem, f_mono);
                let lh = ui::sc(19);
                let pad_x = ui::sc(18);
                let top_y = area.top + ui::sc(10);
                let visible_lines = ((area.bottom - top_y) / lh).max(1) as usize + 2;
                let max_scroll = txt.lines.len().saturating_sub(visible_lines.saturating_sub(2)) as i32;
                let first = s.text_scroll.clamp(0, max_scroll.max(0)) as usize;
                s.text_scroll = first as i32;
                for (k, line) in txt.lines.iter().skip(first).take(visible_lines).enumerate() {
                    let y = top_y + k as i32 * lh;
                    let lr = RECT { left: pad_x, top: y, right: area.right - pad_x, bottom: y + lh };
                    ui::text(mem, line, lr, p.text, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
                }
            }
            ViewContent::Info(info) => {
                let cx = (area.left + area.right) / 2;
                let cy = (area.top + area.bottom) / 2;
                let icon_sz = ui::sc(112);
                let ir = RECT { left: cx - icon_sz / 2, top: cy - ui::sc(110), right: cx + icon_sz / 2, bottom: cy - ui::sc(110) + icon_sz };
                if let Some(ref ic) = info.icon {
                    let dest = fitted_rect(ir, ic.w, ic.h, 0.0, (0.0, 0.0), 0);
                    blit_bitmap(mem, ic, dest);
                }
                SelectObject(mem, f_title);
                let fname = s.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| s.path.display().to_string());
                ui::text(mem, &fname, RECT { left: ui::sc(32), top: ir.bottom + ui::sc(16), right: cr.right - ui::sc(32), bottom: ir.bottom + ui::sc(42) }, p.text, DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
                SelectObject(mem, f_sub);
                let meta = if info.size_text.is_empty() {
                    format!("{}  ·  {}", info.kind_label, info.modified_text)
                } else {
                    format!("{}  ·  {}  ·  {}", info.kind_label, info.size_text, info.modified_text)
                };
                ui::text(mem, &meta, RECT { left: ui::sc(32), top: ir.bottom + ui::sc(44), right: cr.right - ui::sc(32), bottom: ir.bottom + ui::sc(68) }, p.dim, DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
            }
            ViewContent::Error(err, thumb) => {
                if let Some(tb) = thumb {
                    let top_area = RECT { left: area.left, top: area.top, right: area.right, bottom: area.bottom - ui::sc(56) };
                    let dest = fitted_rect(top_area, tb.w, tb.h, 0.0, (0.0, 0.0), ui::sc(16));
                    blit_bitmap(mem, tb, dest);
                }
                SelectObject(mem, f_sub);
                let er = RECT { left: ui::sc(24), top: area.bottom - ui::sc(48), right: cr.right - ui::sc(24), bottom: area.bottom - ui::sc(12) };
                ui::text(mem, err, er, p.dim, DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
            }
        }
        RestoreDC(mem, save_dc);

        // Bottom control bar (Media or PDF)
        let bh = bar_h(s.kind);
        if bh > 0 {
            let bt = cr.bottom - bh;
            ui::fill_rect_solid(mem, &RECT { left: 0, top: bt, right: cr.right, bottom: cr.bottom }, hdr_bg);
            ui::fill_rect_solid(mem, &RECT { left: 0, top: bt, right: cr.right, bottom: bt + 1 }, p.line);

            if matches!(s.kind, Kind::Video | Kind::Audio) {
                let (pos, dur, playing, muted, vol) = if let Some(m) = s.media.as_ref() {
                    let pos = s.scrub_pos.unwrap_or(m.cached_pos);
                    (pos, m.duration_secs, m.playing, m.muted, m.volume)
                } else {
                    (0.0, 0.0, false, s.muted, s.volume)
                };
                if s.hover == Hit::PlayBtn {
                    ui::fill(mem, l.play_btn, winrust_common::style::mix(p.bg, p.text, 0.14), ui::sc(8));
                }
                SelectObject(mem, f_icon);
                ui::text(mem, if playing { "\u{E769}" } else { "\u{E768}" }, l.play_btn, p.text, DT_CENTER | DT_SINGLELINE | DT_VCENTER);

                SelectObject(mem, f_sub);
                let cur_t = format_time(pos);
                let tot_t = format_time(dur);
                ui::text(mem, &cur_t, RECT { left: l.play_btn.right + ui::sc(4), top: bt, right: l.seek_bar.left - ui::sc(6), bottom: cr.bottom }, p.dim, DT_RIGHT | DT_SINGLELINE | DT_VCENTER);
                ui::text(mem, &tot_t, RECT { left: l.seek_bar.right + ui::sc(6), top: bt, right: l.mute_btn.left - ui::sc(4), bottom: cr.bottom }, p.dim, DT_LEFT | DT_SINGLELINE | DT_VCENTER);

                if l.seek_bar.right > l.seek_bar.left {
                    let cy = (l.seek_bar.top + l.seek_bar.bottom) / 2;
                    let th = ui::sc(4).max(2);
                    let track = RECT { left: l.seek_bar.left, top: cy - th / 2, right: l.seek_bar.right, bottom: cy + th / 2 };
                    ui::fill(mem, track, winrust_common::style::mix(p.bg, p.text, 0.18), th);
                    let frac = if dur > 0.0 { (pos / dur).clamp(0.0, 1.0) } else { 0.0 };
                    let fill_x = track.left + ((track.right - track.left) as f64 * frac).round() as i32;
                    if fill_x > track.left {
                        ui::fill(mem, RECT { left: track.left, top: track.top, right: fill_x, bottom: track.bottom }, p.accent, th);
                    }
                    let kr = ui::sc(if s.hover == Hit::SeekBar || s.scrub_seek { 7 } else { 5 });
                    ui::fill(mem, RECT { left: fill_x - kr, top: cy - kr, right: fill_x + kr, bottom: cy + kr }, p.accent, kr * 2);
                }

                if s.hover == Hit::MuteBtn {
                    ui::fill(mem, l.mute_btn, winrust_common::style::mix(p.bg, p.text, 0.14), ui::sc(8));
                }
                SelectObject(mem, f_icon);
                ui::text(mem, if muted || vol <= 0.001 { "\u{E74F}" } else { "\u{E767}" }, l.mute_btn, p.text, DT_CENTER | DT_SINGLELINE | DT_VCENTER);
                if l.vol_bar.right > l.vol_bar.left {
                    let cy = (l.vol_bar.top + l.vol_bar.bottom) / 2;
                    let th = ui::sc(4).max(2);
                    let track = RECT { left: l.vol_bar.left, top: cy - th / 2, right: l.vol_bar.right, bottom: cy + th / 2 };
                    ui::fill(mem, track, winrust_common::style::mix(p.bg, p.text, 0.18), th);
                    let v = if muted { 0.0 } else { vol };
                    let vx = track.left + ((track.right - track.left) as f64 * v as f64).round() as i32;
                    if vx > track.left {
                        ui::fill(mem, RECT { left: track.left, top: track.top, right: vx, bottom: track.bottom }, p.accent, th);
                    }
                }
            } else if s.kind == Kind::Pdf {
                let can_prev = s.pdf_page > 0;
                let can_next = s.pdf_total > 0 && s.pdf_page + 1 < s.pdf_total;
                if can_prev && s.hover == Hit::PdfPrev {
                    ui::fill(mem, l.pdf_prev, winrust_common::style::mix(p.bg, p.text, 0.14), ui::sc(8));
                }
                if can_next && s.hover == Hit::PdfNext {
                    ui::fill(mem, l.pdf_next, winrust_common::style::mix(p.bg, p.text, 0.14), ui::sc(8));
                }
                SelectObject(mem, f_icon);
                ui::text(mem, "\u{E76B}", l.pdf_prev, if can_prev { p.text } else { p.dim }, DT_CENTER | DT_SINGLELINE | DT_VCENTER);
                ui::text(mem, "\u{E76C}", l.pdf_next, if can_next { p.text } else { p.dim }, DT_CENTER | DT_SINGLELINE | DT_VCENTER);
                SelectObject(mem, f_sub);
                let lbl = if s.pdf_total > 0 {
                    format!("{} / {}", s.pdf_page + 1, s.pdf_total)
                } else {
                    "...".to_string()
                };
                ui::text(mem, &lbl, RECT { left: l.pdf_prev.right, top: bt, right: l.pdf_next.left, bottom: cr.bottom }, p.text, DT_CENTER | DT_SINGLELINE | DT_VCENTER);
            }
        }

        // Crisp 1px outer frame border
        let border = p.line;
        ui::fill_rect_solid(mem, &RECT { left: 0, top: 0, right: cr.right, bottom: 1 }, border);
        ui::fill_rect_solid(mem, &RECT { left: 0, top: cr.bottom - 1, right: cr.right, bottom: cr.bottom }, border);
        ui::fill_rect_solid(mem, &RECT { left: 0, top: 0, right: 1, bottom: cr.bottom }, border);
        ui::fill_rect_solid(mem, &RECT { left: cr.right - 1, top: 0, right: cr.right, bottom: cr.bottom }, border);

        SelectObject(mem, old_f);
        DeleteObject(f_title as _);
        DeleteObject(f_sub as _);
        DeleteObject(f_icon as _);
        DeleteObject(f_mono as _);
    });

    BitBlt(wdc, 0, 0, cr.right, cr.bottom, mem, 0, 0, SRCCOPY);
    SelectObject(mem, old_bmp);
    DeleteObject(bmp);
    DeleteDC(mem);
    EndPaint(hwnd, &ps);
}

unsafe fn handle_media_event(hwnd: HWND, ev: MediaEvent) {
    let step = QL.with_borrow_mut(|slot| {
        let s = slot.as_mut()?;
        let m = s.media.as_mut()?;
        if ev.epoch != m.epoch {
            return None;
        }
        Some((m.epoch, m.handle(), m.volume, m.muted, ev))
    });
    let Some((epoch, handle, vol, muted, ev)) = step else { return };

    match ev.kind {
        MediaEventKind::ItemCreated => {
            if let Some(item) = ev.item
                && let Err(err) = handle.set_media_item(&item)
            {
                fail_media(epoch, err);
            }
        }
        MediaEventKind::ItemReady => {
            // Start playback at 0.0 volume and fade in smoothly over FADE_ATTACK_MS to avoid opening pops.
            let initial_vol = if muted || vol <= 0.001 { vol } else { 0.0 };
            let dur = handle.start_ready(initial_vol, muted);
            let start_attack = QL.with_borrow_mut(|slot| {
                let Some(m) = slot.as_mut().and_then(|s| s.media.as_mut()) else { return false };
                if m.epoch != epoch {
                    return false;
                }
                m.ready = true;
                m.ended = false;
                m.playing = true;
                m.duration_secs = dur;
                m.cached_pos = 0.0;
                m.seek_in_flight = false;
                if !m.muted && m.volume > 0.001 {
                    m.fade_gain = 0.0;
                    m.fade = AudioFade::Attack { from_gain: 0.0, started: Instant::now() };
                    true
                } else {
                    m.fade_gain = 1.0;
                    m.fade = AudioFade::Idle;
                    false
                }
            });
            if start_attack {
                SetTimer(hwnd, TIMER_FADE, FADE_TICK_MS, None);
            }
        }
        MediaEventKind::PositionSet => {
            let start_attack = QL.with_borrow_mut(|slot| {
                let Some(m) = slot.as_mut().and_then(|s| s.media.as_mut()) else { return false };
                if m.epoch != epoch {
                    return false;
                }
                m.seek_in_flight = false;
                if matches!(m.fade, AudioFade::SeekWaitReady { .. }) {
                    m.fade_gain = 0.0;
                    m.fade = AudioFade::Attack { from_gain: 0.0, started: Instant::now() };
                    return true;
                }
                false
            });
            if start_attack {
                SetTimer(hwnd, TIMER_FADE, FADE_TICK_MS, None);
            }
        }
        MediaEventKind::Ended => {
            QL.with_borrow_mut(|slot| {
                if let Some(m) = slot.as_mut().and_then(|s| s.media.as_mut())
                    && m.epoch == epoch
                {
                    m.playing = false;
                    m.ended = true;
                    m.cached_pos = m.duration_secs;
                }
            });
        }
        MediaEventKind::Error(code) => {
            fail_media(epoch, format!("Media Foundation error 0x{:08X}", code as u32));
        }
    }
    InvalidateRect(hwnd, ptr::null(), 0);
}

unsafe fn fail_media(epoch: u64, err: String) {
    let old = QL.with_borrow_mut(|slot| {
        let s = slot.as_mut()?;
        if s.media.as_ref().is_none_or(|m| m.epoch != epoch) {
            return None;
        }
        let m = s.media.take();
        s.content = ViewContent::Error(err, None);
        m
    });
    if let Some(m) = old {
        m.shutdown();
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (x, y) = ((lp & 0xFFFF) as i16 as i32, ((lp >> 16) & 0xFFFF) as i16 as i32);
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => { paint(hwnd); 0 }
        WM_ACTIVATE => {
            let state = (wp & 0xFFFF) as u32;
            if state == WA_INACTIVE && !OPENING.get() && !STEPPING.get() {
                // Clicking anywhere outside Quick Look dismisses it immediately (just like clicking '×').
                let epoch = REQ_GEN.load(Relaxed);
                DISMISS_EPOCH.set(Some(epoch));
                ShowWindow(hwnd, SW_HIDE);
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
            0
        }
        WM_CLOSE => {
            if let Some(ep) = DISMISS_EPOCH.take()
                && ep != REQ_GEN.load(Relaxed)
            {
                return 0;
            }
            close();
            0
        }
        WM_NCHITTEST => {
            let def = DefWindowProcW(hwnd, msg, wp, lp);
            if def != HTCLIENT as isize {
                return def;
            }
            let mut pt = POINT { x, y };
            ScreenToClient(hwnd, &mut pt);
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut cr);
            let kind = QL.with_borrow(|q| q.as_ref().map_or(Kind::Info, |s| s.kind));
            if pt.y >= 0 && pt.y < header_h() && hit_test(cr, kind, pt.x, pt.y) == Hit::None {
                return HTCAPTION as isize;
            }
            HTCLIENT as isize
        }
        WM_SIZE => {
            let mut wr: RECT = std::mem::zeroed();
            if GetWindowRect(hwnd, &mut wr) != 0 {
                SAVED_SIZE.set((wr.right - wr.left, wr.bottom - wr.top));
            }
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut cr);
            let resize_job: Option<(PlayerHandle, RECT)> = QL.with_borrow(|slot| {
                let s = slot.as_ref()?;
                let m = s.media.as_ref()?;
                Some((m.handle(), content_rect(cr, s.kind)))
            });
            if let Some((handle, r)) = resize_job {
                handle.resize_video(r);
            }
            InvalidateRect(hwnd, ptr::null(), 0);
            0
        }
        WM_TIMER if wp == TIMER_MEDIA => {
            let need_paint = QL.with_borrow(|slot| {
                slot.as_ref().is_some_and(|s| s.media.as_ref().is_some_and(|m| m.ready && m.playing))
            });
            if need_paint {
                InvalidateRect(hwnd, ptr::null(), 0);
            }
            0
        }
        WM_TIMER if wp == TIMER_FADE => {
            on_fade_timer(hwnd);
            0
        }
        WM_COMMAND if wp == 1001 => {
            do_toggle_play(hwnd);
            InvalidateRect(hwnd, ptr::null(), 0);
            0
        }
        WM_COMMAND if wp == 1002 => {
            let handle = QL.with_borrow(|slot| slot.as_ref().and_then(|s| s.media.as_ref()).filter(|m| m.ready).map(MediaSession::handle));
            if let Some(h) = handle {
                h.update_video();
            }
            0
        }
        m if m == wm::WM_QL_READY => {
            let msg = *Box::from_raw(wp as *mut LoadedMsg);
            QL.with_borrow_mut(|slot| {
                let Some(s) = slot.as_mut() else { return };
                if msg.epoch != s.req_gen { return; }
                match msg.payload {
                    Payload::Image(Ok(bmp)) => s.content = ViewContent::Image(bmp),
                    Payload::Image(Err(e)) => s.content = ViewContent::Error(e, None),
                    Payload::Pdf(Ok(pdf)) => {
                        s.pdf_page = pdf.page;
                        s.pdf_total = pdf.total_pages;
                        s.content = ViewContent::Pdf(pdf);
                    }
                    Payload::Pdf(Err(e)) => s.content = ViewContent::Error(e, None),
                    Payload::Audio(info) => {
                        if matches!(s.content, ViewContent::Audio(_)) {
                            s.content = ViewContent::Audio(Some(info));
                        }
                    }
                    Payload::VideoFallback(thumb) => {
                        if let ViewContent::Error(_, slot_thumb) = &mut s.content {
                            *slot_thumb = thumb;
                        }
                    }
                    Payload::Text(Ok(t)) => s.content = ViewContent::Text(t),
                    Payload::Text(Err(e)) => s.content = ViewContent::Error(e, None),
                    Payload::Info(info) => s.content = ViewContent::Info(info),
                }
            });
            InvalidateRect(hwnd, ptr::null(), 0);
            0
        }
        m if m == wm::WM_QL_MEDIA => {
            let ev = *Box::from_raw(wp as *mut MediaEvent);
            handle_media_event(hwnd, ev);
            0
        }
        WM_MOUSEMOVE => {
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut cr);
            enum MoveAct { None, Seek, Vol, Repaint, Track(bool) }
            let act = QL.with_borrow_mut(|slot| {
                let Some(s) = slot.as_mut() else { return MoveAct::None };
                if s.scrub_seek {
                    return MoveAct::Seek;
                }
                if s.scrub_vol {
                    return MoveAct::Vol;
                }
                if let Some((px, py)) = s.pan_drag {
                    s.pan.0 += (x - px) as f64;
                    s.pan.1 += (y - py) as f64;
                    s.pan_drag = Some((x, y));
                    return MoveAct::Repaint;
                }
                let h = hit_test(cr, s.kind, x, y);
                let changed = h != s.hover;
                if changed {
                    s.hover = h;
                }
                if !s.tracking {
                    s.tracking = true;
                    return MoveAct::Track(changed);
                }
                if changed { MoveAct::Repaint } else { MoveAct::None }
            });
            match act {
                MoveAct::Seek => {
                    update_scrub_at_x(hwnd, cr, x);
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                MoveAct::Vol => {
                    do_vol_at_x(cr, x);
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                MoveAct::Repaint => { InvalidateRect(hwnd, ptr::null(), 0); }
                MoveAct::Track(changed) => {
                    let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    TrackMouseEvent(&mut tme);
                    if changed { InvalidateRect(hwnd, ptr::null(), 0); }
                }
                MoveAct::None => {}
            }
            0
        }
        WM_MOUSELEAVE => {
            QL.with_borrow_mut(|slot| {
                if let Some(s) = slot.as_mut() {
                    s.tracking = false;
                    s.hover = Hit::None;
                }
            });
            InvalidateRect(hwnd, ptr::null(), 0);
            0
        }
        WM_LBUTTONDOWN => {
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut cr);
            enum Act { None, Close, Open, Play, Seek, Mute, Vol, PdfPrev, PdfNext, Pan }
            let act = QL.with_borrow_mut(|slot| {
                let Some(s) = slot.as_mut() else { return Act::None };
                match hit_test(cr, s.kind, x, y) {
                    Hit::CloseBtn => Act::Close,
                    Hit::OpenBtn => Act::Open,
                    Hit::PlayBtn => Act::Play,
                    Hit::SeekBar => {
                        s.scrub_seek = true;
                        Act::Seek
                    }
                    Hit::MuteBtn => Act::Mute,
                    Hit::VolBar => {
                        s.scrub_vol = true;
                        Act::Vol
                    }
                    Hit::PdfPrev => Act::PdfPrev,
                    Hit::PdfNext => Act::PdfNext,
                    Hit::None => {
                        let area = content_rect(cr, s.kind);
                        let in_content = pt_in(area, x, y);
                        if matches!(s.kind, Kind::Image | Kind::Pdf) && s.zoom > 0.0 && in_content {
                            s.pan_drag = Some((x, y));
                            Act::Pan
                        } else if s.kind == Kind::Audio && in_content {
                            Act::Play
                        } else {
                            Act::None
                        }
                    }
                }
            });
            // Perform all Win32 capture and COM media calls OUTSIDE the QL borrow!
            match act {
                Act::Close => close(),
                Act::Open => {
                    let target = QL.with_borrow(|q| q.as_ref().map(|s| (s.owner, s.path.clone())));
                    close();
                    if let Some((owner, p)) = target {
                        activate(owner, p, false);
                    }
                }
                Act::Play => {
                    do_toggle_play(hwnd);
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                Act::Seek => {
                    SetCapture(hwnd);
                    begin_scrub_at_x(hwnd, cr, x);
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                Act::Mute => {
                    do_toggle_mute();
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                Act::Vol => {
                    SetCapture(hwnd);
                    do_vol_at_x(cr, x);
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                Act::Pan => {
                    SetCapture(hwnd);
                }
                Act::PdfPrev => request_pdf_page(-1),
                Act::PdfNext => request_pdf_page(1),
                Act::None => { InvalidateRect(hwnd, ptr::null(), 0); }
            }
            0
        }
        WM_LBUTTONUP | WM_CAPTURECHANGED => {
            let is_up = msg == WM_LBUTTONUP;
            // Clear drag flags BEFORE calling ReleaseCapture() — ReleaseCapture synchronously fires WM_CAPTURECHANGED!
            let (need_release, commit_seek, resume_attack) = QL.with_borrow_mut(|slot| {
                let Some(s) = slot.as_mut() else { return (false, None, false) };
                let was_seek = s.scrub_seek;
                let final_pos = s.scrub_pos.take();
                let active = s.scrub_seek || s.scrub_vol || s.pan_drag.is_some();
                s.scrub_seek = false;
                s.scrub_vol = false;
                s.pan_drag = None;
                let mut resume = false;
                if was_seek && !is_up
                    && let Some(m) = s.media.as_mut()
                    && matches!(m.fade, AudioFade::ScrubSilent { .. })
                {
                    m.fade = AudioFade::Attack { from_gain: m.fade_gain, started: Instant::now() };
                    resume = true;
                }
                (active && is_up, (was_seek && is_up).then_some(final_pos).flatten(), resume)
            });
            if need_release && GetCapture() == hwnd {
                ReleaseCapture();
            }
            if let Some(pos) = commit_seek {
                do_seek_secs(hwnd, pos);
            } else if resume_attack {
                SetTimer(hwnd, TIMER_FADE, FADE_TICK_MS, None);
            }
            InvalidateRect(hwnd, ptr::null(), 0);
            0
        }
        WM_LBUTTONDBLCLK => {
            QL.with_borrow_mut(|slot| {
                if let Some(s) = slot.as_mut() {
                    if matches!(s.kind, Kind::Image | Kind::Pdf) {
                        s.zoom = 0.0;
                        s.pan = (0.0, 0.0);
                        s.pdf_scroll = 0;
                    }
                }
            });
            InvalidateRect(hwnd, ptr::null(), 0);
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp >> 16) & 0xFFFF) as i16 as i32;
            let ctrl = (wp & 0x0008) != 0;
            let kind = QL.with_borrow(|q| q.as_ref().map_or(Kind::Info, |s| s.kind));
            match kind {
                Kind::Image => {
                    QL.with_borrow_mut(|slot| {
                        if let Some(s) = slot.as_mut() {
                            let cur = if s.zoom > 0.0 { s.zoom } else { 1.0 };
                            let factor = if delta > 0 { 1.15 } else { 1.0 / 1.15 };
                            s.zoom = (cur * factor).clamp(0.15, 8.0);
                        }
                    });
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                Kind::Pdf if ctrl => {
                    QL.with_borrow_mut(|slot| {
                        if let Some(s) = slot.as_mut() {
                            let cur = if s.zoom > 0.0 { s.zoom } else { 1.0 };
                            let factor = if delta > 0 { 1.15 } else { 1.0 / 1.15 };
                            s.zoom = (cur * factor).clamp(0.3, 4.0);
                        }
                    });
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                Kind::Pdf => {
                    request_pdf_page(if delta > 0 { -1 } else { 1 });
                }
                Kind::Text => {
                    QL.with_borrow_mut(|slot| {
                        if let Some(s) = slot.as_mut() {
                            s.text_scroll = (s.text_scroll - (delta / 40)).max(0);
                        }
                    });
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                Kind::Video | Kind::Audio => {
                    let cur = QL.with_borrow(|q| q.as_ref().map_or(0.85, |s| s.volume));
                    let step = if delta > 0 { 0.05 } else { -0.05 };
                    do_set_volume(cur + step);
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                Kind::Info => {}
            }
            0
        }
        WM_KEYDOWN => {
            let vk = wp as u32;
            let ctrl = unsafe { GetKeyState(VK_CONTROL as i32) < 0 };
            let kind = QL.with_borrow(|q| q.as_ref().map_or(Kind::Info, |s| s.kind));
            match vk as u16 {
                VK_SPACE | VK_ESCAPE => {
                    let owner = QL.with_borrow(|q| q.as_ref().map(|s| s.owner));
                    close();
                    if let Some(owner) = owner {
                        if !owner.is_null() {
                            SetForegroundWindow(owner);
                            let list = ST.with_borrow(|st| st.list);
                            if !list.is_null() { SetFocus(list); }
                        }
                    }
                }
                VK_RETURN => {
                    let target = QL.with_borrow(|q| q.as_ref().map(|s| (s.owner, s.path.clone())));
                    close();
                    if let Some((owner, p)) = target {
                        activate(owner, p, false);
                    }
                }
                VK_UP => {
                    if kind == Kind::Text && !ctrl {
                        QL.with_borrow_mut(|q| if let Some(s) = q.as_mut() { s.text_scroll = (s.text_scroll - 3).max(0); });
                        InvalidateRect(hwnd, ptr::null(), 0);
                    } else if kind == Kind::Pdf && !ctrl {
                        request_pdf_page(-1);
                    } else {
                        step_explorer_selection(-1);
                    }
                }
                VK_DOWN => {
                    if kind == Kind::Text && !ctrl {
                        QL.with_borrow_mut(|q| if let Some(s) = q.as_mut() { s.text_scroll += 3; });
                        InvalidateRect(hwnd, ptr::null(), 0);
                    } else if kind == Kind::Pdf && !ctrl {
                        request_pdf_page(1);
                    } else {
                        step_explorer_selection(1);
                    }
                }
                VK_LEFT => {
                    if matches!(kind, Kind::Video | Kind::Audio) {
                        do_seek_relative(hwnd, -5.0);
                        InvalidateRect(hwnd, ptr::null(), 0);
                    } else if kind == Kind::Pdf {
                        request_pdf_page(-1);
                    } else {
                        step_explorer_selection(-1);
                    }
                }
                VK_RIGHT => {
                    if matches!(kind, Kind::Video | Kind::Audio) {
                        do_seek_relative(hwnd, 5.0);
                        InvalidateRect(hwnd, ptr::null(), 0);
                    } else if kind == Kind::Pdf {
                        request_pdf_page(1);
                    } else {
                        step_explorer_selection(1);
                    }
                }
                VK_PRIOR => {
                    if kind == Kind::Pdf { request_pdf_page(-1); }
                    else if kind == Kind::Text {
                        QL.with_borrow_mut(|q| if let Some(s) = q.as_mut() { s.text_scroll = (s.text_scroll - 20).max(0); });
                        InvalidateRect(hwnd, ptr::null(), 0);
                    }
                }
                VK_NEXT => {
                    if kind == Kind::Pdf { request_pdf_page(1); }
                    else if kind == Kind::Text {
                        QL.with_borrow_mut(|q| if let Some(s) = q.as_mut() { s.text_scroll += 20; });
                        InvalidateRect(hwnd, ptr::null(), 0);
                    }
                }
                0x4B => { // 'K' play/pause
                    do_toggle_play(hwnd);
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                0x4D => { // 'M' mute
                    do_toggle_mute();
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                VK_OEM_PLUS | VK_ADD => {
                    QL.with_borrow_mut(|q| if let Some(s) = q.as_mut() {
                        if matches!(s.kind, Kind::Image | Kind::Pdf) {
                            let cur = if s.zoom > 0.0 { s.zoom } else { 1.0 };
                            s.zoom = (cur * 1.2).min(8.0);
                        }
                    });
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                VK_OEM_MINUS | VK_SUBTRACT => {
                    QL.with_borrow_mut(|q| if let Some(s) = q.as_mut() {
                        if matches!(s.kind, Kind::Image | Kind::Pdf) {
                            let cur = if s.zoom > 0.0 { s.zoom } else { 1.0 };
                            s.zoom = (cur / 1.2).max(0.15);
                        }
                    });
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                0x30 => { // '0' reset zoom
                    QL.with_borrow_mut(|q| if let Some(s) = q.as_mut() { s.zoom = 0.0; s.pan = (0.0, 0.0); s.pdf_scroll = 0; });
                    InvalidateRect(hwnd, ptr::null(), 0);
                }
                _ => {}
            }
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_MEDIA);
            KillTimer(hwnd, TIMER_FADE);
            REQ_GEN.fetch_add(1, Relaxed);
            DISMISS_EPOCH.set(None);
            // Take QlState out of RefCell BEFORE calling media.shutdown() so DestroyWindow/COM never re-enter QL!
            let taken = QL.with_borrow_mut(Option::take);
            if let Some(mut s) = taken {
                if let Some(m) = s.media.take() {
                    m.shutdown();
                }
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fitted_rect_preserves_aspect_and_centers_inside_area() {
        let area = RECT { left: 0, top: 40, right: 800, bottom: 640 }; // 800x600
        let r = fitted_rect(area, 1600, 800, 0.0, (0.0, 0.0), 0);
        assert_eq!(r.right - r.left, 800);
        assert_eq!(r.bottom - r.top, 400);
        assert_eq!(r.top, 140);
        assert_eq!(r.bottom, 540);
    }

    #[test]
    fn seek_and_volume_bars_span_full_bottom_bar_height() {
        ui::set_dpi(96);
        let rc = RECT { left: 0, top: 0, right: 920, bottom: 660 };
        let l = compute_layout(rc, Kind::Audio);
        let bt = rc.bottom - bar_h(Kind::Audio);
        assert_eq!(l.seek_bar.top, bt);
        assert_eq!(l.seek_bar.bottom, rc.bottom);
        let mid_x = (l.seek_bar.left + l.seek_bar.right) / 2;
        assert!(hit_test(rc, Kind::Audio, mid_x, bt + 1) == Hit::SeekBar);
        assert!(hit_test(rc, Kind::Audio, mid_x, rc.bottom - 1) == Hit::SeekBar);
        assert!(hit_test(rc, Kind::Audio, mid_x, bt - 1) == Hit::None);
    }

    #[test]
    fn quicklook_loads_image_without_stuck_loading_and_dismisses_on_deactivate() {
        use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
        unsafe { let _ = OleInitialize(None); }

        // Create a valid tiny 2x2 24-bit BMP image on disk.
        let base = std::env::temp_dir().join(format!("rx-ql-img-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let img_path = base.join("sample.bmp");
        let mut bmp = Vec::new();
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&(54u32 + 16).to_le_bytes()); // file size
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&54u32.to_le_bytes()); // pixel offset
        bmp.extend_from_slice(&40u32.to_le_bytes()); // DIB header size
        bmp.extend_from_slice(&2i32.to_le_bytes()); // width
        bmp.extend_from_slice(&2i32.to_le_bytes()); // height
        bmp.extend_from_slice(&1u16.to_le_bytes()); // planes
        bmp.extend_from_slice(&24u16.to_le_bytes()); // bpp
        bmp.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
        bmp.extend_from_slice(&16u32.to_le_bytes()); // image size (2 rows * 8 bytes padded)
        bmp.extend_from_slice(&[0u8; 16]);
        bmp.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 0, 0, 255, 255, 255, 255, 0, 0]);
        std::fs::write(&img_path, &bmp).unwrap();

        let owner = unsafe {
            let inst = GetModuleHandleW(ptr::null());
            CreateWindowExW(0, w("STATIC").as_ptr(), ptr::null(), WS_POPUP, 0, 0, 200, 200, ptr::null_mut(), ptr::null_mut(), inst, ptr::null())
        };
        assert!(!owner.is_null());

        unsafe { show_path(owner, img_path.clone(), false) };
        let ql_hwnd = QL.with_borrow(|q| q.as_ref().map(|s| s.hwnd)).expect("ql window");
        assert!(!ql_hwnd.is_null());

        // Pump messages until WM_QL_READY delivers the decoded image (must NOT stay ViewContent::Loading).
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        let mut loaded_dims = None;
        while Instant::now() < deadline {
            while unsafe { PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
                unsafe { TranslateMessage(&msg); DispatchMessageW(&msg); }
            }
            loaded_dims = QL.with_borrow(|q| match q.as_ref().map(|s| &s.content) {
                Some(ViewContent::Image(b)) => Some((b.orig_w, b.orig_h)),
                _ => None,
            });
            if loaded_dims.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(loaded_dims, Some((2, 2)), "image must decode and leave Loading state");

        // Simulating a scrub/pan capture release must NOT panic via re-entrant WM_CAPTURECHANGED.
        QL.with_borrow_mut(|q| if let Some(s) = q.as_mut() { s.scrub_seek = true; });
        unsafe {
            SetCapture(ql_hwnd);
            SendMessageW(ql_hwnd, WM_LBUTTONUP, 0, 0);
        }

        // Clicking outside sends WM_ACTIVATE(WA_INACTIVE) -> hides immediately and closes via WM_CLOSE.
        unsafe { SendMessageW(ql_hwnd, WM_ACTIVATE, WA_INACTIVE as usize, 0) };
        assert!(!is_open(), "Quick Look must hide immediately on click outside");
        while unsafe { PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            unsafe { TranslateMessage(&msg); DispatchMessageW(&msg); }
        }
        assert!(QL.with_borrow(Option::is_none), "Quick Look state must be cleaned up after WM_CLOSE");

        unsafe {
            DestroyWindow(owner);
            OleUninitialize();
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
