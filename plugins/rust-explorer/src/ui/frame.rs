#![allow(unsafe_op_in_unsafe_fn)]
use super::*;
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};

// ---------- window frame ----------

/// Whether `h` uses the integrated tab-bar titlebar (normal/maximized browser windows; not desktop or F11 fullscreen).
pub(crate) fn custom_titlebar(h: HWND) -> bool {
    !desk() && !h.is_null() && unsafe { (GetWindowLongW(h, GWL_STYLE) as u32 & WS_OVERLAPPEDWINDOW) != 0 }
}

/// Top resize grab-band height inside the client area (0 when maximized so top-edge controls stay flush with the screen top).
pub(crate) fn top_resize_h(zoomed: bool) -> i32 {
    if zoomed { 0 } else { sc(5) }
}

/// Computes the client top edge after `DefWindowProcW(WM_NCCALCSIZE)`: removes the standard caption bar while
/// preserving the invisible frame inset when maximized so the tab strip is never clipped off-screen.
pub(crate) fn nc_calc_top(orig_top: i32, orig_bottom: i32, def_bottom: i32, zoomed: bool) -> i32 {
    if zoomed { orig_top + (orig_bottom - def_bottom).max(0) } else { orig_top }
}

/// `WM_NCCALCSIZE` for the integrated titlebar: keeps native left/right/bottom resize borders and DWM rounded corners/shadow.
pub(crate) unsafe fn on_nc_calc_size(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let rc = if wp != 0 {
        &mut (*(lp as *mut NCCALCSIZE_PARAMS)).rgrc[0]
    } else {
        &mut *(lp as *mut RECT)
    };
    let (orig_top, orig_bottom) = (rc.top, rc.bottom);
    let res = DefWindowProcW(h, m, wp, lp);
    rc.top = nc_calc_top(orig_top, orig_bottom, rc.bottom, IsZoomed(h) != 0);
    res
}

/// `WM_NCHITTEST` for the integrated titlebar: upgrades top corners/edge for resizing and turns empty tab-row space into `HTCAPTION`.
pub(crate) unsafe fn on_nc_hit_test(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let hit = DefWindowProcW(h, m, wp, lp);
    let (sx, sy) = ((lp & 0xFFFF) as i16 as i32, ((lp >> 16) & 0xFFFF) as i16 as i32);
    let mut wr: RECT = std::mem::zeroed();
    GetWindowRect(h, &mut wr);
    let zoomed = IsZoomed(h) != 0;
    let resize_top = top_resize_h(zoomed);
    let corner = sc(12);
    if hit != HTCLIENT as isize {
        if !zoomed && sy < wr.top + corner {
            if hit == HTLEFT as isize { return HTTOPLEFT as isize; }
            if hit == HTRIGHT as isize { return HTTOPRIGHT as isize; }
        }
        return hit;
    }
    let mut pt = POINT { x: sx, y: sy };
    ScreenToClient(h, &mut pt);
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(h, &mut cr);
    if !zoomed && pt.y >= 0 && pt.y < resize_top {
        return if pt.x < corner { HTTOPLEFT } else if pt.x >= cr.right - corner { HTTOPRIGHT } else { HTTOP } as isize;
    }
    if pt.y >= 0 && pt.y < sc(40) {
        return HTCAPTION as isize;
    }
    HTCLIENT as isize
}

/// Dark title bar in the bar's colours, rounded corners.
pub fn dark_title(h: HWND) {
    unsafe {
        let set = |attr: u32, v: i32| { DwmSetWindowAttribute(h, attr, &v as *const _ as _, 4); };
        set(20, !winrust_common::style::style().light() as i32); // immersive dark mode, except on the light style
        set(33, if winrust_common::style::style().square() { 1 } else { 2 }); // round corners, square in the terminal and tiling styles
        set(35, pal().bg as i32); // caption
        set(36, pal().text as i32); // caption text
        set(34, pal().line as i32); // border
    }
}

/// Shows a new window with `show`, but on screen only once it is painted: Windows puts a window up at once, and until its
/// first WM_PAINT what it had at its first size is plain white (#2552). Painting right after `show` is still too late now and
/// then; a cloaked window counts as visible, so it can paint before anyone sees it. The price is Windows' opening animation.
pub fn show_painted(h: HWND, show: impl FnOnce()) {
    unsafe {
        let cloak = |on: i32| { DwmSetWindowAttribute(h, DWMWA_CLOAK as u32, &on as *const _ as _, 4); };
        cloak(1);
        show();
        RedrawWindow(h, ptr::null(), ptr::null_mut(), RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN | RDW_UPDATENOW);
        cloak(0);
    }
}

/// While it lives nothing of window `h` is painted; then all of it at once. Opening a folder moves, shows and refills several
/// child windows, and each step was seen on its own.
pub(crate) struct Frozen(HWND);

/// None for a window that is not on screen: the message that ends the freeze would show it.
pub(crate) fn freeze(h: HWND) -> Option<Frozen> {
    unsafe { (IsWindowVisible(h) != 0).then(|| { SendMessageW(h, WM_SETREDRAW, 0, 0); Frozen(h) }) }
}

impl Drop for Frozen {
    fn drop(&mut self) {
        unsafe {
            SendMessageW(self.0, WM_SETREDRAW, 1, 0);
            RedrawWindow(self.0, ptr::null(), ptr::null_mut(), RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW);
        }
    }
}

/// Dark context menus / scrollbars for the whole process (uxtheme's unnamed exports 135 and 136). Missing = stays light.
pub fn dark_mode() {
    winrust_common::style::menus();
}

/// The WinRust style changed (the topbar's broadcast): the lists take the new colours and font, everything repaints.
pub unsafe fn restyle(h: HWND) {
    unsafe extern "system" fn each(c: HWND, _: LPARAM) -> i32 {
        let mut cls = [0u16; 32];
        let n = GetClassNameW(c, cls.as_mut_ptr(), 32).max(0) as usize;
        if String::from_utf16_lossy(&cls[..n]) == "SysListView32" {
            style_list(c);
        }
        1
    }
    NEW_W.set(0); // the New button is measured again with the new style's font
    SORT_W.set(0); // the Sort button is measured again with the new style's font
    let old_brush = BRUSH.replace(0);
    if old_brush != 0 { DeleteObject(old_brush as HGDIOBJ); }
    let (a, b) = FONTS.replace((0, 0)); // keep old fonts alive until the controls switch to their replacements
    let (list, glist, edit) = ST.with_borrow(|s| (s.main_list, s.glist, s.edit));
    if list.is_null() { EnumChildWindows(h, Some(each), 0); } // Recycle Bin owns its controls
    else {
        let _gm = overlays::layout_guard(list);
        let _gg = overlays::layout_guard(glist);
        style_browser_list(list, edit);
        measure_columns(list, false);
        if ST.with_borrow(|s| s.thumbs && !s.grouped_icons) { if !viewmode::list() { thumb_spacing(list); } InvalidateRect(list, ptr::null(), 1); }
        if !glist.is_null() {
            style_browser_list(glist, edit);
            // a new style or DPI changes the row height (and the border's colour): re-fit the date group boxes
            resize_group_images();
            if ST.with_borrow(|s| s.grouped_icons) { thumb_spacing(glist); fit_group_metrics(glist); InvalidateRect(glist, ptr::null(), 0); }
        }
        invalidate_heading_cache();
        crate::dual::restyle_partner(edit);
        crate::columns::restyle();
        crate::filter::restyle();
        crate::history::restyle();
        crate::palette::restyle();
    }
    for f in [a, b].into_iter().filter(|&f| f != 0) {
        DeleteObject(f as HGDIOBJ);
    }
    dark_title(h);
    dark_mode();
    // the window class was registered with the old background brush (shows while a pane resizes)
    let old = SetClassLongPtrW(h, GCLP_HBRBACKGROUND, CreateSolidBrush(pal().bg) as isize);
    DeleteObject(old as HGDIOBJ);
    RedrawWindow(h, ptr::null(), ptr::null_mut(), RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_FRAME);
}

/// Dark list: themed scrollbars and header, own colours and font, taller rows.
pub fn style_list(list: HWND) {
    style_list_with_font(list, font(14, 400, ui_face()));
}

pub fn style_browser_list(list: HWND, edit: HWND) {
    let (body, _) = list_fonts();
    style_list_with_font(list, body);
    unsafe {
        SendMessageW(edit, WM_SETFONT, body as usize, 1);
        let hdr = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
        if !hdr.is_null() { SetWindowSubclass(hdr, Some(hdr_sub), 2, 0); } // divider drags go through `resize_column`
    }
}

pub(crate) fn style_list_with_font(list: HWND, body: isize) {
    unsafe {
        let light = winrust_common::style::style().light(); // the dark scrollbar theme on a light list was #547
        SetWindowTheme(list, w(if light { "Explorer" } else { "DarkMode_Explorer" }).as_ptr(), ptr::null());
        let hdr = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
        SetWindowTheme(hdr, w(if light { "ItemsView" } else { "DarkMode_ItemsView" }).as_ptr(), ptr::null());
        for (m, c) in [(LVM_SETBKCOLOR, listbg()), (LVM_SETTEXTBKCOLOR, listbg()), (LVM_SETTEXTCOLOR, pal().text)] { SendMessageW(list, m, 0, c as isize); }
        SendMessageW(list, WM_SETFONT, body as usize, 1);
        let details = SendMessageW(list, LVM_GETVIEW, 0, 0) == LV_VIEW_DETAILS as isize;
        if details { crate::navigate::repitch_details(list); } else { row_height(list, false); }
        if !desk() && (GetWindowLongW(list, GWL_STYLE) as u32 & LVS_OWNERDATA) != 0 {
            SendMessageW(list, LVM_SETCALLBACKMASK, LVIS_CUT as usize, 0);
        }
        SetWindowSubclass(list, Some(list_sub), 1, 0); // paints the column header (the theme alone leaves it dim)
    }
}
