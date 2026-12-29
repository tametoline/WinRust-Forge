#![allow(unsafe_op_in_unsafe_fn)]
use super::*;
use super::WM_MOUSELEAVE;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetCapture, GetKeyState, ReleaseCapture, SetCapture, SetFocus, TRACKMOUSEEVENT, TME_LEAVE, TrackMouseEvent, VK_CONTROL, VK_ESCAPE, VK_SHIFT};

#[derive(Clone, Copy)]
struct PendingRightDrag {
    list: HWND,
    item: isize,
    start: POINT,
    activate_on_up: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LeftUpAction {
    None,
    CollapseToItem,
    DeselectItem,
    ApplyShiftRange { additive: bool },
}

#[derive(Clone, Copy)]
struct PendingLeftDrag {
    list: HWND,
    item: isize,
    start: POINT,
    up_action: LeftUpAction,
    open_on_up: bool,
}

thread_local! {
    static RDRAG: Cell<Option<PendingRightDrag>> = const { Cell::new(None) };
    static LDRAG: Cell<Option<PendingLeftDrag>> = const { Cell::new(None) };
    /// Active synthetic drag origin `(list_hwnd, item_index, client_start_pt)` so `DI_GETDRAGIMAGE` fixes
    /// `SysListView32`'s stale internal `ptDrag` offset (which only updates on native `WM_LBUTTONDOWN`).
    static CUSTOM_DRAG_ORIGIN: Cell<Option<(HWND, isize, POINT)>> = const { Cell::new(None) };
    #[cfg(test)]
    static TEST_FORCE_INACTIVE: Cell<Option<bool>> = const { Cell::new(None) };
    #[cfg(test)]
    static TEST_ACTIVATE_CALLS: Cell<usize> = const { Cell::new(0) };
}

struct DragOriginGuard(Option<(HWND, isize, POINT)>);

impl DragOriginGuard {
    fn set(list: HWND, item: isize, start: POINT) -> Self {
        Self(CUSTOM_DRAG_ORIGIN.replace(Some((list, item, start))))
    }
}

impl Drop for DragOriginGuard {
    fn drop(&mut self) {
        CUSTOM_DRAG_ORIGIN.set(self.0);
    }
}

/// Registered Shell `DI_GETDRAGIMAGE` (`"ShellGetDragImage"`) message sent by `IDragSourceHelper::InitializeFromWindow`.
fn drag_image_msg() -> u32 {
    static MSG: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(w("ShellGetDragImage").as_ptr()) })
}

/// Computes the cursor offset inside a `SHDRAGIMAGE` bitmap of `img_size` whose top-left lies at `origin`
/// in client coordinates, clamped into `[0, size - 1]` so the translucent preview always stays under the cursor.
pub(crate) fn compute_drag_image_offset(drag_pt: POINT, origin: POINT, img_size: SIZE) -> POINT {
    let x = if img_size.cx > 0 {
        (drag_pt.x - origin.x).clamp(0, img_size.cx - 1)
    } else {
        0
    };
    let y = if img_size.cy > 0 {
        (drag_pt.y - origin.y).clamp(0, img_size.cy - 1)
    } else {
        0
    };
    POINT { x, y }
}

/// Top-left client coordinate of the visible selected item(s) rendered by `SysListView32`'s `DI_GETDRAGIMAGE`.
unsafe fn visible_selection_origin(h: HWND, drag_item: isize) -> Option<POINT> {
    if SendMessageW(h, LVM_GETSELECTEDCOUNT, 0, 0) <= 1 && drag_item >= 0 {
        let mut r = RECT { left: LVIR_BOUNDS as i32, ..std::mem::zeroed() };
        if SendMessageW(h, LVM_GETITEMRECT, drag_item as usize, &mut r as *mut _ as isize) != 0 {
            return Some(POINT { x: r.left, y: r.top });
        }
    }
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(h, &mut cr);
    let view = SendMessageW(h, LVM_GETVIEW, 0, 0) as u32;
    let details = view == LV_VIEW_DETAILS;
    let mut idx = if details {
        (SendMessageW(h, LVM_GETTOPINDEX, 0, 0) - 1).max(-1)
    } else {
        -1
    };
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut found = false;
    for _ in 0..2048 {
        idx = SendMessageW(h, LVM_GETNEXTITEM, idx as usize, LVNI_SELECTED as isize);
        if idx < 0 { break; }
        let mut r = RECT { left: LVIR_BOUNDS as i32, ..std::mem::zeroed() };
        if SendMessageW(h, LVM_GETITEMRECT, idx as usize, &mut r as *mut _ as isize) != 0 {
            if details && r.top >= cr.bottom { break; }
            if r.right > cr.left && r.left < cr.right && r.bottom > cr.top && r.top < cr.bottom {
                min_x = min_x.min(r.left);
                min_y = min_y.min(r.top);
                found = true;
            }
        }
    }
    if found {
        return Some(POINT { x: min_x, y: min_y });
    }
    if drag_item >= 0 {
        let mut r = RECT { left: LVIR_BOUNDS as i32, ..std::mem::zeroed() };
        if SendMessageW(h, LVM_GETITEMRECT, drag_item as usize, &mut r as *mut _ as isize) != 0 {
            return Some(POINT { x: r.left, y: r.top });
        }
    }
    None
}

/// True when the top-level window owning `child` is not currently the foreground window.
pub(crate) unsafe fn is_inactive_window(child: HWND) -> bool {
    #[cfg(test)]
    if let Some(forced) = TEST_FORCE_INACTIVE.get() {
        return forced;
    }
    let root = GetAncestor(child, GA_ROOT);
    !root.is_null() && GetForegroundWindow() != root
}

/// Brings `child`'s top-level window to the foreground (when visible) and moves keyboard focus to `child`.
pub(crate) unsafe fn activate_and_focus(child: HWND) {
    #[cfg(test)]
    TEST_ACTIVATE_CALLS.set(TEST_ACTIVATE_CALLS.get() + 1);
    let root = GetAncestor(child, GA_ROOT);
    if !root.is_null() && IsWindowVisible(root) != 0 {
        SetForegroundWindow(root);
    }
    SetFocus(child);
}

/// Standard Windows left-drag threshold `(SM_CXDRAG, SM_CYDRAG)` in physical pixels.
pub(crate) fn left_drag_threshold() -> (i32, i32) {
    unsafe { (GetSystemMetrics(SM_CXDRAG).max(4), GetSystemMetrics(SM_CYDRAG).max(4)) }
}

pub(crate) fn left_drag_exceeded(start: POINT, cur: POINT, cx: i32, cy: i32) -> bool {
    (cur.x - start.x).abs() >= cx.max(1) || (cur.y - start.y).abs() >= cy.max(1)
}

/// Pure predicate deciding whether `WM_MOUSEACTIVATE` should return `MA_NOACTIVATE` so dragging from an inactive
/// Explorer window keeps the foreground application on top (matching stock Windows Explorer).
pub(crate) fn should_defer_mouse_activate(
    desktop: bool,
    inactive: bool,
    hit_test: u16,
    mouse_msg: u32,
    on_draggable_item: bool,
    allow_right_drag: bool,
) -> bool {
    if desktop || !inactive || !on_draggable_item || hit_test as u32 != HTCLIENT {
        return false;
    }
    mouse_msg == WM_LBUTTONDOWN || (allow_right_drag && mouse_msg == WM_RBUTTONDOWN)
}

/// Minimum pointer travel (physical pixels) before a right-button press on a list item starts a right-drag.
/// Stock Windows Explorer requires noticeably more deliberate movement than `SysListView32`'s tiny 2 px half-`SM_CXDRAG`
/// box, preventing accidental "Copy here / Move here" popups during quick right-clicks.
pub(crate) fn right_drag_threshold() -> i32 {
    let sys = unsafe { GetSystemMetrics(SM_CXDRAG).max(GetSystemMetrics(SM_CYDRAG)) };
    sc(20).max(sys.saturating_mul(3))
}

pub(crate) fn right_drag_exceeded(start: POINT, cur: POINT, threshold: i32) -> bool {
    let dx = (cur.x - start.x) as i64;
    let dy = (cur.y - start.y) as i64;
    let t = threshold.max(1) as i64;
    dx * dx + dy * dy >= t * t
}

/// Hit-tests a draggable file/folder row at client point `pt` (excluding headers, margins, empty space,
/// inline rename boxes, date headings, This PC drives, and special namespace rows).
unsafe fn draggable_item_at(h: HWND, pt: POINT) -> isize {
    if desk() || showing_drives() { return -1; }
    if SendMessageW(h, LVM_GETEDITCONTROL, 0, 0) != 0 { return -1; }
    let hdr = SendMessageW(h, LVM_GETHEADER, 0, 0) as HWND;
    if !hdr.is_null() && IsWindowVisible(hdr) != 0 {
        let mut hr: RECT = std::mem::zeroed();
        if GetWindowRect(hdr, &mut hr) != 0 && pt.y < hr.bottom - hr.top { return -1; }
    }
    let grouped = ST.with(|c| c.try_borrow().is_ok_and(|st| st.grouped_icons && st.glist == h));
    if grouped && heading_at(h, pt.x, pt.y).is_some() { return -1; }
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(h, &mut cr);
    if custom_rows(h) && !point_on_row(h, cr, pt) { return -1; }
    if grid_view(h) && !point_on_grid(h, cr, pt) { return -1; }
    let mut ht: LVHITTESTINFO = std::mem::zeroed();
    ht.pt = pt;
    let i = SendMessageW(h, LVM_HITTEST, 0, &mut ht as *mut _ as isize);
    if i < 0 { return -1; }
    let ok = ST.with(|c| {
        c.try_borrow()
            .ok()
            .and_then(|s| s.rows.get(i as usize).map(|r| !r.hdr && !is_special_row(&r.name)))
            .unwrap_or(false)
    });
    if ok { i } else { -1 }
}

unsafe fn should_defer_list_mouse_activate(h: HWND, lp: LPARAM, pt: POINT) -> bool {
    let hit_test = (lp & 0xFFFF) as u16;
    let mouse_msg = ((lp >> 16) & 0xFFFF) as u32;
    let inactive = is_inactive_window(h);
    if !should_defer_mouse_activate(desk(), inactive, hit_test, mouse_msg, true, true) {
        return false;
    }
    if mouse_msg == WM_LBUTTONDOWN && (checks::hits(h, pt) || crate::marks::hits(h, pt)) {
        return false;
    }
    draggable_item_at(h, pt) >= 0
}

unsafe fn select_only_item(h: HWND, i: isize) {
    let mut clear: LVITEMW = std::mem::zeroed();
    clear.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
    SendMessageW(h, LVM_SETITEMSTATE, usize::MAX, &clear as *const _ as isize);
    let mut sel: LVITEMW = std::mem::zeroed();
    sel.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
    sel.state = LVIS_SELECTED | LVIS_FOCUSED;
    SendMessageW(h, LVM_SETITEMSTATE, i as usize, &sel as *const _ as isize);
    SendMessageW(h, LVM_SETSELECTIONMARK, 0, i);
    if custom_rows(h) { InvalidateRect(h, ptr::null(), 0); }
}

unsafe fn select_shift_range(h: HWND, target: usize, additive: bool) {
    let Ok(count) = usize::try_from(SendMessageW(h, LVM_GETITEMCOUNT, 0, 0)) else { return };
    let mark = SendMessageW(h, LVM_GETSELECTIONMARK, 0, 0);
    let focus = SendMessageW(h, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize);
    let Some((lo, hi)) = range_sel::shift_range(mark, focus, target, count) else { return };
    if !additive {
        let mut clear: LVITEMW = std::mem::zeroed();
        clear.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
        SendMessageW(h, LVM_SETITEMSTATE, usize::MAX, &clear as *const _ as isize);
    }
    let mut sel: LVITEMW = std::mem::zeroed();
    sel.stateMask = LVIS_SELECTED;
    sel.state = LVIS_SELECTED;
    for idx in lo..=hi {
        let is_hdr = ST.with(|c| c.try_borrow().ok().and_then(|s| s.rows.get(idx).map(|r| r.hdr)).unwrap_or(false));
        if !is_hdr {
            SendMessageW(h, LVM_SETITEMSTATE, idx, &sel as *const _ as isize);
        }
    }
    let mut foc: LVITEMW = std::mem::zeroed();
    foc.stateMask = LVIS_FOCUSED;
    foc.state = LVIS_FOCUSED;
    SendMessageW(h, LVM_SETITEMSTATE, target, &foc as *const _ as isize);
    if mark < 0 {
        SendMessageW(h, LVM_SETSELECTIONMARK, 0, target as isize);
    }
    if custom_rows(h) { InvalidateRect(h, ptr::null(), 0); }
}

/// Handles `WM_LBUTTONDOWN` on an item while the Explorer window is inactive without calling `SetFocus`
/// (which would raise the window above the foreground app). If the pointer moves past the drag threshold,
/// `LVN_BEGINDRAG` starts OLE drag while Explorer stays behind; if released without dragging, Explorer activates.
unsafe fn begin_inactive_left_drag(h: HWND, i: isize, pt: POINT) {
    smooth_scroll::cancel(h);
    cancel_right_drag(h, false);
    let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
    let shift = GetKeyState(VK_SHIFT as i32) < 0;
    let already = (SendMessageW(h, LVM_GETITEMSTATE, i as usize, LVIS_SELECTED as isize) as u32 & LVIS_SELECTED) != 0;
    let sel_count = SendMessageW(h, LVM_GETSELECTEDCOUNT, 0, 0);
    let up_action = if shift {
        if already {
            LeftUpAction::ApplyShiftRange { additive: ctrl }
        } else {
            select_shift_range(h, i as usize, ctrl);
            LeftUpAction::None
        }
    } else if ctrl {
        if already {
            let mut foc: LVITEMW = std::mem::zeroed();
            foc.stateMask = LVIS_FOCUSED;
            foc.state = LVIS_FOCUSED;
            SendMessageW(h, LVM_SETITEMSTATE, i as usize, &foc as *const _ as isize);
            LeftUpAction::DeselectItem
        } else {
            let mut sel: LVITEMW = std::mem::zeroed();
            sel.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
            sel.state = LVIS_SELECTED | LVIS_FOCUSED;
            SendMessageW(h, LVM_SETITEMSTATE, i as usize, &sel as *const _ as isize);
            SendMessageW(h, LVM_SETSELECTIONMARK, 0, i);
            if custom_rows(h) { InvalidateRect(h, ptr::null(), 0); }
            LeftUpAction::None
        }
    } else if already {
        let mut foc: LVITEMW = std::mem::zeroed();
        foc.stateMask = LVIS_FOCUSED;
        foc.state = LVIS_FOCUSED;
        SendMessageW(h, LVM_SETITEMSTATE, i as usize, &foc as *const _ as isize);
        if sel_count > 1 { LeftUpAction::CollapseToItem } else { LeftUpAction::None }
    } else {
        select_only_item(h, i);
        LeftUpAction::None
    };
    LDRAG.set(Some(PendingLeftDrag {
        list: h,
        item: i,
        start: pt,
        up_action,
        open_on_up: !ctrl && !shift && crate::actions::single_click(),
    }));
    SetCapture(h);
}

unsafe fn cancel_right_drag(h: HWND, release: bool) {
    if RDRAG.get().is_some_and(|rd| rd.list == h) {
        RDRAG.set(None);
        if release && GetCapture() == h {
            ReleaseCapture();
        }
    }
}

unsafe fn cancel_left_drag(h: HWND, release: bool) {
    if LDRAG.get().is_some_and(|ld| ld.list == h) {
        LDRAG.set(None);
        if release && GetCapture() == h {
            ReleaseCapture();
        }
    }
}

/// The list row under the pointer (-1: none), kept by the list's subclass.
pub fn row_hot() -> isize { ROWHOT.get() }

/// Repaints one row (hover moved on or off it). Details rows span the full width; icon views invalidate only the item.
pub(crate) unsafe fn redraw_row(list: HWND, i: isize) {
    if i < 0 { return; }
    let mut r = RECT { left: LVIR_BOUNDS as i32, ..std::mem::zeroed() };
    if SendMessageW(list, LVM_GETITEMRECT, i as usize, &mut r as *mut _ as isize) != 0 {
        let mut cr: RECT = std::mem::zeroed();
        GetClientRect(list, &mut cr);
        if custom_rows(list) {
            InvalidateRect(list, &rc(0, r.top, cr.right, r.bottom), 0);
        } else {
            let pad = sc(4);
            let d = rc((r.left - pad).max(0), (r.top - pad).max(0), (r.right + pad).min(cr.right), (r.bottom + pad).min(cr.bottom));
            if d.right > d.left && d.bottom > d.top { InvalidateRect(list, &d, 0); }
        }
    }
}

/// The wheel during a margin drag: the box stays anchored to the row it started at and takes the rows scrolled past.
unsafe fn wheel_in_drag(h: HWND, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let first = || {
        let mut r = RECT { left: LVIR_BOUNDS as i32, ..std::mem::zeroed() };
        (SendMessageW(h, LVM_GETITEMRECT, 0, &mut r as *mut _ as isize) != 0).then_some(r.top)
    };
    let before = first();
    let result = DefSubclassProc(h, WM_MOUSEWHEEL, wp, lp);
    if let (Some(from), Some(to)) = (before, first()) {
        let cur = MARQUEE.with_borrow_mut(|m| m.as_mut().map(|m| { m.start.y += to - from; m.cur }));
        if let Some(pt) = cur { move_margin_drag(h, pt); }
        InvalidateRect(h, ptr::null(), 0); // the scroll moved the box's old picture along
    }
    result
}

/// Column header, drawn by hand: bar colour, white / dim title, a sort arrow on the sorted column. The header reports its
/// custom draw to its parent, the list, so the hook sits on the list.
pub(crate) unsafe extern "system" fn list_sub(h: HWND, m: u32, wp: WPARAM, lp: LPARAM, id: usize, data: usize) -> LRESULT {
    const WM_XBUTTONDOWN: u32 = 0x020B;
    const WM_XBUTTONUP: u32 = 0x020C;
    const WM_XBUTTONDBLCLK: u32 = 0x020D;
    const WM_APPCOMMAND: u32 = 0x0319;
    if crate::dual::is_partner_list(h) {
        if !crate::dual::is_temp_swapped()
            && matches!(
                m,
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_LBUTTONDBLCLK
                    | WM_XBUTTONDOWN | WM_XBUTTONUP | WM_XBUTTONDBLCLK | WM_APPCOMMAND | WM_SETFOCUS
            )
        {
            crate::dual::activate_partner(GetParent(h));
            if m == WM_XBUTTONDOWN {
                SetFocus(h);
            }
            return list_sub_inner(h, m, wp, lp, id, data);
        }
        return crate::dual::with_pane_in_st(h, || list_sub_inner(h, m, wp, lp, id, data));
    }
    list_sub_inner(h, m, wp, lp, id, data)
}

unsafe fn list_sub_inner(h: HWND, m: u32, wp: WPARAM, lp: LPARAM, _id: usize, _data: usize) -> LRESULT {
    if m != 0 && m == drag_image_msg() {
        let res = DefSubclassProc(h, m, wp, lp);
        if res != 0 && lp != 0 {
            if let Some((target_h, drag_item, drag_pt)) = CUSTOM_DRAG_ORIGIN.get() {
                if target_h == h {
                    let shdi = &mut *(lp as *mut SHDRAGIMAGE);
                    if let Some(origin) = visible_selection_origin(h, drag_item) {
                        shdi.ptOffset = compute_drag_image_offset(drag_pt, origin, shdi.sizeDragImage);
                    }
                }
            }
        }
        return res;
    }
    if matches!(m, WM_SIZE | WM_VSCROLL | LVM_SCROLL | LVM_SETGROUPINFO | LVM_SETGROUPMETRICS | LVM_INSERTGROUP | LVM_REMOVEGROUP | LVM_REMOVEALLGROUPS | LVM_DELETEALLITEMS | LVM_SETVIEW) {
        invalidate_heading_cache();
    }
    if m == WM_SIZE && viewmode::compact_icon() {
        let result = DefSubclassProc(h, m, wp, lp);
        crate::listing::small_columns(h);
        return result;
    }
    if m == WM_MOUSEACTIVATE {
        let mut pt: POINT = std::mem::zeroed();
        if GetCursorPos(&mut pt) != 0 {
            ScreenToClient(h, &mut pt);
            if should_defer_list_mouse_activate(h, lp, pt) {
                return MA_NOACTIVATE as isize;
            }
        }
        return DefSubclassProc(h, m, wp, lp);
    }
    if matches!(m, LVM_SETITEMCOUNT | WM_NCHITTEST) && ST.with(|c| c.try_borrow().is_ok_and(|s| s.main_list == h || s.glist == h)) {
        if m == LVM_SETITEMCOUNT {
            smooth_scroll::cancel(h);
            reset_hover();
            crate::marks::clear_hover();
            reset_empty_click();
            invalidate_heading_cache();
            cancel_right_drag(h, true);
            cancel_left_drag(h, true);
            if marquee_active(h) { finish_margin_drag(h, true, None); }
        }
        let result = DefSubclassProc(h, m, wp, lp);
        if m == LVM_SETITEMCOUNT {
            crate::listing::small_columns(h); // a new row count resets them
            if SendMessageW(h, LVM_GETVIEW, 0, 0) == LV_VIEW_DETAILS as isize { fit_browser_columns(h); } // the new row count may have added or removed the scrollbar
        } else if result == HTCLIENT as isize {
            // Margins do not belong to a row: they pass through to the window, which starts the margin drag or opens
            // the folder menu. Grouped headings span the full width (covering the native chevron); item rows keep the right margin.
            let mut pt = POINT { x: lp as i16 as i32, y: ((lp >> 16) & 0xFFFF) as i16 as i32 };
            ScreenToClient(h, &mut pt);
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(h, &mut cr);
            if custom_rows(h) {
                if !point_on_row(h, cr, pt) { return HTTRANSPARENT as isize; }
            } else if grid_view(h) {
                if !point_on_grid(h, cr, pt) { return HTTRANSPARENT as isize; }
            } else if heading_at(h, pt.x, pt.y).is_none() && pt.x >= grid_right(cr.right) {
                return HTTRANSPARENT as isize;
            }
        }
        return result;
    }
    if m == WM_TIMER && wp == smooth_scroll::SMOOTH_TIMER { smooth_scroll::on_timer(h); return 0; }
    if matches!(m, WM_DESTROY | WM_VSCROLL | WM_KEYDOWN | WM_LBUTTONDOWN) { smooth_scroll::cancel(h); }
    if m == WM_MOUSEWHEEL && marquee_active(h) { smooth_scroll::cancel(h); return wheel_in_drag(h, wp, lp); }
    if m == WM_MOUSEWHEEL && smooth_scroll::on_wheel(h, wp) { return 0; }
    if m == WM_DESTROY || m == WM_CAPTURECHANGED || m == WM_CANCELMODE {
        cancel_right_drag(h, m == WM_CANCELMODE);
        cancel_left_drag(h, m == WM_CANCELMODE);
    }
    if m == WM_KEYDOWN && wp == VK_ESCAPE as usize {
        if RDRAG.get().is_some_and(|rd| rd.list == h) {
            cancel_right_drag(h, true);
            return 0;
        }
        if LDRAG.get().is_some_and(|ld| ld.list == h) {
            cancel_left_drag(h, true);
            return 0;
        }
    }
    if !desk() && m == WM_RBUTTONDOWN && !showing_drives() {
        let pt = POINT { x: lp as i16 as i32, y: ((lp >> 16) & 0xFFFF) as i16 as i32 };
        let i = draggable_item_at(h, pt);
        if i >= 0 {
            smooth_scroll::cancel(h);
            cancel_left_drag(h, false);
            let inactive = is_inactive_window(h);
            if !inactive {
                SetFocus(h);
            }
            let already = (SendMessageW(h, LVM_GETITEMSTATE, i as usize, LVIS_SELECTED as isize) as u32 & LVIS_SELECTED) != 0;
            if !already {
                if GetKeyState(VK_CONTROL as i32) >= 0 {
                    let mut clear: LVITEMW = std::mem::zeroed();
                    clear.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
                    SendMessageW(h, LVM_SETITEMSTATE, usize::MAX, &clear as *const _ as isize);
                }
                let mut sel: LVITEMW = std::mem::zeroed();
                sel.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
                sel.state = LVIS_SELECTED | LVIS_FOCUSED;
                SendMessageW(h, LVM_SETITEMSTATE, i as usize, &sel as *const _ as isize);
                SendMessageW(h, LVM_SETSELECTIONMARK, 0, i);
                if custom_rows(h) { InvalidateRect(h, ptr::null(), 0); }
            } else {
                // Keep the entire existing selection (including multi-select) intact; only move focus cue to `i`.
                let mut foc: LVITEMW = std::mem::zeroed();
                foc.stateMask = LVIS_FOCUSED;
                foc.state = LVIS_FOCUSED;
                SendMessageW(h, LVM_SETITEMSTATE, i as usize, &foc as *const _ as isize);
            }
            RDRAG.set(Some(PendingRightDrag { list: h, item: i, start: pt, activate_on_up: inactive }));
            SetCapture(h);
            return 0;
        }
    }
    if let Some(rd) = RDRAG.get().filter(|rd| rd.list == h) {
        let pt = POINT { x: lp as i16 as i32, y: ((lp >> 16) & 0xFFFF) as i16 as i32 };
        match m {
            WM_MOUSEMOVE => {
                if wp & 0x0002 /* MK_RBUTTON */ == 0 {
                    cancel_right_drag(h, true);
                } else if right_drag_exceeded(rd.start, pt, right_drag_threshold()) {
                    cancel_right_drag(h, true);
                    let _origin = DragOriginGuard::set(h, rd.item, rd.start);
                    let mut nm: NMLISTVIEW = std::mem::zeroed();
                    nm.hdr.hwndFrom = h;
                    nm.hdr.idFrom = GetDlgCtrlID(h) as usize;
                    nm.hdr.code = LVN_BEGINRDRAG;
                    nm.iItem = rd.item as i32;
                    nm.ptAction = rd.start;
                    SendMessageW(GetParent(h), WM_NOTIFY, nm.hdr.idFrom, &nm as *const _ as isize);
                    return 0;
                } else {
                    return 0;
                }
            }
            WM_RBUTTONUP => {
                cancel_right_drag(h, true);
                if rd.activate_on_up {
                    activate_and_focus(h);
                }
                let mut nm: NMITEMACTIVATE = std::mem::zeroed();
                nm.hdr.hwndFrom = h;
                nm.hdr.idFrom = GetDlgCtrlID(h) as usize;
                nm.hdr.code = NM_RCLICK;
                nm.iItem = rd.item as i32;
                nm.ptAction = pt;
                SendMessageW(GetParent(h), WM_NOTIFY, nm.hdr.idFrom, &nm as *const _ as isize);
                return 0;
            }
            _ => {}
        }
    }
    if let Some(ld) = LDRAG.get().filter(|ld| ld.list == h) {
        let pt = POINT { x: lp as i16 as i32, y: ((lp >> 16) & 0xFFFF) as i16 as i32 };
        match m {
            WM_MOUSEMOVE => {
                let (cx, cy) = left_drag_threshold();
                if wp & 0x0001 /* MK_LBUTTON */ == 0 {
                    cancel_left_drag(h, true);
                } else if left_drag_exceeded(ld.start, pt, cx, cy) {
                    cancel_left_drag(h, true);
                    let _origin = DragOriginGuard::set(h, ld.item, ld.start);
                    let mut nm: NMLISTVIEW = std::mem::zeroed();
                    nm.hdr.hwndFrom = h;
                    nm.hdr.idFrom = GetDlgCtrlID(h) as usize;
                    nm.hdr.code = LVN_BEGINDRAG;
                    nm.iItem = ld.item as i32;
                    nm.ptAction = ld.start;
                    SendMessageW(GetParent(h), WM_NOTIFY, nm.hdr.idFrom, &nm as *const _ as isize);
                    return 0;
                } else {
                    return 0;
                }
            }
            WM_LBUTTONUP => {
                cancel_left_drag(h, true);
                match ld.up_action {
                    LeftUpAction::None => {}
                    LeftUpAction::CollapseToItem => select_only_item(h, ld.item),
                    LeftUpAction::DeselectItem => {
                        let mut unsel: LVITEMW = std::mem::zeroed();
                        unsel.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
                        unsel.state = LVIS_FOCUSED;
                        SendMessageW(h, LVM_SETITEMSTATE, ld.item as usize, &unsel as *const _ as isize);
                        SendMessageW(h, LVM_SETSELECTIONMARK, 0, ld.item);
                        if custom_rows(h) { InvalidateRect(h, ptr::null(), 0); }
                    }
                    LeftUpAction::ApplyShiftRange { additive } => {
                        select_shift_range(h, ld.item as usize, additive);
                    }
                }
                activate_and_focus(h);
                if ld.open_on_up {
                    let mut nm: NMITEMACTIVATE = std::mem::zeroed();
                    nm.hdr.hwndFrom = h;
                    nm.hdr.idFrom = GetDlgCtrlID(h) as usize;
                    nm.hdr.code = LVN_ITEMACTIVATE;
                    nm.iItem = ld.item as i32;
                    nm.ptAction = pt;
                    SendMessageW(GetParent(h), WM_NOTIFY, nm.hdr.idFrom, &nm as *const _ as isize);
                }
                return 0;
            }
            _ => {}
        }
    }
    if (m == WM_MOUSEMOVE || m == WM_LBUTTONUP || m == WM_CAPTURECHANGED) && marquee_active(h) {
        let pt = POINT { x: lp as i16 as i32, y: ((lp >> 16) & 0xFFFF) as i16 as i32 };
        match m {
            WM_MOUSEMOVE => { move_margin_drag(h, pt); }
            WM_LBUTTONUP => { empty_click(h, pt); finish_margin_drag(h, true, Some(pt)); }
            _ => { finish_margin_drag(h, false, None); }
        }
        return 0;
    }
    if m == WM_ERASEBKGND && NAV_DRAG.get().is_some() {
        return 1; // LVS_EX_DOUBLEBUFFER paints the full background; skipping erase eliminates resize flicker
    }
    if m == WM_STYLECHANGING && wp == GWL_STYLE as usize && NAV_DRAG.get().is_some() {
        (*(lp as *mut STYLESTRUCT)).styleNew &= !WS_HSCROLL;
    }
    if m == WM_CTLCOLOREDIT {
        let dc = wp as HDC;
        SetTextColor(dc, pal().text);
        SetBkColor(dc, pill());
        if BRUSH.get() == 0 { BRUSH.set(CreateSolidBrush(pill()) as isize); }
        return BRUSH.get();
    }
    if matches!(m, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) && checks::press(h, POINT { x: lp as i16 as i32, y: ((lp >> 16) & 0xFFFF) as i16 as i32 }) { return 0; }
    if !desk() && matches!(m, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) && crate::marks::press(h, POINT { x: lp as i16 as i32, y: ((lp >> 16) & 0xFFFF) as i16 as i32 }) { return 0; }
    if m == WM_LBUTTONDOWN || m == WM_LBUTTONDBLCLK || m == WM_LBUTTONUP {
        // grouped icon view: a date heading (chevron, name or the rest of its band) folds its group on one click
        let (x, y) = ((lp & 0xFFFF) as i16 as i32, ((lp >> 16) & 0xFFFF) as i16 as i32);
        if ST.with(|c| c.try_borrow().is_ok_and(|st| st.grouped_icons && st.glist == h)) {
            if let Some(b) = heading_at(h, x, y) {
                if m == WM_LBUTTONDOWN { SetFocus(h); toggle_icon_group(h, b); }
                return 0; // the second press of a double click must not fold it back
            }
        }
        // touch double-taps in margins/gaps can still reach SysListView32; ignore if outside every card (#1292)
        if m == WM_LBUTTONDBLCLK {
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(h, &mut cr);
            let pt = POINT { x, y };
            let grouped = ST.with(|c| c.try_borrow().is_ok_and(|st| st.grouped_icons && st.glist == h));
            let miss = if custom_rows(h) {
                !point_on_row(h, cr, pt)
            } else if grid_view(h) {
                !point_on_grid(h, cr, pt)
            } else if grouped {
                let mut ht: LVHITTESTINFO = std::mem::zeroed();
                ht.pt = pt;
                SendMessageW(h, LVM_HITTEST, 0, &mut ht as *mut _ as isize) < 0
            } else {
                false
            };
            if miss {
                if grouped && should_empty_dblclick_go_up(desk(), is_touch(), crate::actions::single_click(), false, false) {
                    PostMessageW(GetParent(h), WM_NAV, 4, 0);
                }
                return 0;
            }
        }
    }
    if m == WM_MOUSEMOVE {
        // hover row for list_draw
        let mut ht: LVHITTESTINFO = std::mem::zeroed();
        let (mx, my) = ((lp & 0xFFFF) as i16 as i32, ((lp >> 16) & 0xFFFF) as i16 as i32);
        let pt = POINT { x: mx, y: my };
        ht.pt = pt;
        let mut i = SendMessageW(h, LVM_HITTEST, 0, &mut ht as *mut _ as isize);
        if custom_rows(h) {
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(h, &mut cr);
            if !point_on_row(h, cr, pt) { i = -1; } // the space around the cards is margin, not a row
        }
        let old = ROWHOT.replace(i);
        let mark_changed = crate::marks::update_hover(h, i, pt);
        let mut moved = old != i;
        if moved {
            redraw_row(h, old);
            redraw_row(h, i);
        } else if mark_changed {
            redraw_row(h, i);
        }
        // date heading under the pointer in the grouped icon view (same soft highlight as the details headings)
        let hb = if ST.with(|c| c.try_borrow().is_ok_and(|st| st.grouped_icons && st.glist == h)) { heading_at(h, mx, my).map_or(-1, |b| b as isize) } else { -1 };
        let old_hb = HDRHOT.replace(hb);
        if old_hb != hb {
            moved = true;
            invalidate_heading(h, old_hb);
            invalidate_heading(h, hb);
        }
        if moved {
            let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
            TrackMouseEvent(&mut tme);
        }
    } else if m == WM_MOUSELEAVE {
        crate::marks::clear_hover();
        redraw_row(h, ROWHOT.replace(-1));
        let old_hb = HDRHOT.replace(-1);
        if old_hb != -1 { invalidate_heading(h, old_hb); }
    } else if m == WM_SETCURSOR && !desk() && crate::marks::is_hovering_mark_on(h) {
        SetCursor(LoadCursorW(ptr::null_mut(), IDC_HAND));
        return 1;
    } else if m == WM_SETFOCUS || m == WM_KILLFOCUS {
        InvalidateRect(h, ptr::null(), 0); // the selection is accent-coloured only while the list has the focus
    }
    if m == WM_NOTIFY {
        let nm = &*(lp as *const NMCUSTOMDRAW);
        let hdr = SendMessageW(h, LVM_GETHEADER, 0, 0) as HWND;
        if nm.hdr.hwndFrom == hdr && nm.hdr.code == NM_CUSTOMDRAW {
            return match nm.dwDrawStage {
                CDDS_PREPAINT => {
                    fill_rect_solid(nm.hdc, &nm.rc, pal().bg); // the bar behind the columns too
                    (CDRF_NOTIFYITEMDRAW | CDRF_NOTIFYPOSTPAINT) as isize
                }
                CDDS_POSTPAINT => { // the theme has painted its own colour right of the last column
                    let mut r: RECT = std::mem::zeroed();
                    GetClientRect(hdr, &mut r);
                    r.left = widths_now(h).iter().sum();
                    fill_rect_solid(nm.hdc, &r, pal().bg);
                    CDRF_DODEFAULT as isize
                }
                CDDS_ITEMPREPAINT => {
                    let (dc, r, i) = (nm.hdc, nm.rc, nm.dwItemSpec);
                    fill_rect_solid(dc, &r, pal().bg);
                    let mut client = RECT::default();
                    GetClientRect(h, &mut client);
                    if r.right < client.right && r.right > r.left {
                        fill(dc, rc(r.right - 1, r.top + sc(8), r.right, r.bottom - sc(8)), pal().line, 0);
                    }
                    let mut buf = [0u16; 128];
                    let mut it: HDITEMW = std::mem::zeroed();
                    it.mask = HDI_TEXT;
                    it.pszText = buf.as_mut_ptr();
                    it.cchTextMax = 128;
                    SendMessageW(hdr, HDM_GETITEMW, i, &mut it as *mut _ as isize);
                    let drives = ST.with(|s| s.try_borrow().is_ok_and(|s| this_pc(&s.dir))) && !searching();
                    let sorted = !drives && SORT_COL.load(Relaxed) == i;
                    let arrow = if !sorted { "" } else if SORT_ASC.load(Relaxed) { "  \u{2191}" } else { "  \u{2193}" };
                    let f = kept_font(13, if sorted { 600 } else { 400 }, ui_face()) as HFONT;
                    let of = SelectObject(dc, f);
                    SetBkMode(dc, TRANSPARENT as i32);
                    let all = if i == 0 { checks::all_box(r) } else { None };
                    if let Some(b) = all { checks::draw(dc, b, checks::all_marked(h)); }
                    let left = all.map_or(r.left + sc(CELL_LEFT), |b| b.right + sc(8));
                    text(dc, &format!("{}{arrow}", wstr(buf.as_ptr())), rc(left, r.top, r.right - if i == 3 { size_inset() } else { sc(HEADER_RIGHT) }, r.bottom), if sorted { pal().text } else { pal().dim }, if i == 3 { DT_RIGHT } else { DT_LEFT });
                    SelectObject(dc, of);
                    CDRF_SKIPDEFAULT as isize
                }
                _ => 0,
            };
        }
    }
    if m == WM_LBUTTONDOWN {
        if !desk()
            && !showing_drives()
            && (GetWindowLongW(h, GWL_STYLE) as u32 & WS_VISIBLE) != 0
            && is_inactive_window(h)
        {
            let pt = POINT { x: lp as i16 as i32, y: ((lp >> 16) & 0xFFFF) as i16 as i32 };
            let i = draggable_item_at(h, pt);
            if i >= 0 {
                begin_inactive_left_drag(h, i, pt);
                return 0;
            }
        }
        if let Some(res) = range_sel::on_lbutton_down(h, wp, lp) { return res; }
    }
    if m == WM_KEYDOWN {
        if let Some(res) = range_sel::on_key_down(h, wp, lp) { return res; }
    }
    DefSubclassProc(h, m, wp, lp)
}

#[cfg(test)]
mod right_drag_tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn right_drag_exceeded_uses_euclidean_threshold() {
        let start = POINT { x: 100, y: 100 };
        assert!(!right_drag_exceeded(start, POINT { x: 100, y: 100 }, 20));
        assert!(!right_drag_exceeded(start, POINT { x: 112, y: 112 }, 20)); // ~17 px
        assert!(!right_drag_exceeded(start, POINT { x: 119, y: 100 }, 20));
        assert!(right_drag_exceeded(start, POINT { x: 120, y: 100 }, 20));
        assert!(right_drag_exceeded(start, POINT { x: 100, y: 80 }, 20));
        assert!(right_drag_exceeded(start, POINT { x: 115, y: 115 }, 20)); // ~21.2 px
    }

    #[test]
    fn right_click_and_drag_preserve_multi_selection_and_require_threshold() {
        thread_local! {
            static EVENTS: RefCell<Vec<(u32, i32)>> = const { RefCell::new(Vec::new()) };
        }
        unsafe extern "system" fn host_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
            if m == WM_NOTIFY {
                let hdr = &*(lp as *const NMHDR);
                if hdr.code == NM_RCLICK {
                    let a = &*(lp as *const NMITEMACTIVATE);
                    EVENTS.with_borrow_mut(|v| v.push((NM_RCLICK, a.iItem)));
                    return 1;
                }
                if hdr.code == LVN_BEGINRDRAG {
                    let lv = &*(lp as *const NMLISTVIEW);
                    EVENTS.with_borrow_mut(|v| v.push((LVN_BEGINRDRAG, lv.iItem)));
                    return 0;
                }
            }
            DefWindowProcW(h, m, wp, lp)
        }
        unsafe {
            set_dpi(96);
            InitCommonControlsEx(&INITCOMMONCONTROLSEX { dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_LISTVIEW_CLASSES });
            let inst = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(ptr::null());
            let cls = w("RxRightDragTestHost");
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(host_proc), hInstance: inst, lpszClassName: cls.as_ptr(), ..std::mem::zeroed() });
            let host = CreateWindowExW(0, cls.as_ptr(), ptr::null(), WS_POPUP, 0, 0, 400, 300, ptr::null_mut(), ptr::null_mut(), inst, ptr::null());
            assert!(!host.is_null());
            let list = CreateWindowExW(0, w("SysListView32").as_ptr(), ptr::null(), WS_CHILD | WS_VISIBLE | LVS_REPORT | LVS_OWNERDATA, 0, 0, 380, 280, host, 1 as _, inst, ptr::null());
            assert!(!list.is_null());
            SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, LVS_EX_FULLROWSELECT as isize);
            let mut col = LVCOLUMNW { mask: LVCF_WIDTH, cx: 340, ..std::mem::zeroed() };
            SendMessageW(list, LVM_INSERTCOLUMNW, 0, &mut col as *mut _ as isize);
            let dir = PathBuf::from(r"C:\fixture");
            let mk_row = |name: &str| Row { display_date: None, name: name.into(), dir: false, size: 0, time: 0, icon: -1, thumb: -2, hdr: false, grp: -1 };
            ST.with_borrow_mut(|st| {
                st.list = list;
                st.main_list = list;
                st.dir = dir.clone();
                st.rows = [mk_row("a.txt"), mk_row("b.txt"), mk_row("c.txt"), mk_row("d.txt")].into();
                st.thumbs = false;
                st.grouped_icons = false;
            });
            SendMessageW(list, LVM_SETITEMCOUNT, 4, 0);
            assert_ne!(SetWindowSubclass(list, Some(list_sub), 1, 0), 0);

            let select_idx = |idx: usize| {
                let mut it: LVITEMW = std::mem::zeroed();
                it.stateMask = LVIS_SELECTED;
                it.state = LVIS_SELECTED;
                SendMessageW(list, LVM_SETITEMSTATE, idx, &it as *const _ as isize);
            };
            let selected_indices = || -> Vec<usize> {
                (0..4).filter(|&i| (SendMessageW(list, LVM_GETITEMSTATE, i, LVIS_SELECTED as isize) as u32 & LVIS_SELECTED) != 0).collect()
            };
            let item_center = |idx: usize| -> POINT {
                let mut r = RECT { left: LVIR_BOUNDS as i32, ..std::mem::zeroed() };
                assert_ne!(SendMessageW(list, LVM_GETITEMRECT, idx, &mut r as *mut _ as isize), 0);
                POINT { x: (r.left + r.right) / 2, y: (r.top + r.bottom) / 2 }
            };
            let pack = |p: POINT| ((p.y as u16 as usize) << 16) | (p.x as u16 as usize);

            // Multi-select rows 0, 1, 2
            for idx in [0, 1, 2] { select_idx(idx); }
            assert_eq!(selected_indices(), vec![0, 1, 2]);

            // Small right-button jitter (< threshold) must NOT trigger right-drag and must keep all 3 selected.
            EVENTS.with_borrow_mut(Vec::clear);
            let p1 = item_center(1);
            let jitter = POINT { x: p1.x + 6, y: p1.y + 4 };
            SendMessageW(list, WM_RBUTTONDOWN, 0x0002, pack(p1) as isize);
            assert_eq!(selected_indices(), vec![0, 1, 2], "WM_RBUTTONDOWN on selected item must preserve multi-selection");
            SendMessageW(list, WM_MOUSEMOVE, 0x0002, pack(jitter) as isize);
            assert!(EVENTS.with_borrow(Vec::is_empty), "small movement must not start right-drag");
            SendMessageW(list, WM_RBUTTONUP, 0, pack(jitter) as isize);
            assert_eq!(EVENTS.with_borrow(Clone::clone), vec![(NM_RCLICK, 1)]);
            assert_eq!(selected_indices(), vec![0, 1, 2], "WM_RBUTTONUP must preserve multi-selection");

            // Deliberate drag (>= threshold) triggers LVN_BEGINRDRAG with all 3 items still selected.
            EVENTS.with_borrow_mut(Vec::clear);
            let thr = right_drag_threshold();
            let far = POINT { x: p1.x + thr, y: p1.y };
            SendMessageW(list, WM_RBUTTONDOWN, 0x0002, pack(p1) as isize);
            SendMessageW(list, WM_MOUSEMOVE, 0x0002, pack(far) as isize);
            assert_eq!(EVENTS.with_borrow(Clone::clone), vec![(LVN_BEGINRDRAG, 1)]);
            assert_eq!(selected_indices(), vec![0, 1, 2], "starting right-drag must preserve multi-selection");

            // Right-clicking an unselected item (row 3) selects it cleanly.
            let p3 = item_center(3);
            SendMessageW(list, WM_RBUTTONDOWN, 0x0002, pack(p3) as isize);
            SendMessageW(list, WM_RBUTTONUP, 0, pack(p3) as isize);
            assert_eq!(selected_indices(), vec![3]);

            DestroyWindow(host);
            ST.with_borrow_mut(|st| { st.list = ptr::null_mut(); st.main_list = ptr::null_mut(); st.rows.clear(); });
        }
    }

    #[test]
    fn mouse_activate_deferral_and_left_drag_threshold() {
        assert!(should_defer_mouse_activate(false, true, HTCLIENT as u16, WM_LBUTTONDOWN, true, true));
        assert!(should_defer_mouse_activate(false, true, HTCLIENT as u16, WM_RBUTTONDOWN, true, true));
        assert!(!should_defer_mouse_activate(false, true, HTCLIENT as u16, WM_RBUTTONDOWN, true, false));
        assert!(!should_defer_mouse_activate(true, true, HTCLIENT as u16, WM_LBUTTONDOWN, true, true));
        assert!(!should_defer_mouse_activate(false, false, HTCLIENT as u16, WM_LBUTTONDOWN, true, true));
        assert!(!should_defer_mouse_activate(false, true, HTVSCROLL as u16, WM_LBUTTONDOWN, true, true));
        assert!(!should_defer_mouse_activate(false, true, HTCLIENT as u16, WM_LBUTTONDBLCLK, true, true));
        assert!(!should_defer_mouse_activate(false, true, HTCLIENT as u16, WM_MBUTTONDOWN, true, true));
        assert!(!should_defer_mouse_activate(false, true, HTCLIENT as u16, WM_LBUTTONDOWN, false, true));

        let s = POINT { x: 50, y: 50 };
        assert!(!left_drag_exceeded(s, POINT { x: 53, y: 53 }, 4, 4));
        assert!(left_drag_exceeded(s, POINT { x: 54, y: 50 }, 4, 4));
        assert!(left_drag_exceeded(s, POINT { x: 50, y: 46 }, 4, 4));
    }

    #[test]
    fn inactive_window_drag_keeps_background_and_click_activates() {
        struct ForceGuard(Option<bool>);
        impl Drop for ForceGuard {
            fn drop(&mut self) {
                TEST_FORCE_INACTIVE.set(self.0);
                TEST_ACTIVATE_CALLS.set(0);
            }
        }
        thread_local! {
            static EVENTS: RefCell<Vec<(u32, i32)>> = const { RefCell::new(Vec::new()) };
        }
        unsafe extern "system" fn host_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
            if m == WM_NOTIFY {
                let hdr = &*(lp as *const NMHDR);
                if hdr.code == LVN_BEGINDRAG {
                    let lv = &*(lp as *const NMLISTVIEW);
                    EVENTS.with_borrow_mut(|v| v.push((LVN_BEGINDRAG, lv.iItem)));
                    return 0;
                }
                if hdr.code == LVN_BEGINRDRAG {
                    let lv = &*(lp as *const NMLISTVIEW);
                    EVENTS.with_borrow_mut(|v| v.push((LVN_BEGINRDRAG, lv.iItem)));
                    return 0;
                }
                if hdr.code == LVN_ITEMACTIVATE {
                    let a = &*(lp as *const NMITEMACTIVATE);
                    EVENTS.with_borrow_mut(|v| v.push((LVN_ITEMACTIVATE, a.iItem)));
                    return 0;
                }
                if hdr.code == NM_RCLICK {
                    let a = &*(lp as *const NMITEMACTIVATE);
                    EVENTS.with_borrow_mut(|v| v.push((NM_RCLICK, a.iItem)));
                    return 1;
                }
            }
            DefWindowProcW(h, m, wp, lp)
        }

        let _force_guard = ForceGuard(TEST_FORCE_INACTIVE.replace(Some(true)));
        let _mark_guard = crate::marks::test_scope(true, &[]);
        unsafe {
            set_dpi(96);
            InitCommonControlsEx(&INITCOMMONCONTROLSEX { dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_LISTVIEW_CLASSES });
            let inst = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(ptr::null());
            let cls = w("RxInactiveDragTestHost");
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(host_proc), hInstance: inst, lpszClassName: cls.as_ptr(), ..std::mem::zeroed() });
            let host = CreateWindowExW(0, cls.as_ptr(), ptr::null(), WS_POPUP, 0, 0, 460, 340, ptr::null_mut(), ptr::null_mut(), inst, ptr::null());
            assert!(!host.is_null());
            let list = CreateWindowExW(0, w("SysListView32").as_ptr(), ptr::null(), WS_CHILD | WS_VISIBLE | LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS, 0, 0, 440, 320, host, 1 as _, inst, ptr::null());
            assert!(!list.is_null());
            SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, LVS_EX_FULLROWSELECT as isize);
            let mut col = LVCOLUMNW { mask: LVCF_WIDTH, cx: 400, ..std::mem::zeroed() };
            SendMessageW(list, LVM_INSERTCOLUMNW, 0, &mut col as *mut _ as isize);

            let dir = PathBuf::from(r"C:\fixture");
            let mk_row = |name: &str, hdr: bool| Row { display_date: None, name: name.into(), dir: false, size: 0, time: 0, icon: -1, thumb: -2, hdr, grp: -1 };
            ST.with_borrow_mut(|st| {
                st.list = list;
                st.main_list = list;
                st.dir = dir.clone();
                st.rows = [
                    mk_row("img0.png", false),
                    mk_row("img1.png", false),
                    mk_row("img2.png", false),
                    mk_row("#Today", true),
                    mk_row("::{645FF040-5081-101B-9F08-00AA002F954E}", false),
                ].into();
                st.thumbs = false;
                st.grouped_icons = false;
            });
            SendMessageW(list, LVM_SETITEMCOUNT, 5, 0);
            assert_ne!(SetWindowSubclass(list, Some(list_sub), 1, 0), 0);

            let select_idx = |idx: usize| {
                let mut it: LVITEMW = std::mem::zeroed();
                it.stateMask = LVIS_SELECTED;
                it.state = LVIS_SELECTED;
                SendMessageW(list, LVM_SETITEMSTATE, idx, &it as *const _ as isize);
            };
            let selected_indices = || -> Vec<usize> {
                (0..5).filter(|&i| (SendMessageW(list, LVM_GETITEMSTATE, i, LVIS_SELECTED as isize) as u32 & LVIS_SELECTED) != 0).collect()
            };
            let item_rect = |idx: usize| -> RECT {
                let mut r = RECT { left: LVIR_BOUNDS as i32, ..std::mem::zeroed() };
                assert_ne!(SendMessageW(list, LVM_GETITEMRECT, idx, &mut r as *mut _ as isize), 0);
                r
            };
            let item_center = |idx: usize| -> POINT {
                let r = item_rect(idx);
                POINT { x: (r.left + r.right) / 2, y: (r.top + r.bottom) / 2 }
            };
            let pack = |p: POINT| ((p.y as u16 as usize) << 16) | (p.x as u16 as usize);
            let ma_lp = |ht: u32, msg: u32| (((msg as usize) << 16) | (ht as usize)) as isize;

            let p0 = item_center(0);
            let p1 = item_center(1);
            let p2 = item_center(2);
            let p_hdr = item_center(3);
            let p_special = item_center(4);
            let p_empty = POINT { x: p0.x, y: item_rect(4).bottom + 60 };
            let r0 = item_rect(0);
            let p_mark = POINT { x: sc(CARD_X) + sc(6), y: r0.top + sc(compact::cur().card_top) + sc(5) };

            // WM_MOUSEACTIVATE defers activation on draggable items (L/R down), NOT empty space/headers/special/marks/dblclk/active.
            assert!(should_defer_list_mouse_activate(list, ma_lp(HTCLIENT, WM_LBUTTONDOWN), p1));
            assert!(should_defer_list_mouse_activate(list, ma_lp(HTCLIENT, WM_RBUTTONDOWN), p1));
            assert!(!should_defer_list_mouse_activate(list, ma_lp(HTCLIENT, WM_LBUTTONDBLCLK), p1));
            assert!(!should_defer_list_mouse_activate(list, ma_lp(HTCLIENT, WM_LBUTTONDOWN), p_empty));
            assert!(!should_defer_list_mouse_activate(list, ma_lp(HTCLIENT, WM_LBUTTONDOWN), p_hdr));
            assert!(!should_defer_list_mouse_activate(list, ma_lp(HTCLIENT, WM_LBUTTONDOWN), p_special));
            assert!(!should_defer_list_mouse_activate(list, ma_lp(HTCLIENT, WM_LBUTTONDOWN), POINT { x: 40, y: 4 }));
            assert!(!should_defer_list_mouse_activate(list, ma_lp(HTCLIENT, WM_LBUTTONDOWN), p_mark), "blue diamond click must activate immediately");
            assert!(should_defer_list_mouse_activate(list, ma_lp(HTCLIENT, WM_RBUTTONDOWN), p_mark), "right-drag on mark corner still defers");
            TEST_FORCE_INACTIVE.set(Some(false));
            assert!(!should_defer_list_mouse_activate(list, ma_lp(HTCLIENT, WM_LBUTTONDOWN), p1));
            TEST_FORCE_INACTIVE.set(Some(true));

            // 1. Inactive left-drag on unselected item: selects item, emits LVN_BEGINDRAG past threshold, NEVER activates.
            EVENTS.with_borrow_mut(Vec::clear);
            TEST_ACTIVATE_CALLS.set(0);
            let (cx, _) = left_drag_threshold();
            SendMessageW(list, WM_LBUTTONDOWN, 0x0001, pack(p1) as isize);
            assert_eq!(selected_indices(), vec![1]);
            assert_eq!(TEST_ACTIVATE_CALLS.get(), 0);
            SendMessageW(list, WM_MOUSEMOVE, 0x0001, pack(POINT { x: p1.x + cx - 1, y: p1.y }) as isize);
            assert!(EVENTS.with_borrow(Vec::is_empty));
            SendMessageW(list, WM_MOUSEMOVE, 0x0001, pack(POINT { x: p1.x + cx, y: p1.y }) as isize);
            assert_eq!(EVENTS.with_borrow(Clone::clone), vec![(LVN_BEGINDRAG, 1)]);
            assert_eq!(TEST_ACTIVATE_CALLS.get(), 0, "dragging from inactive window must never activate Explorer");
            assert_eq!(selected_indices(), vec![1]);

            // 2. Inactive left-drag on multi-selected items: preserves entire selection and never activates.
            for idx in [0, 1, 2] { select_idx(idx); }
            EVENTS.with_borrow_mut(Vec::clear);
            TEST_ACTIVATE_CALLS.set(0);
            SendMessageW(list, WM_LBUTTONDOWN, 0x0001, pack(p1) as isize);
            assert_eq!(selected_indices(), vec![0, 1, 2], "multi-selection preserved on inactive press");
            SendMessageW(list, WM_MOUSEMOVE, 0x0001, pack(POINT { x: p1.x + cx, y: p1.y }) as isize);
            assert_eq!(EVENTS.with_borrow(Clone::clone), vec![(LVN_BEGINDRAG, 1)]);
            assert_eq!(selected_indices(), vec![0, 1, 2], "multi-selection preserved into LVN_BEGINDRAG");
            assert_eq!(TEST_ACTIVATE_CALLS.get(), 0);

            // 3. Inactive plain click (no drag) on multi-selected item: collapses selection on up and activates Explorer.
            EVENTS.with_borrow_mut(Vec::clear);
            TEST_ACTIVATE_CALLS.set(0);
            SendMessageW(list, WM_LBUTTONDOWN, 0x0001, pack(p1) as isize);
            assert_eq!(TEST_ACTIVATE_CALLS.get(), 0);
            SendMessageW(list, WM_LBUTTONUP, 0, pack(p1) as isize);
            assert_eq!(selected_indices(), vec![1], "plain click collapses multi-selection on release");
            assert_eq!(TEST_ACTIVATE_CALLS.get(), 1, "plain click activates Explorer on release");
            assert!(EVENTS.with_borrow(Vec::is_empty));

            // 4. Double-click starting from inactive window: first click activates on up, WM_LBUTTONDBLCLK fires LVN_ITEMACTIVATE.
            EVENTS.with_borrow_mut(Vec::clear);
            TEST_ACTIVATE_CALLS.set(0);
            SendMessageW(list, WM_LBUTTONDOWN, 0x0001, pack(p2) as isize);
            SendMessageW(list, WM_LBUTTONUP, 0, pack(p2) as isize);
            assert_eq!(TEST_ACTIVATE_CALLS.get(), 1);
            TEST_FORCE_INACTIVE.set(Some(false));
            SendMessageW(list, WM_LBUTTONDBLCLK, 0x0001, pack(p2) as isize);
            assert!(
                EVENTS.with_borrow(|v| v.contains(&(LVN_ITEMACTIVATE, 2))),
                "double-click after inactive first click must activate item 2, got {:?}",
                EVENTS.with_borrow(Clone::clone)
            );
            TEST_FORCE_INACTIVE.set(Some(true));

            // 5. Inactive right-drag does not activate, while inactive right-click activates on release before NM_RCLICK.
            EVENTS.with_borrow_mut(Vec::clear);
            TEST_ACTIVATE_CALLS.set(0);
            let rthr = right_drag_threshold();
            SendMessageW(list, WM_RBUTTONDOWN, 0x0002, pack(p0) as isize);
            assert_eq!(TEST_ACTIVATE_CALLS.get(), 0);
            SendMessageW(list, WM_MOUSEMOVE, 0x0002, pack(POINT { x: p0.x + rthr, y: p0.y }) as isize);
            assert_eq!(EVENTS.with_borrow(Clone::clone), vec![(LVN_BEGINRDRAG, 0)]);
            assert_eq!(TEST_ACTIVATE_CALLS.get(), 0);

            EVENTS.with_borrow_mut(Vec::clear);
            TEST_ACTIVATE_CALLS.set(0);
            SendMessageW(list, WM_RBUTTONDOWN, 0x0002, pack(p0) as isize);
            SendMessageW(list, WM_RBUTTONUP, 0, pack(p0) as isize);
            assert_eq!(EVENTS.with_borrow(Clone::clone), vec![(NM_RCLICK, 0)]);
            assert_eq!(TEST_ACTIVATE_CALLS.get(), 1);

            DestroyWindow(host);
            ST.with_borrow_mut(|st| { st.list = ptr::null_mut(); st.main_list = ptr::null_mut(); st.rows.clear(); });
        }
    }

    #[test]
    fn custom_drag_fixes_drag_image_offset_in_icon_and_details_views() {
        // Pure offset clamping tests
        let xy = |p: POINT| (p.x, p.y);
        assert_eq!(
            xy(compute_drag_image_offset(POINT { x: 400, y: 426 }, POINT { x: 320, y: 360 }, SIZE { cx: 161, cy: 151 })),
            (80, 66)
        );
        assert_eq!(
            xy(compute_drag_image_offset(POINT { x: 500, y: 426 }, POINT { x: 0, y: 360 }, SIZE { cx: 301, cy: 151 })),
            (300, 66)
        );
        assert_eq!(
            xy(compute_drag_image_offset(POINT { x: 10, y: 10 }, POINT { x: 50, y: 50 }, SIZE { cx: 100, cy: 100 })),
            (0, 0)
        );

        struct ForceGuard(Option<bool>);
        impl Drop for ForceGuard {
            fn drop(&mut self) {
                TEST_FORCE_INACTIVE.set(self.0);
                TEST_ACTIVATE_CALLS.set(0);
            }
        }
        thread_local! {
            static MEASURED: Cell<Option<(SIZE, POINT)>> = const { Cell::new(None) };
        }
        unsafe extern "system" fn host_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
            if m == WM_NOTIFY {
                let hdr = &*(lp as *const NMHDR);
                if hdr.code == LVN_BEGINDRAG || hdr.code == LVN_BEGINRDRAG {
                    let mut shdi: SHDRAGIMAGE = std::mem::zeroed();
                    let ok = SendMessageW(hdr.hwndFrom, drag_image_msg(), 0, &mut shdi as *mut _ as isize);
                    assert_ne!(ok, 0, "DI_GETDRAGIMAGE must succeed");
                    MEASURED.set(Some((shdi.sizeDragImage, shdi.ptOffset)));
                    if !shdi.hbmpDragImage.is_null() {
                        DeleteObject(shdi.hbmpDragImage as _);
                    }
                    return 0;
                }
            }
            DefWindowProcW(h, m, wp, lp)
        }

        let _force_guard = ForceGuard(TEST_FORCE_INACTIVE.replace(Some(true)));
        let _mark_guard = crate::marks::test_scope(false, &[]);
        unsafe {
            set_dpi(96);
            InitCommonControlsEx(&INITCOMMONCONTROLSEX { dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_LISTVIEW_CLASSES });
            let inst = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(ptr::null());
            let cls = w("RxDragImgOffsetTestHost");
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(host_proc), hInstance: inst, lpszClassName: cls.as_ptr(), ..std::mem::zeroed() });
            let host = CreateWindowExW(0, cls.as_ptr(), ptr::null(), WS_POPUP, 0, 0, 800, 700, ptr::null_mut(), ptr::null_mut(), inst, ptr::null());
            assert!(!host.is_null());
            let list = CreateWindowExW(0, w("SysListView32").as_ptr(), ptr::null(), WS_CHILD | WS_VISIBLE | LVS_ICON | LVS_SHOWSELALWAYS, 0, 0, 760, 660, host, 1 as _, inst, ptr::null());
            assert!(!list.is_null());
            let il = ImageList_Create(128, 128, ILC_COLOR32, 4, 4);
            SendMessageW(list, LVM_SETIMAGELIST, LVSIL_NORMAL as usize, il as isize);
            SendMessageW(list, LVM_SETICONSPACING, 0, ((180isize) << 16) | 160isize);
            let mut rows = Vec::new();
            for i in 0..16 {
                let name = format!("img_{i}.png");
                let mut wide = w(&name);
                let mut it: LVITEMW = std::mem::zeroed();
                it.mask = LVIF_TEXT | LVIF_IMAGE;
                it.iItem = i;
                it.pszText = wide.as_mut_ptr();
                it.iImage = 0;
                SendMessageW(list, LVM_INSERTITEMW, 0, &it as *const _ as isize);
                rows.push(Row { display_date: None, name, dir: false, size: 0, time: 0, icon: -1, thumb: -2, hdr: false, grp: -1 });
            }
            ST.with_borrow_mut(|st| {
                st.list = list;
                st.main_list = list;
                st.dir = PathBuf::from(r"C:\fixture");
                st.rows = rows;
                st.thumbs = true;
                st.grouped_icons = false;
            });
            assert_ne!(SetWindowSubclass(list, Some(list_sub), 1, 0), 0);

            let mut rb = RECT { left: LVIR_BOUNDS as i32, ..std::mem::zeroed() };
            assert_ne!(SendMessageW(list, LVM_GETITEMRECT, 10, &mut rb as *mut _ as isize), 0);
            let click = POINT { x: (rb.left + rb.right) / 2, y: (rb.top + rb.bottom) / 2 };
            let pack = |p: POINT| ((p.y as u16 as usize) << 16) | (p.x as u16 as usize);
            let (cx, _) = left_drag_threshold();

            // Inactive left-drag on item 10 (never seen native WM_LBUTTONDOWN): ptOffset must match click - bounds.top_left!
            MEASURED.set(None);
            SendMessageW(list, WM_LBUTTONDOWN, 0x0001, pack(click) as isize);
            SendMessageW(list, WM_MOUSEMOVE, 0x0001, pack(POINT { x: click.x + cx, y: click.y }) as isize);
            let (sz, off) = MEASURED.get().expect("LVN_BEGINDRAG should query DI_GETDRAGIMAGE");
            assert!(sz.cx > 100 && sz.cy > 100, "expected thumbnail bitmap size, got ({}, {})", sz.cx, sz.cy);
            assert_eq!(off.x, click.x - rb.left, "drag image X offset must align with cursor");
            assert_eq!(off.y, click.y - rb.top, "drag image Y offset must align with cursor (not stale negative y)");

            // Right-drag on item 10 also gets the exact aligned ptOffset!
            MEASURED.set(None);
            let rthr = right_drag_threshold();
            SendMessageW(list, WM_RBUTTONDOWN, 0x0002, pack(click) as isize);
            SendMessageW(list, WM_MOUSEMOVE, 0x0002, pack(POINT { x: click.x + rthr, y: click.y }) as isize);
            let (_, roff) = MEASURED.get().expect("LVN_BEGINRDRAG should query DI_GETDRAGIMAGE");
            assert_eq!(roff.x, click.x - rb.left);
            assert_eq!(roff.y, click.y - rb.top);

            DestroyWindow(host);
            ImageList_Destroy(il);
            ST.with_borrow_mut(|st| { st.list = ptr::null_mut(); st.main_list = ptr::null_mut(); st.rows.clear(); st.thumbs = false; });
        }
    }
}
