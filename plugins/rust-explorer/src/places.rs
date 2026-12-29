//! rust-explorer: wallpaper, the saved window place and where the desktop icons may go.
//! (split out of main.rs; shares its items through `super::*`).

use super::*;

thread_local! {
    pub(super) static WALL_STAMP: std::cell::RefCell<Option<winrust_common::wallpaper::Stamps>> = const { std::cell::RefCell::new(None) };
    static WALL_FIT: std::cell::Cell<Option<wall::Fit>> = const { std::cell::Cell::new(None) }; // how WALL was laid out
    static WALL_BG: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) }; // desktop colour used in Fit/Center margins
}

/// The desktop's icon list covers every monitor (#125); the icons then keep to the monitors' areas (desk::Grid).
pub(super) fn place_desk_list(list: HWND) {
    set_desktop_spacing(list);
    desk::place_list(list);
    desk::relayout(list); // the bar's strips or a monitor changed
}

/// Invalidates the desktop window and its children (`WorkerW` margins + icon list) with erase so wallpaper/theme
/// updates repaint cleanly once `rs-desktop` clips its children (#3771).
pub(crate) unsafe fn redraw_desktop(h: HWND) {
    use windows_sys::Win32::Graphics::Gdi::{RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE, RedrawWindow};
    if !h.is_null() {
        unsafe { RedrawWindow(h, ptr::null(), ptr::null_mut(), RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN); }
    }
}

/// Renders the wallpaper for the current monitor layout (at start and when monitors change), freeing the old one.
pub(super) fn reload_wall() {
    let ((vx, vy, cw, ch), fit) = (virt(), wall::fit());
    WALL_FIT.set(Some(fit));
    WALL_BG.set(Some(wall::bg_color()));
    let old = WALL.replace((wall::load(vx, vy, cw, ch, fit), cw, ch)).0;
    if old != 0 { unsafe { windows_sys::Win32::Graphics::Gdi::DeleteObject(old as _) }; }
}

/// Repaints the desktop when the wallpaper was changed (#188). Without explorer a change is not always announced, so the
/// desktop's 2 s timer asks too. The first call only remembers what is there. The picture is converted in the background:
/// a slideshow changes it all day long, and a big one takes a second.
pub(super) fn follow_wallpaper(h: HWND) {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(()); // each conversion reads the choice anew, so the last one is right
    static READY: AtomicBool = AtomicBool::new(false);
    static CONVERTING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let now = winrust_common::wallpaper::stamps();
    if WALL_STAMP.replace(Some(now.clone())).is_some_and(|old| old != now) {
        let hw = h as isize;
        CONVERTING.fetch_add(1, Relaxed);
        std::thread::spawn(move || {
            let _one = ONE.lock();
            winrust_common::wallpaper::bmp(true);
            CONVERTING.fetch_sub(1, Relaxed);
            READY.store(true, Relaxed);
            unsafe { PostMessageW(hw as HWND, WM_TIMER, 7, 0) }; // the desktop's timer: back here at once
        });
    }
    // The same picture laid out another way (fill, fit, stretch, tile, center, span) or with another desktop colour changes
    // no file: asked here too (#2707, #3062). Not while a picture is being converted: reading the BMP then keeps the
    // conversion from replacing it, and the old picture stays. The conversion's own reload below takes the new layout.
    let refit = CONVERTING.load(Relaxed) == 0 && (
        WALL_FIT.get().is_some_and(|old| old != wall::fit())
        || WALL_BG.get().is_some_and(|old| old != wall::bg_color())
    );
    if READY.swap(false, Relaxed) || refit {
        reload_wall();
        let list = ST.with_borrow(|st| st.list);
        unsafe { desk_alpha::invalidate_wallpaper(list); redraw_desktop(h); }
    }
}

/// Where the file manager window was when it last closed: %APPDATA%\rust-explorer\window.txt, `max|normal left top right bottom`
/// (workspace coordinates matching `WINDOWPLACEMENT.rcNormalPosition`).
pub(crate) const PLACE_SAVE_TIMER: usize = 24;
const PLACE_SAVE_DELAY_MS: u32 = 250;

thread_local! {
    static PLACE_READY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static LAST_VISIBLE_NORMAL: std::cell::Cell<Option<RECT>> = const { std::cell::Cell::new(None) };
}

pub(super) fn place_file() -> PathBuf {
    PathBuf::from(env::var_os("APPDATA").unwrap_or_default()).join(r"rust-explorer\window.txt")
}

pub(super) fn parse_place(s: &str) -> Option<(bool, RECT)> {
    let mut it = s.split_whitespace();
    let max = match it.next()? { "max" => true, "normal" => false, _ => return None };
    let n: Vec<i32> = it.map(str::parse).collect::<Result<_, _>>().ok()?;
    let [left, top, right, bottom] = n[..] else { return None };
    (right - left >= 200 && bottom - top >= 150).then_some((max, RECT { left, top, right, bottom })) // junk or a collapsed window: default size
}

/// Converts a screen-coordinate rectangle (`GetWindowRect`) into `WINDOWPLACEMENT` workspace coordinates
/// by removing the monitor's work-area origin offset (e.g., left/top taskbar or docked bar).
pub(super) fn screen_to_workspace(r: RECT, monitor: RECT, work: RECT) -> RECT {
    let (dx, dy) = (work.left - monitor.left, work.top - monitor.top);
    RECT { left: r.left - dx, top: r.top - dy, right: r.right - dx, bottom: r.bottom - dy }
}

/// Converts a `WINDOWPLACEMENT` workspace-coordinate rectangle back into screen coordinates
/// for `CreateWindowExW` so the window is created directly on its saved monitor at that monitor's DPI.
pub(super) fn workspace_to_screen(r: RECT, monitor: RECT, work: RECT) -> RECT {
    let (dx, dy) = (work.left - monitor.left, work.top - monitor.top);
    RECT { left: r.left + dx, top: r.top + dy, right: r.right + dx, bottom: r.bottom + dy }
}

/// Computes the initial `(x, y, width, height)` for `CreateWindowExW`.
/// Creating the window directly on its saved monitor prevents `SetWindowPlacement` from teleporting
/// across mixed-DPI monitors (e.g. clicking a shortcut on a 150% DPI monitor while Explorer was saved
/// on a 100% DPI monitor), which otherwise fires `WM_DPICHANGED` and shrinks/inflates the saved size.
pub(super) fn initial_window_rect(saved: Option<(bool, RECT)>) -> (i32, i32, i32, i32) {
    use windows_sys::Win32::{
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromRect},
        UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
    };
    if let Some((_, ws)) = saved {
        let mut mi: MONITORINFO = unsafe { std::mem::zeroed() };
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        let mon = unsafe { MonitorFromRect(&ws, MONITOR_DEFAULTTONEAREST) };
        let sr = if !mon.is_null() && unsafe { GetMonitorInfoW(mon, &mut mi) } != 0 {
            workspace_to_screen(ws, mi.rcMonitor, mi.rcWork)
        } else {
            ws
        };
        return (sr.left, sr.top, (sr.right - sr.left).max(200), (sr.bottom - sr.top).max(150));
    }
    let dpi = unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        let (mut x, mut y) = (0u32, 0u32);
        if GetCursorPos(&mut pt) != 0 {
            let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            if !mon.is_null() && GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut x, &mut y) == 0 && x >= 48 {
                x as i32
            } else {
                ui::sc(96)
            }
        } else {
            ui::sc(96)
        }
    };
    let w = (1000 * dpi + 48) / 96;
    let h = (660 * dpi + 48) / 96;
    let p = winrust_common::place::centered(w, h);
    (p.x, p.y, p.w, p.h)
}

/// Decides `(maximized, workspace_rect)` to persist for a browser window.
/// - Hidden windows (`SW_HIDE`, e.g., deferred close while a file job runs) return `None` so they do not clobber saved state.
/// - Normal / Aero-Snapped / Snap-Layout windows prefer `actual_ws` (converted from `GetWindowRect`) over stale pre-snap `wp_normal`.
/// - Minimized windows keep `WPF_RESTORETOMAXIMIZED` and prefer `last_visible_normal`.
pub(super) fn resolve_place_to_save(
    show_cmd: u32,
    flags: u32,
    wp_normal: RECT,
    actual_ws: Option<RECT>,
    last_visible_normal: Option<RECT>,
) -> Option<(bool, RECT)> {
    let sane = |r: RECT| r.right - r.left >= 200 && r.bottom - r.top >= 150;
    if show_cmd == SW_HIDE as u32 {
        return None;
    }
    if show_cmd == SW_SHOWMAXIMIZED as u32 {
        let r = if sane(wp_normal) { wp_normal } else { last_visible_normal.filter(|&r| sane(r))? };
        return Some((true, r));
    }
    if show_cmd == SW_SHOWMINIMIZED as u32 {
        let max = (flags & WPF_RESTORETOMAXIMIZED) != 0;
        let r = last_visible_normal.filter(|&r| sane(r)).or_else(|| sane(wp_normal).then_some(wp_normal))?;
        return Some((max, r));
    }
    let r = actual_ws.filter(|&r| sane(r)).or_else(|| sane(wp_normal).then_some(wp_normal))?;
    Some((false, r))
}

fn visible_workspace_rect(h: HWND) -> Option<RECT> {
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
    let mut wr: RECT = unsafe { std::mem::zeroed() };
    if unsafe { GetWindowRect(h, &mut wr) } == 0 { return None; }
    if wr.right - wr.left < 200 || wr.bottom - wr.top < 150 { return None; }
    let mut mi: MONITORINFO = unsafe { std::mem::zeroed() };
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    let mon = unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) };
    if !mon.is_null() && unsafe { GetMonitorInfoW(mon, &mut mi) } != 0 {
        Some(screen_to_workspace(wr, mi.rcMonitor, mi.rcWork))
    } else {
        Some(wr)
    }
}

/// True once initial startup placement (`SetWindowPlacement` / `ShowWindow`) has completed.
pub(super) fn is_place_ready() -> bool {
    PLACE_READY.get()
}

/// Enables live geometry persistence once startup placement (`saved_place()`) has finished showing the window.
pub(super) fn mark_place_ready(h: HWND) {
    if desk() || h.is_null() { return; }
    if unsafe { IsWindowVisible(h) != 0 && IsZoomed(h) == 0 && IsIconic(h) == 0 } {
        if let Some(r) = visible_workspace_rect(h) {
            LAST_VISIBLE_NORMAL.set(Some(r));
        }
    }
    PLACE_READY.set(true);
}

/// Debounces saving the window's size and position after a move, resize, snap, maximize, or restore.
pub(super) fn schedule_place_save(h: HWND) {
    if desk() || !PLACE_READY.get() || h.is_null() { return; }
    if unsafe { GetWindowLongW(h, GWL_STYLE) as u32 & WS_OVERLAPPEDWINDOW } == 0 { return; }
    if unsafe { IsWindowVisible(h) != 0 && IsZoomed(h) == 0 && IsIconic(h) == 0 } {
        if let Some(r) = visible_workspace_rect(h) {
            LAST_VISIBLE_NORMAL.set(Some(r));
        }
    }
    unsafe { SetTimer(h, PLACE_SAVE_TIMER, PLACE_SAVE_DELAY_MS, None) };
}

pub(super) fn save_place(h: HWND) {
    if desk() || !PLACE_READY.get() || h.is_null() { return; }
    unsafe { KillTimer(h, PLACE_SAVE_TIMER) };
    if unsafe { GetWindowLongW(h, GWL_STYLE) as u32 & WS_OVERLAPPEDWINDOW } == 0 { return; }
    let visible = unsafe { IsWindowVisible(h) != 0 };
    let iconic = unsafe { IsIconic(h) != 0 };
    if !visible && !iconic { return; } // hidden by defer_job_close: keep the geometry saved before hiding
    let mut wp: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
    wp.length = size_of::<WINDOWPLACEMENT>() as u32;
    if unsafe { GetWindowPlacement(h, &mut wp) } == 0 { return; }
    let actual_ws = if visible && !iconic && unsafe { IsZoomed(h) == 0 } {
        visible_workspace_rect(h)
    } else {
        None
    };
    if let Some(r) = actual_ws {
        LAST_VISIBLE_NORMAL.set(Some(r));
    }
    let Some((max, r)) = resolve_place_to_save(wp.showCmd, wp.flags, wp.rcNormalPosition, actual_ws, LAST_VISIBLE_NORMAL.get()) else {
        return;
    };
    let text = format!("{} {} {} {} {}", if max { "max" } else { "normal" }, r.left, r.top, r.right, r.bottom);
    let f = place_file();
    let _ = fs::create_dir_all(f.parent().unwrap_or(&f));
    let tmp = f.with_extension(format!("tmp.{}", std::process::id()));
    if fs::write(&tmp, &text).is_ok() {
        if fs::rename(&tmp, &f).is_err() {
            let _ = fs::write(&f, &text);
            let _ = fs::remove_file(&tmp);
        }
    } else {
        let _ = fs::write(&f, &text);
    }
}

/// Saved width (in DIP) of the left navigation pane: %APPDATA%\rust-explorer\nav.txt.
pub(super) fn nav_file() -> PathBuf { place_file().with_file_name("nav.txt") }

pub(super) fn load_nav_w() -> Option<i32> {
    fs::read_to_string(nav_file()).ok()?.trim().parse().ok()
}

pub(super) fn save_nav_w(w: i32) {
    let f = nav_file();
    let _ = fs::create_dir_all(f.parent().unwrap_or(&f));
    let _ = fs::write(f, w.to_string());
}

/// A folder's sort order in folders.txt: `column ascending` (columns of sort_rows, 1 = ascending).
pub(super) fn parse_sort(s: &str) -> Option<(usize, bool)> {
    let (c, a) = s.trim().split_once(' ')?;
    let c: usize = c.parse().ok()?;
    (c <= 4).then_some((c, a == "1"))
}

/// Offsets a new normal window rectangle so opening a second Explorer window cascades visibly instead of
/// stacking pixel-for-pixel on top of an already-open window.
pub(super) fn cascade_rect(mut r: RECT, occupied: &[(i32, i32)], step: i32, bounds: RECT) -> RECT {
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    let max_x = (bounds.right - w).max(bounds.left);
    let max_y = (bounds.bottom - h).max(bounds.top);
    let step = step.max(1);
    for _ in 0..16 {
        if !occupied.iter().any(|&(x, y)| (x - r.left).abs() <= 4 && (y - r.top).abs() <= 4) {
            break;
        }
        let mut nx = r.left + step;
        let mut ny = r.top + step;
        if nx > max_x || ny > max_y {
            nx = bounds.left + step;
            ny = bounds.top + step;
        }
        r = RECT { left: nx.clamp(bounds.left, max_x), top: ny.clamp(bounds.top, max_y), right: nx.clamp(bounds.left, max_x) + w, bottom: ny.clamp(bounds.top, max_y) + h };
    }
    r
}

/// Cascades `r` past any already-open visible `RustExplorer` windows on the same monitor.
pub(super) fn cascade_if_occupied(own: HWND, r: RECT) -> RECT {
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect};
    struct Ctx { own: HWND, occupied: Vec<(i32, i32)> }
    unsafe extern "system" fn collect(h: HWND, lp: LPARAM) -> i32 {
        unsafe {
            let ctx = &mut *(lp as *mut Ctx);
            if h == ctx.own || IsWindowVisible(h) == 0 || IsIconic(h) != 0 { return 1; }
            let mut cls = [0u16; 32];
            let n = GetClassNameW(h, cls.as_mut_ptr(), cls.len() as i32).max(0) as usize;
            if String::from_utf16_lossy(&cls[..n.min(cls.len())]) == "RustExplorer" {
                if IsZoomed(h) == 0 && let Some(r) = visible_workspace_rect(h) {
                    ctx.occupied.push((r.left, r.top));
                } else {
                    let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
                    wp.length = size_of::<WINDOWPLACEMENT>() as u32;
                    if GetWindowPlacement(h, &mut wp) != 0 {
                        ctx.occupied.push((wp.rcNormalPosition.left, wp.rcNormalPosition.top));
                    }
                }
            }
            1
        }
    }
    let mut ctx = Ctx { own, occupied: Vec::new() };
    unsafe { EnumWindows(Some(collect), &mut ctx as *mut _ as isize) };
    if ctx.occupied.is_empty() { return r; }
    let mut mi: MONITORINFO = unsafe { std::mem::zeroed() };
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    let bounds = unsafe {
        if GetMonitorInfoW(MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST), &mut mi) != 0 {
            screen_to_workspace(mi.rcWork, mi.rcMonitor, mi.rcWork)
        } else {
            RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: GetSystemMetrics(SM_CYSCREEN) }
        }
    };
    cascade_rect(r, &ctx.occupied, ui::sc(28), bounds)
}

/// The saved place, if it is still on a monitor (one may have been unplugged since).
pub(super) fn saved_place() -> Option<(bool, RECT)> {
    use windows_sys::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromRect};
    let (max, r) = parse_place(&fs::read_to_string(place_file()).ok()?)?;
    (!unsafe { MonitorFromRect(&r, MONITOR_DEFAULTTONULL) }.is_null()).then_some((max, r))
}

/// The bar's actual edge wins over a stale work area left by its previous position.
/// A bar temporarily slid offscreen for a fullscreen window still reserves its thickness.
pub(super) fn bar_strips(side: winrust_common::style::Side, theme: winrust_common::style::Style, autohide: bool, b: RECT, sh: i32) -> (i32, i32) {
    use winrust_common::style::{Side, Style};
    if autohide || (theme == Style::Dock && side == Side::Bottom) { return (0, 0); }
    let thick = b.bottom - b.top;
    let valid_thick = thick > 0 && thick <= (sh / 4).max(1);
    if side == Side::Top {
        if valid_thick && b.top <= sh / 4 && b.bottom >= 0 { (b.bottom.max(thick), 0) } else { (0, 0) }
    } else if side == Side::Bottom {
        if valid_thick && b.bottom >= sh * 3 / 4 && b.top <= sh { (0, (sh - b.top).max(thick)) } else { (0, 0) }
    } else {
        (0, 0)
    }
}

/// What a non-autohide left/right bar reserves on the primary monitor, including when slid offscreen for fullscreen.
pub(super) fn bar_side_strips(side: winrust_common::style::Side, autohide: bool, b: RECT, sw: i32) -> (i32, i32) {
    use winrust_common::style::Side;
    if autohide { return (0, 0); }
    let thick = b.right - b.left;
    if thick <= 0 || thick > (sw / 4).max(1) { return (0, 0); }
    match side {
        Side::Left if b.left <= sw / 4 && b.right >= 0 => (b.right.max(thick), 0),
        Side::Right if b.right >= sw * 3 / 4 && b.left <= sw => (0, (sw - b.left).max(thick)),
        _ => (0, 0),
    }
}

/// What the bar reserves at the top and bottom of the screen.
pub(super) fn work_strips() -> (i32, i32) {
    let mut r: RECT = unsafe { std::mem::zeroed() };
    if unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut _ as *mut _, 0) } == 0 { return (0, 0); }
    let sh = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    let fallback = (r.top.clamp(0, (sh / 4).max(0)), (sh - r.bottom).clamp(0, (sh / 4).max(0)));
    let bar = unsafe { FindWindowW(w("topbar").as_ptr(), ptr::null()) };
    if bar.is_null() { return fallback; }
    use winrust_common::style::{self, Side, Style};
    let mut b: RECT = unsafe { std::mem::zeroed() };
    if unsafe { GetWindowRect(bar, &mut b) } == 0 { return fallback; }
    let (side, theme) = (if style::tiling_top() { Side::Top } else { style::side() }, style::bar_style());
    let floats = theme == Style::Mac && (style::glass_cfg().fill || !style::dock_apps().is_empty());
    let autohide = style::autohide() || floats;
    let bar_s = bar_strips(side, theme, autohide, b, sh);
    if bar_s == (0, 0) && !autohide && !(theme == Style::Dock && side == Side::Bottom) {
        if side == Side::Top {
            return (fallback.0, 0);
        } else if side == Side::Bottom {
            return (0, fallback.1);
        }
    }
    bar_s
}

/// What a side bar covers on the left and right (#295), including a small breathing gap.
pub(super) fn desk_sides() -> (i32, i32) {
    use winrust_common::style::{self, Side};
    let sw = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let mut r: RECT = unsafe { std::mem::zeroed() };
    let fallback = if unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut _ as *mut _, 0) } != 0 {
        (r.left.clamp(0, (sw / 4).max(0)), (sw - r.right).clamp(0, (sw / 4).max(0)))
    } else {
        (0, 0)
    };
    let pad = |(l, r): (i32, i32)| {
        let g = ui::sc(4);
        (if l > 0 { l + g } else { 0 }, if r > 0 { r + g } else { 0 })
    };
    let bar = unsafe { FindWindowW(w("topbar").as_ptr(), ptr::null()) };
    if bar.is_null() { return pad(fallback); }
    if style::autohide() { return (0, 0); }
    let mut b: RECT = unsafe { std::mem::zeroed() };
    if unsafe { GetWindowRect(bar, &mut b) } == 0 { return pad(fallback); }
    let side = style::side();
    let bar_s = bar_side_strips(side, false, b, sw);
    let raw = match side {
        Side::Left => (bar_s.0.max(fallback.0), 0),
        Side::Right => (0, bar_s.1.max(fallback.1)),
        _ => (0, 0),
    };
    pad(raw)
}

/// Margins of the desktop's icon list, from the bar's real size: its reserved strip (any height, top or bottom).
/// The dock style reserves nothing but floats over the bottom edge, so it gets a fixed gap while topbar runs.
pub(super) fn desk_top() -> i32 { work_strips().0 + ui::sc(8) }

pub(super) fn desk_bottom() -> i32 {
    let (top, reserved) = work_strips();
    if reserved > 0 { return reserved + ui::sc(4); }
    if top > 0 { return 0; } // a top bar leaves the bottom edge available for desktop icons
    let bar_up = unsafe { !FindWindowW(w("topbar").as_ptr(), ptr::null()).is_null() };
    if bar_up && matches!(winrust_common::style::bar_style(), winrust_common::style::Style::Dock | winrust_common::style::Style::Mac) { ui::sc(52) } else { ui::sc(8) }
}
