//! The on-screen buttons (#1743): previous, rotate, print, next. They come up over the bottom of the picture when the mouse
//! moves and go again once it rests elsewhere, in full screen with the pointer. Each does what its key does.
use crate::{APP, full, wide, wndproc::{KeyAction, run}};
use std::{cell::Cell, ptr::{null, null_mut}};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};
use winrust_common::style::{icon_face, mix, pal, style};

const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_HIDE: usize = 2;
const HIDE_MS: u32 = 2000;
const OPACITY: u8 = 235;

/// From left to right. The glyphs are in Segoe Fluent Icons and Segoe MDL2 Assets.
const BUTTONS: [(KeyAction, &str); 4] = [
    (KeyAction::Prev, "\u{E76B}"),
    (KeyAction::Rotate(true), "\u{E7AD}"),
    (KeyAction::Print, "\u{E749}"),
    (KeyAction::Next, "\u{E76C}"),
];
const COUNT: usize = BUTTONS.len();

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Edge {
    Prev,
    Next,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Target {
    Bar(usize),
    Edge(Edge),
}

impl Target {
    fn action(self) -> KeyAction {
        match self {
            Self::Bar(i) => BUTTONS[i].0,
            Self::Edge(Edge::Prev) => KeyAction::Prev,
            Self::Edge(Edge::Next) => KeyAction::Next,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Bar {
    shown: bool,
    bar_shown: bool,
    hot: Option<Target>,
    pressed: Option<Target>,
    at: (i32, i32), // where the mouse was last: Windows also sends WM_MOUSEMOVE for a mouse that did not move
}
thread_local! { static BAR: Cell<Bar> = const { Cell::new(Bar { shown: false, bar_shown: false, hot: None, pressed: None, at: (-1, -1) }) } }

/// Height of the bottom hover zone that reveals the bottom toolbar (rotate/print/prev/next).
fn bottom_zone_h(ch: i32, dpi: i32) -> i32 {
    if ch <= 0 { return 0; }
    (100 * dpi / 96).min(ch / 3)
}

/// True when client point `p` is near the bottom edge so the bottom toolbar should appear.
fn in_bottom_zone(cw: i32, ch: i32, dpi: i32, p: (i32, i32)) -> bool {
    let zh = bottom_zone_h(ch, dpi);
    zh > 0 && p.0 >= 0 && p.0 < cw && p.1 >= ch - zh && p.1 < ch
}

/// The buttons side by side at the bottom centre; None when the window is too small for them.
fn layout(cw: i32, ch: i32, dpi: i32) -> Option<[RECT; COUNT]> {
    let (side, margin) = (44 * dpi / 96, 16 * dpi / 96);
    let (left, top) = ((cw - side * COUNT as i32) / 2, ch - margin - side);
    // the hint needs its room above them
    (left >= margin && top >= side + margin).then(|| std::array::from_fn(|i| RECT { left: left + side * i as i32, top, right: left + side * (i as i32 + 1), bottom: top + side }))
}

fn hit(rects: &[RECT; COUNT], (x, y): (i32, i32)) -> Option<usize> {
    rects.iter().position(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
}

/// Generous horizontal click/hover strip width along each vertical edge (18% of width, 100..=240 DIP, capped at 25%).
fn edge_width(cw: i32, dpi: i32) -> i32 {
    if cw <= 0 { return 0; }
    let min_w = 100 * dpi / 96;
    let max_w = 240 * dpi / 96;
    ((cw as f64 * 0.18).round() as i32).clamp(min_w, max_w).min(cw / 4)
}

/// The vertical pill button drawn at the vertical midpoint of the left or right edge.
fn edge_button_rect(cw: i32, ch: i32, dpi: i32, edge: Edge) -> Option<RECT> {
    let (bw, bh, margin) = (32 * dpi / 96, 56 * dpi / 96, 12 * dpi / 96);
    if cw < bw * 2 + margin * 3 || ch < bh + margin * 2 {
        return None;
    }
    let top = (ch - bh) / 2;
    let left = match edge {
        Edge::Prev => margin,
        Edge::Next => cw - margin - bw,
    };
    Some(RECT { left, top, right: left + bw, bottom: top + bh })
}

/// Maps a client point to a bottom-bar button (when shown) or a full-height left/right edge zone.
fn target_at(cw: i32, ch: i32, dpi: i32, p: (i32, i32), idx: usize, count: usize, bar_shown: bool) -> Option<Target> {
    if count == 0 || p.0 < 0 || p.0 >= cw || p.1 < 0 || p.1 >= ch {
        return None;
    }
    if bar_shown {
        if let Some(i) = layout(cw, ch, dpi).and_then(|r| hit(&r, p)) {
            return Some(Target::Bar(i));
        }
    }
    let ew = edge_width(cw, dpi);
    if ew > 0 {
        if p.0 < ew && idx > 0 {
            return Some(Target::Edge(Edge::Prev));
        }
        if p.0 >= cw - ew && idx + 1 < count {
            return Some(Target::Edge(Edge::Next));
        }
    }
    None
}

/// Which buttons do something for picture `idx` of `count`; the others are greyed out.
fn enabled(idx: usize, count: usize, picture: bool) -> [bool; COUNT] {
    [idx > 0, picture, picture, idx + 1 < count]
}

/// The target at a client point; none in an empty window, which shows no buttons.
fn at(hwnd: HWND, p: (i32, i32), bar_shown: bool) -> Option<Target> {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(hwnd, &mut rc) };
    let (idx, count, dpi) = APP.with_borrow(|a| (!a.files.is_empty()).then_some((a.idx, a.files.len(), a.dpi)))?;
    target_at(rc.right, rc.bottom, dpi, p, idx, count, bar_shown)
}

fn set(hwnd: HWND, b: Bar) {
    let old = BAR.replace(b);
    if (old.shown, old.bar_shown, old.hot, old.pressed) != (b.shown, b.bar_shown, b.hot, b.pressed) {
        unsafe { InvalidateRect(hwnd, null(), 0) };
    }
}

fn bar_zone_at(hwnd: HWND, p: (i32, i32)) -> bool {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(hwnd, &mut rc) };
    let Some(dpi) = APP.with_borrow(|a| (!a.files.is_empty()).then_some(a.dpi)) else { return false };
    in_bottom_zone(rc.right, rc.bottom, dpi, p)
}

/// Sees every message before the viewer does; Some = it was for the buttons.
pub(crate) fn message(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    let p = ((lp & 0xFFFF) as i16 as i32, (lp >> 16) as i16 as i32);
    let b = BAR.get();
    match msg {
        WM_MOUSEMOVE if p != b.at => {
            if APP.with_borrow(|a| a.drag.is_some()) {
                return None; // the picture is being moved
            }
            let bar_shown = matches!(b.pressed, Some(Target::Bar(_))) || bar_zone_at(hwnd, p);
            set(hwnd, Bar { shown: true, bar_shown, hot: at(hwnd, p, bar_shown), at: p, ..b });
            let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
            unsafe {
                TrackMouseEvent(&mut t);
                SetTimer(hwnd, TIMER_HIDE, HIDE_MS, None);
            }
            None
        }
        WM_MOUSELEAVE => {
            let bar_shown = matches!(b.pressed, Some(Target::Bar(_)));
            set(hwnd, Bar { bar_shown, hot: None, at: (-1, -1), ..b });
            Some(0)
        }
        WM_TIMER if wp == TIMER_HIDE => {
            // asked again, not taken from `hot`: a resized window has moved its buttons
            let bar_shown = matches!(b.pressed, Some(Target::Bar(_))) || bar_zone_at(hwnd, b.at);
            let hot = at(hwnd, b.at, bar_shown);
            let shown = hot.is_some() || bar_shown || b.pressed.is_some();
            set(hwnd, Bar { shown, bar_shown, hot, ..b });
            if !shown {
                unsafe { KillTimer(hwnd, TIMER_HIDE) };
                hide_pointer(hwnd);
            }
            Some(0)
        }
        WM_SIZE if full::on() => {
            unsafe { SetTimer(hwnd, TIMER_HIDE, HIDE_MS, None) }; // for a pointer that does not move after F11
            None
        }
        // the second of two quick clicks comes as a double click; prev/next fire on press for zero release lag
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            let bar_shown = b.bar_shown || bar_zone_at(hwnd, p);
            let target = at(hwnd, p, bar_shown)?;
            unsafe { SetCapture(hwnd) };
            set(hwnd, Bar { shown: true, bar_shown, hot: Some(target), pressed: Some(target), at: p });
            if matches!(target.action(), KeyAction::Prev | KeyAction::Next) {
                run(hwnd, target.action());
                // Re-evaluate hover right away: reaching the first/last image hides the now-inactive edge button.
                let cur = BAR.get();
                set(hwnd, Bar { hot: at(hwnd, p, cur.bar_shown), at: p, ..cur });
            }
            Some(0)
        }
        WM_LBUTTONUP => {
            let target = b.pressed?;
            let bar_shown = bar_zone_at(hwnd, p);
            set(hwnd, Bar { bar_shown, pressed: None, ..b });
            unsafe { ReleaseCapture() };
            if !matches!(target.action(), KeyAction::Prev | KeyAction::Next) && at(hwnd, p, true) == Some(target) {
                run(hwnd, target.action());
                let cur = BAR.get();
                set(hwnd, Bar { hot: at(hwnd, p, cur.bar_shown), at: p, ..cur });
            }
            Some(0)
        }
        WM_CAPTURECHANGED => {
            let bar_shown = bar_zone_at(hwnd, b.at);
            set(hwnd, Bar { bar_shown, pressed: None, ..b });
            None
        }
        _ => None,
    }
}

/// In full screen the pointer goes away with the buttons; its next move brings both back (`WM_SETCURSOR`).
fn hide_pointer(hwnd: HWND) {
    let mut p = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut p);
        if full::on() && WindowFromPoint(p) == hwnd {
            SetCursor(null_mut());
        }
    }
}

fn round(dc: HDC, r: RECT, radius: i32, back: u32, border: u32) {
    let radius = if style().square() { 0 } else { radius };
    unsafe {
        let (pen, brush) = (CreatePen(PS_SOLID, 1, border), CreateSolidBrush(back));
        let (op, ob) = (SelectObject(dc, pen as _), SelectObject(dc, brush as _));
        RoundRect(dc, r.left, r.top, r.right, r.bottom, radius, radius);
        SelectObject(dc, op);
        SelectObject(dc, ob);
        DeleteObject(pen as _);
        DeleteObject(brush as _);
    }
}

fn triangle(dc: HDC, r: RECT, dpi: i32, edge: Edge, colour: u32) {
    let (cx, cy) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
    let (hw, hh) = ((4 * dpi / 96).max(3), (6 * dpi / 96).max(5));
    let pts = match edge {
        Edge::Prev => [POINT { x: cx - hw, y: cy }, POINT { x: cx + hw, y: cy - hh }, POINT { x: cx + hw, y: cy + hh }],
        Edge::Next => [POINT { x: cx + hw, y: cy }, POINT { x: cx - hw, y: cy - hh }, POINT { x: cx - hw, y: cy + hh }],
    };
    unsafe {
        let (pen, brush) = (CreatePen(PS_SOLID, 1, colour), CreateSolidBrush(colour));
        let (op, ob) = (SelectObject(dc, pen as _), SelectObject(dc, brush as _));
        Polygon(dc, pts.as_ptr(), 3);
        SelectObject(dc, op);
        SelectObject(dc, ob);
        DeleteObject(pen as _);
        DeleteObject(brush as _);
    }
}

fn text(dc: HDC, s: &str, mut r: RECT, colour: u32, font: HFONT) {
    unsafe {
        let old = SelectObject(dc, font as _);
        SetBkMode(dc, TRANSPARENT as _);
        SetTextColor(dc, colour);
        DrawTextW(dc, wide(s).as_ptr(), -1, &mut r, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
        SelectObject(dc, old);
    }
}

/// A surface in the style's colours that lets the picture through a little; `f` draws on it in client coordinates.
fn panel(dc: HDC, r: RECT, radius: i32, f: impl FnOnce(HDC)) {
    panel_fill(dc, r, radius, pal().bg, pal().line, f);
}

fn panel_fill(dc: HDC, r: RECT, radius: i32, back: u32, border: u32, f: impl FnOnce(HDC)) {
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    unsafe {
        let mem = CreateCompatibleDC(dc);
        let bmp = CreateCompatibleBitmap(dc, w, h);
        let old = SelectObject(mem, bmp as _);
        BitBlt(mem, 0, 0, w, h, dc, r.left, r.top, SRCCOPY); // stays in the round corners
        SetViewportOrgEx(mem, -r.left, -r.top, null_mut());
        round(mem, r, radius, back, border);
        f(mem);
        SetViewportOrgEx(mem, 0, 0, null_mut());
        AlphaBlend(dc, r.left, r.top, w, h, mem, 0, 0, w, h, BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: OPACITY, AlphaFormat: 0 });
        SelectObject(mem, old);
        DeleteObject(bmp as _);
        DeleteDC(mem);
    }
}

/// Draws the buttons over the painted picture.
pub(crate) fn draw(dc: HDC, cw: i32, ch: i32) {
    let b = BAR.get();
    let Some((on, dpi)) = APP.with_borrow(|a| (b.shown && !a.files.is_empty()).then(|| (enabled(a.idx, a.files.len(), a.img.is_some()), a.dpi))) else { return };
    let (p, px) = (pal(), |v: i32| v * dpi / 96);

    // Side edge navigation pill when the pointer rests inside the wide left/right edge zone.
    let active_edge = match b.pressed.or(b.hot) {
        Some(Target::Edge(e @ Edge::Prev)) if on[0] => Some(e),
        Some(Target::Edge(e @ Edge::Next)) if on[3] => Some(e),
        _ => None,
    };
    if let Some(edge) = active_edge {
        if let Some(r) = edge_button_rect(cw, ch, dpi, edge) {
            let pressed = b.pressed == Some(Target::Edge(edge));
            let back = if pressed { p.active } else { p.hover };
            panel_fill(dc, r, px(12), back, p.line, |dc| triangle(dc, r, dpi, edge, p.text));
        }
    }

    if !b.bar_shown { return; }
    let Some(rects) = layout(cw, ch, dpi) else { return };
    let bar = RECT { right: rects[COUNT - 1].right, ..rects[0] };
    let icons = unsafe { CreateFontW(-px(18), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide(icon_face()).as_ptr()) };
    panel(dc, bar, px(16), |dc| {
        for (i, r) in rects.into_iter().enumerate() {
            if on[i] && b.hot == Some(Target::Bar(i)) {
                let back = if b.pressed == Some(Target::Bar(i)) { p.active } else { p.hover };
                round(dc, RECT { left: r.left + px(4), top: r.top + px(4), right: r.right - px(4), bottom: r.bottom - px(4) }, px(10), back, back);
            }
            text(dc, BUTTONS[i].1, r, if on[i] { p.text } else { mix(p.bg, p.text, 0.3) }, icons);
        }
    });
    unsafe { DeleteObject(icons as _) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_buttons_sit_centred_at_the_bottom_and_grow_with_the_dpi() {
        for (dpi, side, margin) in [(96, 44, 16), (144, 66, 24), (192, 88, 32)] {
            let r = layout(1280, 800, dpi).expect("room for the buttons");
            assert_eq!((r[0].left, r[COUNT - 1].right), ((1280 - side * COUNT as i32) / 2, (1280 + side * COUNT as i32) / 2));
            assert!(r.iter().all(|r| (r.right - r.left, r.bottom - r.top, r.bottom) == (side, side, 800 - margin)));
        }
    }

    #[test]
    fn a_window_too_small_for_them_has_no_buttons() {
        assert!(layout(180, 800, 96).is_none());
        assert!(layout(1280, 80, 96).is_none());
        assert!(layout(0, 0, 96).is_none()); // minimised
    }

    #[test]
    fn a_click_finds_its_button_and_nothing_beside_them() {
        let r = layout(1280, 800, 96).unwrap();
        for (i, b) in r.iter().enumerate() {
            assert_eq!(hit(&r, (b.left, b.top)), Some(i));
            assert_eq!(hit(&r, (b.right - 1, b.bottom - 1)), Some(i));
        }
        assert_eq!(hit(&r, (r[0].left - 1, r[0].top)), None);
        assert_eq!(hit(&r, (r[COUNT - 1].right, r[COUNT - 1].top)), None);
        assert_eq!(hit(&r, (r[1].left, r[1].top - 1)), None);
        assert_eq!(hit(&r, (r[1].left, r[1].bottom)), None);
    }

    #[test]
    fn a_button_with_nothing_to_do_is_greyed_out() {
        assert_eq!(enabled(0, 1, true), [false, true, true, false]); // the only picture of its folder
        assert_eq!(enabled(0, 3, true), [false, true, true, true]);
        assert_eq!(enabled(1, 3, true), [true, true, true, true]);
        assert_eq!(enabled(2, 3, true), [true, true, true, false]);
        assert_eq!(enabled(1, 3, false), [true, false, false, true]); // a file that cannot be shown
    }

    #[test]
    fn wide_edge_zones_work_at_any_vertical_position_and_respect_bounds() {
        let (cw, ch, dpi) = (1280, 800, 96);
        let ew = edge_width(cw, dpi);
        assert_eq!(ew, 230);
        // Middle image (1 of 3): both edges work from top to bottom.
        for y in [0, 50, 400, 750, 799] {
            assert_eq!(target_at(cw, ch, dpi, (10, y), 1, 3, true), Some(Target::Edge(Edge::Prev)));
            assert_eq!(target_at(cw, ch, dpi, (ew - 1, y), 1, 3, true), Some(Target::Edge(Edge::Prev)));
            assert_eq!(target_at(cw, ch, dpi, (cw - ew, y), 1, 3, true), Some(Target::Edge(Edge::Next)));
            assert_eq!(target_at(cw, ch, dpi, (cw - 1, y), 1, 3, true), Some(Target::Edge(Edge::Next)));
        }
        // Center stays free for panning/double-click zoom.
        assert_eq!(target_at(cw, ch, dpi, (cw / 2, ch / 2), 1, 3, true), None);
        // First image disables left edge; last image disables right edge.
        assert_eq!(target_at(cw, ch, dpi, (10, 400), 0, 3, true), None);
        assert_eq!(target_at(cw, ch, dpi, (cw - 10, 400), 0, 3, true), Some(Target::Edge(Edge::Next)));
        assert_eq!(target_at(cw, ch, dpi, (10, 400), 2, 3, true), Some(Target::Edge(Edge::Prev)));
        assert_eq!(target_at(cw, ch, dpi, (cw - 10, 400), 2, 3, true), None);
        // Bottom bar button takes precedence over edge zones when shown.
        let r = layout(cw, ch, dpi).unwrap();
        assert_eq!(target_at(cw, ch, dpi, (r[0].left + 4, r[0].top + 4), 1, 3, true), Some(Target::Bar(0)));
        // Bottom bar stays hidden when pointer is outside the bottom hover zone.
        assert!(!in_bottom_zone(cw, ch, dpi, (cw / 2, ch / 2)));
        assert!(!in_bottom_zone(cw, ch, dpi, (cw / 2, ch - bottom_zone_h(ch, dpi) - 1)));
        assert!(in_bottom_zone(cw, ch, dpi, (cw / 2, ch - bottom_zone_h(ch, dpi))));
        assert!(in_bottom_zone(cw, ch, dpi, (cw / 2, ch - 1)));
        assert_eq!(target_at(cw, ch, dpi, (r[0].left + 4, r[0].top + 4), 1, 3, false), None);
    }
}
