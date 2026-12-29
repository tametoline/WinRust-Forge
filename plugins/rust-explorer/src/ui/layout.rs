#![allow(unsafe_op_in_unsafe_fn)]
use super::*;
use std::path::Path;
use windows_sys::Win32::{UI::Input::KeyboardAndMouse::{GetFocus}};

// ---------- layout and hit testing ----------

pub(crate) struct Layout { pub(crate) tabs: Vec<RECT>, pub(crate) close: Vec<RECT>, pub(crate) tabs_prev: RECT, pub(crate) tabs_next: RECT, pub(crate) tab_first: usize, pub(crate) tab_visible: usize, pub(crate) plus: RECT, pub(crate) cap_min: RECT, pub(crate) cap_max: RECT, pub(crate) cap_close: RECT, pub(crate) back: RECT, pub(crate) fwd: RECT, pub(crate) up: RECT, pub(crate) reload: RECT, pub(crate) new: RECT, pub(crate) sort: RECT, pub(crate) pill: RECT, pub(crate) search: RECT, pub(crate) history: RECT, pub(crate) view: RECT, pub(crate) side: RECT, pub(crate) more: RECT, pub(crate) cmds: Vec<RECT> }

impl Layout {
    pub(crate) fn can_prev(&self) -> bool { self.tabs_prev.right > self.tabs_prev.left && self.tab_first > 0 }
    pub(crate) fn can_next(&self) -> bool { self.tabs_next.right > self.tabs_next.left && self.tab_first + self.tab_visible < self.tabs.len() }
}

pub(crate) fn rc(l: i32, t: i32, r: i32, b: i32) -> RECT { RECT { left: l, top: t, right: r, bottom: b } }

/// Width of a labeled drop-down toolbar button: glyph, translated label and chevron at the window DPI.
fn label_button_w(cache: &Cell<i32>, label: &str) -> i32 {
    if cache.get() > 0 { return cache.get(); }
    let text_w = unsafe {
        let dc = GetDC(ptr::null_mut());
        let f = font(13, 400, ui_face()) as HFONT;
        let old = SelectObject(dc, f);
        let label = w(label);
        let mut sz: SIZE = std::mem::zeroed();
        GetTextExtentPoint32W(dc, label.as_ptr(), label.len() as i32 - 1, &mut sz);
        SelectObject(dc, old);
        DeleteObject(f);
        ReleaseDC(ptr::null_mut(), dc);
        sz.cx
    };
    let width = (text_w + sc(54)).max(sc(74));
    cache.set(width);
    width
}

/// Width of the New button: glyph, the translated label and the drop-down chevron at the window DPI.
pub(crate) fn new_button_w() -> i32 {
    NEW_W.with(|c| label_button_w(c, new_label()))
}

/// Width of the Sort button: glyph, the translated label and the drop-down chevron at the window DPI.
pub(crate) fn sort_button_w() -> i32 {
    SORT_W.with(|c| label_button_w(c, sort_label()))
}

// Allow room for the full command strip and the breadcrumbs before sharing a row.
// Use only the client width so navigation and search never move the file list vertically.
fn separate_address(cw: i32) -> bool { cw < sc(1100) }

pub(crate) fn chrome_height(cw: i32) -> i32 {
    sc(CHROME_H) + if separate_address(cw) { sc(44) } else { 0 }
}

/// Whether the current chrome belongs to a top-level browser window showing integrated caption buttons.
pub(crate) fn caption_buttons_on() -> bool {
    ST.with(|c| c.try_borrow().ok().is_some_and(|s| !s.tab.is_null() && unsafe { custom_titlebar(GetParent(s.tab)) }))
}

/// Computes `(min, max, close, available_tab_strip_width)` for the integrated top row.
/// Keeps a small drag handle gap before Minimize when wide enough so overflowing tabs never block moving the window.
pub(crate) fn caption_rects(cw: i32, caption: bool) -> (RECT, RECT, RECT, i32) {
    let hidden = rc(0, 0, 0, 0);
    if !caption || cw <= 0 { return (hidden, hidden, hidden, cw.max(0)); }
    let bw = sc(46).min(cw / 3);
    if bw <= 0 { return (hidden, hidden, hidden, cw); }
    let h = sc(40);
    let close = rc(cw - bw, 0, cw, h);
    let max = rc(cw - 2 * bw, 0, cw - bw, h);
    let min = rc(cw - 3 * bw, 0, cw - 2 * bw, h);
    let drag_reserve = if min.left > sc(200) { sc(32) } else { 0 };
    (min, max, close, (min.left - drag_reserve).max(0))
}

pub(crate) fn tab_strip_width(cw: i32, caption: bool) -> i32 {
    caption_rects(cw, caption).3
}

pub(crate) fn layout(cw: i32, n: usize) -> Layout {
    layout_with_caption(cw, n, caption_buttons_on())
}

pub(crate) fn layout_with_caption(cw: i32, n: usize, caption: bool) -> Layout {
    let active = ST.with(|s| s.try_borrow().map_or(0, |s| s.active));
    let (cap_min, cap_max, cap_close, tabs_cw) = caption_rects(cw, caption);
    let TabStrip { tabs, close, prev: tabs_prev, next: tabs_next, plus, first: tab_first, visible: tab_visible } = layout_tabs(tabs_cw, n, active);
    let (by0, by1, bs) = (sc(44), sc(80), sc(36));
    let gap = sc(4);
    let step = bs + gap;
    let pad = sc(12).min(((cw - bs) / 2).max(0));
    let slots = (cw - 2 * pad + gap) / step;
    let hidden = rc(0, 0, 0, 0);
    let mut left = pad;
    let mut take_left = |priority| {
        if slots < priority { return hidden; }
        let x = left;
        left += step;
        rc(x, by0, x + bs, by1)
    };
    let back = take_left(2);
    let fwd = take_left(5);
    let up = take_left(4);
    let reload = take_left(6);
    let mut right = cw - pad;
    let mut take_right = |priority| {
        if slots < priority { return hidden; }
        let x = right;
        right -= step;
        rc(x - bs, by0, x, by1)
    };
    let more = if slots == 0 { rc(0, by0, cw, by1) } else { take_right(1) };
    let side = take_right(9);
    let view = take_right(7);
    let history = take_right(8);
    let search = take_right(3);
    let (can_new, drives) = ST.with(|s| s.try_borrow().map_or((false, false), |s| (can_create(&s.dir), this_pc(&s.dir))));
    let new_left = reload.right + sc(6);
    let new = if can_new && slots >= 9 {
        let room = search.left - new_left - sc(8);
        let width = if new_button_w() <= room { new_button_w() } else { bs };
        if width <= room { rc(new_left, by0, new_left + width, by1) } else { hidden }
    } else { hidden };
    // A separate address row frees the whole gap between navigation and Search.
    let start = new.right.max(left - gap) + sc(8);
    let reserve = if separate_address(cw) { 0 } else { sc(120) + sc(8) };
    let limit = search.left - sc(8) - reserve;
    let cmds: Vec<RECT> = if drives || slots < 8 { vec![] } else {
        (0..ps_buttons::count() as i32).map(|i| {
            let x = start + i * step;
            rc(x, by0, x + bs, by1)
        }).take_while(|r| r.right <= limit).collect()
    };
    let can_sort = !drives || searching();
    let sort_left = cmds.last().map_or(start, |r| r.right + sc(6));
    let sort = if can_sort && slots >= 8 {
        let room = limit - sort_left;
        let width = if sort_button_w() <= room { sort_button_w() } else { bs };
        if width <= room { rc(sort_left, by0, sort_left + width, by1) } else { hidden }
    } else { hidden };
    let pill = if separate_address(cw) {
        let left = sc(12).min(cw / 2);
        rc(left, sc(CHROME_H), cw - left, chrome_height(cw) - sc(8))
    } else {
        let after = if sort.right > sort.left { sort.right + sc(8) } else { cmds.last().map_or(start, |r| r.right + sc(8)) };
        rc(after, by0, search.left - sc(8), by1)
    };
    Layout { tabs, close, tabs_prev, tabs_next, tab_first, tab_visible, plus, cap_min, cap_max, cap_close, back, fwd, up, reload, new, sort, pill, search, history, view, side, more, cmds }
}

pub(crate) fn inside(r: &RECT, x: i32, y: i32) -> bool { x >= r.left && x < r.right && y >= r.top && y < r.bottom }

/// Drop zone hit inside the top tab strip when dragging folder(s) onto the chrome bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabDropZone {
    /// Drop onto the body of existing tab `idx` (opens the dragged folder in that tab).
    Tab(usize),
    /// Drop into the gap at `slot` between tabs (inserts a new tab at `slot`).
    Gap(usize),
    /// Drop onto the `+` button or empty tab-strip space (opens a new tab at the end).
    NewTab,
}

/// Pure hit-tester for folder-to-tab-bar drag & drop inside chrome client coordinates `(x, y)`.
/// - Over `+` or empty space to the right of the last tab (left of window caption buttons) -> `NewTab`.
/// - Near the seam between two tabs (or inside the physical gap between them) -> `Gap(slot)` (clamped `>= pinned_n`).
/// - Over the main body of an existing tab -> `Tab(idx)`.
pub(crate) fn tab_strip_drop_zone(l: &Layout, cw: i32, x: i32, y: i32, pinned_n: usize) -> Option<TabDropZone> {
    let strip_right = if l.cap_min.right > l.cap_min.left { l.cap_min.left } else { cw };
    if y < 0 || y >= sc(40) || x < 0 || x >= strip_right {
        return None;
    }
    if l.plus.right > l.plus.left && inside(&l.plus, x, y) {
        return Some(TabDropZone::NewTab);
    }
    let vis: Vec<(usize, RECT)> = l.tabs.iter().enumerate().filter(|(_, r)| r.right > r.left).map(|(i, &r)| (i, r)).collect();
    if vis.is_empty() {
        return Some(TabDropZone::NewTab);
    }
    for (pos, &(idx, t)) in vis.iter().enumerate() {
        let w = t.right - t.left;
        let edge = sc(8).min(w / 5);
        if x >= t.left && x < t.right {
            if x < t.left + edge {
                if idx == 0 {
                    return Some(if pinned_n == 0 { TabDropZone::Gap(0) } else { TabDropZone::Tab(0) });
                }
                return Some(if idx >= pinned_n { TabDropZone::Gap(idx) } else { TabDropZone::Tab(idx) });
            }
            if x >= t.right - edge {
                let next_slot = idx + 1;
                if next_slot >= l.tabs.len() {
                    return Some(TabDropZone::NewTab);
                }
                return Some(if next_slot >= pinned_n { TabDropZone::Gap(next_slot) } else { TabDropZone::Tab(idx) });
            }
            return Some(TabDropZone::Tab(idx));
        }
        if let Some(&(next_idx, next_t)) = vis.get(pos + 1) && x >= t.right && x < next_t.left {
            return Some(TabDropZone::Gap(next_idx.max(pinned_n)));
        }
    }
    let (first_idx, first_t) = vis[0];
    if x < first_t.left {
        return (pinned_n == 0).then_some(TabDropZone::Gap(first_idx));
    }
    // Anywhere to the right of the last visible tab (up to caption buttons): open a new tab at the end.
    Some(TabDropZone::NewTab)
}

/// The tab under (x, y), the chrome's client coordinates: files dragged over the tabs go there.
pub unsafe fn tab_at(chrome: HWND, x: i32, y: i32) -> Option<usize> {
    let mut r: RECT = std::mem::zeroed();
    GetClientRect(chrome, &mut r);
    let n = ST.with(|c| c.try_borrow().map_or(1, |s| s.tabs.len()));
    layout(r.right, n).tabs.iter().position(|t| inside(t, x, y))
}

/// Classifies screen point `(sx, sy)` into a folder-drop zone on the window's top tab strip, if inside it.
pub unsafe fn tab_strip_drop_hit(chrome: HWND, sx: i32, sy: i32) -> Option<TabDropZone> {
    if chrome.is_null() { return None; }
    let mut pt = POINT { x: sx, y: sy };
    ScreenToClient(chrome, &mut pt);
    let mut r: RECT = std::mem::zeroed();
    GetClientRect(chrome, &mut r);
    let (n, pinned_n) = ST.with(|c| {
        c.try_borrow().map_or((1, 0), |s| (s.tabs.len(), crate::navigate::pinned_tabs::pinned_count(&s.tabs)))
    });
    let l = layout(r.right, n);
    tab_strip_drop_zone(&l, r.right, pt.x, pt.y, pinned_n)
}

/// The other explorer window under the screen point `sp` (None: empty desktop, another app, or this same window).
pub(crate) unsafe fn other_explorer_at(sp: POINT, own: HWND) -> HWND {
    let hit = WindowFromPoint(sp);
    if hit.is_null() { return ptr::null_mut(); }
    let root = GetAncestor(hit, GA_ROOT);
    if root.is_null() || root == own { return ptr::null_mut(); }
    let mut cls = [0u16; 32];
    let n = GetClassNameW(root, cls.as_mut_ptr(), cls.len() as i32).max(0) as usize;
    if String::from_utf16_lossy(&cls[..n.min(cls.len())]) == "RustExplorer" { root } else { ptr::null_mut() }
}

/// Tells another explorer window that a dragged tab is over it at screen point `sp`; Some(slot) = it accepted the drop.
pub(crate) unsafe fn send_tab_hover(target: HWND, sp: POINT) -> Option<usize> {
    if target.is_null() { return None; }
    let mut res = 0usize;
    let ok = SendMessageTimeoutW(target, WM_TAB_DRAG, sp.x as isize as usize, sp.y as isize, SMTO_ABORTIFHUNG, 500, &mut res) != 0 && res > 0;
    ok.then(|| res - 1)
}

pub(crate) unsafe fn send_tab_leave(target: HWND) {
    if target.is_null() { return; }
    let mut res = 0usize;
    let _ = SendMessageTimeoutW(target, WM_TAB_DRAG_LEAVE, 0, 0, SMTO_ABORTIFHUNG, 300, &mut res);
}

/// Hands `dir` to the other window `target`, to become its tab at `slot`; true when it took it.
pub(crate) unsafe fn send_tab_move(target: HWND, slot: usize, dir: &Path) -> bool {
    use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
    let text = format!("{slot}\0{}", dir.to_string_lossy());
    let wide: Vec<u16> = text.encode_utf16().collect();
    let c = COPYDATASTRUCT { dwData: TAB_MOVE_MAGIC, cbData: (wide.len() * 2) as u32, lpData: wide.as_ptr() as *mut _ };
    let mut res = 0usize;
    SendMessageTimeoutW(target, WM_COPYDATA, 0, &c as *const _ as isize, SMTO_ABORTIFHUNG, 3000, &mut res) != 0 && res == 1
}

/// Hover of a dragged tab from another explorer window: marks the gap in this window's tab bar (or the end when over the
/// list). Returns the insert slot, or None when the point is outside this window.
pub unsafe fn remote_tab_drag(h: HWND, sx: i32, sy: i32) -> Option<usize> {
    let (chrome, n) = ST.with_borrow(|st| (st.tab, st.tabs.len()));
    if chrome.is_null() { return None; }
    let mut wr: RECT = std::mem::zeroed();
    GetWindowRect(h, &mut wr);
    if sx < wr.left || sx >= wr.right || sy < wr.top || sy >= wr.bottom {
        clear_remote_tab_drag(h);
        return None;
    }
    let mut p = POINT { x: sx, y: sy };
    ScreenToClient(chrome, &mut p);
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(chrome, &mut cr);
    let pc = crate::navigate::pinned_tabs::count();
    let slot = if p.y >= 0 && p.y < sc(40) { tab_gap(&layout(cr.right, n).tabs, p.x).max(pc) } else { n };
    if REMOTE_HOVER.replace(Some(slot)) != Some(slot) { InvalidateRect(chrome, ptr::null(), 0); }
    Some(slot)
}

pub unsafe fn clear_remote_tab_drag(_h: HWND) {
    if REMOTE_HOVER.replace(None).is_some() {
        let chrome = ST.with_borrow(|st| st.tab);
        if !chrome.is_null() { InvalidateRect(chrome, ptr::null(), 0); }
    }
}

pub(crate) fn hit(l: &Layout, x: i32, y: i32) -> i32 {
    for (i, c) in l.close.iter().enumerate() { if inside(c, x, y) { return CLOSE + i as i32; } }
    for (i, t) in l.tabs.iter().enumerate() { if inside(t, x, y) { return TAB + i as i32; } }
    for (k, r) in [(CAP_MIN, &l.cap_min), (CAP_MAX, &l.cap_max), (CAP_CLOSE, &l.cap_close), (BACK, &l.back), (FWD, &l.fwd), (UP, &l.up), (RELOAD, &l.reload), (NEW, &l.new), (SORT, &l.sort), (SEARCH, &l.search), (HISTORY, &l.history), (VIEW, &l.view), (SIDE, &l.side), (MORE, &l.more), (TABS_PREV, &l.tabs_prev), (TABS_NEXT, &l.tabs_next), (PLUS, &l.plus)] {
        if inside(r, x, y) { return k; }
    }
    for (i, r) in l.cmds.iter().enumerate() { if inside(r, x, y) { return CMD + i as i32; } }
    let sr = SCOPE_RECT.get();
    if (asking() || searching()) && sr.right > sr.left && inside(&sr, x, y) { return SCOPE; }
    NONE
}

/// Screen point under the New button: where its drop-down opens.
pub fn new_menu_anchor() -> Option<POINT> {
    let (chrome, n) = ST.with_borrow(|st| (st.tab, st.tabs.len()));
    if chrome.is_null() { return None; }
    unsafe {
        let mut wr: RECT = std::mem::zeroed();
        let mut cr: RECT = std::mem::zeroed();
        GetWindowRect(chrome, &mut wr);
        GetClientRect(chrome, &mut cr);
        let l = layout(cr.right, n);
        (l.new.right > l.new.left).then(|| POINT { x: wr.left + l.new.left, y: wr.bottom + sc(2) })
    }
}

/// Screen point under the Sort button: where its drop-down opens.
pub fn sort_menu_anchor() -> Option<POINT> {
    let (chrome, n) = ST.with_borrow(|st| (st.tab, st.tabs.len()));
    if chrome.is_null() { return None; }
    unsafe {
        let (mut wr, mut cr): (RECT, RECT) = (std::mem::zeroed(), std::mem::zeroed());
        GetWindowRect(chrome, &mut wr);
        GetClientRect(chrome, &mut cr);
        let s = layout(cr.right, n).sort;
        (s.right > s.left).then(|| POINT { x: wr.left + s.left, y: wr.top + s.bottom + sc(2) })
    }
}

/// Where the View button's menu opens.
pub fn view_menu_anchor() -> Option<POINT> {
    let (chrome, n) = ST.with_borrow(|st| (st.tab, st.tabs.len()));
    if chrome.is_null() { return None; }
    unsafe {
        let (mut wr, mut cr): (RECT, RECT) = (std::mem::zeroed(), std::mem::zeroed());
        GetWindowRect(chrome, &mut wr);
        GetClientRect(chrome, &mut cr);
        let v = layout(cr.right, n).view;
        (v.right > v.left).then(|| POINT { x: wr.left + v.left, y: wr.bottom + sc(2) })
    }
}

/// Screen rectangle of the History toolbar button (falls back to the More overflow button when narrow).
pub(crate) fn history_button_rect() -> Option<RECT> {
    let (chrome, n) = ST.with(|c| c.try_borrow().ok().map(|st| (st.tab, st.tabs.len())))?;
    if chrome.is_null() { return None; }
    unsafe {
        let (mut wr, mut cr): (RECT, RECT) = (std::mem::zeroed(), std::mem::zeroed());
        GetWindowRect(chrome, &mut wr);
        GetClientRect(chrome, &mut cr);
        let l = layout(cr.right, n.max(1));
        let btn = if l.history.right > l.history.left { l.history } else { l.more };
        (btn.right > btn.left).then(|| RECT {
            left: wr.left + btn.left,
            top: wr.top + btn.top,
            right: wr.left + btn.right,
            bottom: wr.top + btn.bottom,
        })
    }
}

/// Puts the address box inside the pill.
pub fn place_edit(chrome: HWND) {
    unsafe {
        let Some((edit, dir, n)) = ST.with(|c| c.try_borrow().ok().map(|s| (s.edit, s.dir.clone(), s.tabs.len()))) else { return };
        if edit.is_null() { return; }
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(chrome, &mut r);
        let p = layout(r.right, n.max(1)).pill;
        let eh = sc(20);
        let right_pad = if asking() || searching() {
            scope_chip_metrics(chrome, &dir).map_or(sc(16), |(_, w)| w + sc(16))
        } else {
            sc(16)
        };
        MoveWindow(edit, p.left + sc(40), (p.top + p.bottom - eh) / 2, (p.right - p.left - sc(40) - right_pad).max(0), eh, 1);
        if GetFocus() != edit { ShowWindow(edit, SW_HIDE); } // the path parts are painted instead until the pill is clicked
    }
}

#[cfg(test)]
mod drop_zone_tests {
    use super::*;

    #[test]
    fn tab_strip_drop_zone_distinguishes_tabs_gaps_plus_empty_and_caption() {
        set_dpi(96);
        reset_tab_scroll();
        let cw = 1000;
        let l = layout(cw, 3);
        let mid_y = (l.tabs[0].top + l.tabs[0].bottom) / 2;

        // Center of each existing tab -> Replace that tab
        for i in 0..3 {
            let cx = (l.tabs[i].left + l.tabs[i].right) / 2;
            assert_eq!(tab_strip_drop_zone(&l, cw, cx, mid_y, 0), Some(TabDropZone::Tab(i)), "tab {i}");
        }
        // Gap between tab 0 and tab 1 -> Insert at slot 1
        let seam01 = (l.tabs[0].right + l.tabs[1].left) / 2;
        assert_eq!(tab_strip_drop_zone(&l, cw, seam01, mid_y, 0), Some(TabDropZone::Gap(1)));
        // Near left edge of tab 1 -> Insert at slot 1; near right edge of tab 0 -> Insert at slot 1
        assert_eq!(tab_strip_drop_zone(&l, cw, l.tabs[1].left + 2, mid_y, 0), Some(TabDropZone::Gap(1)));
        assert_eq!(tab_strip_drop_zone(&l, cw, l.tabs[0].right - 2, mid_y, 0), Some(TabDropZone::Gap(1)));
        // Left of tab 0 -> Insert at slot 0 when no pinned tabs; blocked when tab 0 is pinned
        assert_eq!(tab_strip_drop_zone(&l, cw, l.tabs[0].left - 2, mid_y, 0), Some(TabDropZone::Gap(0)));
        assert_eq!(tab_strip_drop_zone(&l, cw, l.tabs[0].left - 2, mid_y, 1), None);
        // Seam between pinned tab 0 and unpinned tab 1 -> Gap(1)
        assert_eq!(tab_strip_drop_zone(&l, cw, seam01, mid_y, 1), Some(TabDropZone::Gap(1)));
        // Near right edge of last tab, on '+', and empty space to the right -> NewTab
        assert_eq!(tab_strip_drop_zone(&l, cw, l.tabs[2].right - 2, mid_y, 0), Some(TabDropZone::NewTab));
        let plus_cx = (l.plus.left + l.plus.right) / 2;
        assert_eq!(tab_strip_drop_zone(&l, cw, plus_cx, mid_y, 0), Some(TabDropZone::NewTab));
        assert_eq!(tab_strip_drop_zone(&l, cw, l.plus.right + 40, mid_y, 0), Some(TabDropZone::NewTab));
        // Below tab strip or over caption buttons -> None
        assert_eq!(tab_strip_drop_zone(&l, cw, plus_cx, sc(40), 0), None);
        if l.cap_min.right > l.cap_min.left {
            assert_eq!(tab_strip_drop_zone(&l, cw, l.cap_min.left + 4, mid_y, 0), None);
        }
    }
}
