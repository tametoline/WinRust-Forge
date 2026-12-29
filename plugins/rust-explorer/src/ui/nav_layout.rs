#![allow(unsafe_op_in_unsafe_fn)]
use super::*;
use super::nav_pins::NAV;

/// Moves only `nav` and the file list views atomically (used during sidebar drag without repainting `chrome`).
pub(crate) unsafe fn layout_nav_and_list(cw: i32, ch: i32) {
    let (active_list, main_list, glist) = ST.with(|c| c.try_borrow().map_or((ptr::null_mut(), ptr::null_mut(), ptr::null_mut()), |s| (s.list, s.main_list, s.glist)));
    let nav = NAVWND.get() as HWND;
    let (top, status) = (chrome_height(cw), sc(STATUS_H));
    let (mut nc_w, mut rest, mut old_client_w) = (0, 0, 0);
    let main_details = !main_list.is_null() && SendMessageW(main_list, LVM_GETVIEW, 0, 0) == LV_VIEW_DETAILS as isize;
    if !main_list.is_null() {
        let mut wr: RECT = std::mem::zeroed();
        let mut lr: RECT = std::mem::zeroed();
        GetWindowRect(main_list, &mut wr);
        GetClientRect(main_list, &mut lr);
        nc_w = ((wr.right - wr.left) - lr.right).max(0);
        if main_details { rest = (1..4).map(|k| SendMessageW(main_list, LVM_GETCOLUMNWIDTH, k, 0) as i32).sum(); }
        old_client_w = lr.right;
    }
    let mut nw = if cw > sc(760) { sc(clamp_nav_w(nav_w_vis().round() as i32, cw, SCALE.get())) } else { 0 };
    if nw > 0 && !main_list.is_null() {
        let max_nw = (cw - rest - nc_w - sc(80) - sc(LIST_MARGIN)).max(sc(NAV_MIN_W));
        nw = nw.min(max_nw);
    }
    let h = (ch - top - status).max(0);
    let lx = nw + sc(LIST_MARGIN);
    let side = crate::details::window();
    let dw = crate::details::pane_w((cw - sc(LIST_MARGIN)).max(0), nw);
    let new_list_w = (cw - lx - dw).max(0);
    let fbar = crate::filter::window();
    let fbar_h = crate::filter::bar_height().min(h);
    let fbar_w = (cw - nw - dw).max(0);
    let content_top = top + fbar_h;
    let content_h = (h - fbar_h).max(0);
    let dual_on = crate::dual::is_visible();
    let live = NAV_DRAG.get().is_some() || NAV_ANIM_ON.get() || crate::details::dragging() || crate::dual::dragging_splitter();
    if dual_on && let Some((p_main, p_glist, p_active)) = crate::dual::partner_lists() {
        let ratio = crate::dual::split_pair().map_or(crate::dual::SPLIT_DEFAULT_RATIO, |p| p.ratio);
        let sep_w = sc(crate::dual::SPLIT_BAR_W);
        let hdr_h = sc(crate::dual::PANE_HDR_H);
        let (left_w, right_w) = crate::dual::pane_widths(new_list_w, sep_w, ratio, sc(180));
        let list_y = content_top + hdr_h;
        let list_h = (content_h - hdr_h).max(0);
        let left_x = lx;
        let sep_x = lx + left_w;
        let right_x = sep_x + sep_w;
        let act_side = crate::dual::active_side().unwrap_or(crate::dual::Side::Left);
        let (act_x, act_w, ptr_x, ptr_w) = match act_side {
            crate::dual::Side::Left => (left_x, left_w, right_x, right_w),
            crate::dual::Side::Right => (right_x, right_w, left_x, left_w),
        };
        let (hdr_l, hdr_r, splitter) = crate::dual::chrome_widgets();
        NAV_LAST_NW.set(nw);
        NAV_LAST_DW.set(dw);
        let _gm = overlays::layout_guard(main_list);
        let _gg = overlays::layout_guard(glist);
        let _gpm = overlays::layout_guard(p_main);
        let _gpg = overlays::layout_guard(p_glist);
        let flags = SWP_NOZORDER | SWP_NOACTIVATE | if live { SWP_NOCOPYBITS } else { 0 };
        MoveWindow(nav, 0, top, nw, h, 1);
        if !side.is_null() { MoveWindow(side, cw - dw, top, dw, h, 1); }
        if !fbar.is_null() && fbar_h > 0 { SetWindowPos(fbar, ptr::null_mut(), nw, top, fbar_w, fbar_h, flags); }
        if !hdr_l.is_null() { SetWindowPos(hdr_l, ptr::null_mut(), left_x, content_top, left_w, hdr_h, flags); }
        if !hdr_r.is_null() { SetWindowPos(hdr_r, ptr::null_mut(), right_x, content_top, right_w, hdr_h, flags); }
        if !splitter.is_null() { SetWindowPos(splitter, ptr::null_mut(), sep_x, content_top, sep_w, content_h, flags); }
        if !main_list.is_null() { SetWindowPos(main_list, ptr::null_mut(), act_x, list_y, act_w, list_h, flags); }
        if !glist.is_null() { SetWindowPos(glist, ptr::null_mut(), act_x, list_y, act_w, list_h, flags); }
        let col_wnd = crate::columns::window();
        if !col_wnd.is_null() && crate::columns::is_visible() {
            SetWindowPos(col_wnd, ptr::null_mut(), act_x, list_y, act_w, list_h, flags);
        }
        if !p_main.is_null() { SetWindowPos(p_main, ptr::null_mut(), ptr_x, list_y, ptr_w, list_h, flags); }
        if !p_glist.is_null() { SetWindowPos(p_glist, ptr::null_mut(), ptr_x, list_y, ptr_w, list_h, flags); }
        if main_details {
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(main_list, &mut cr);
            if cr.right > 0 { fit_browser_columns_opt(main_list, cr.right, false); }
        } else if !active_list.is_null() {
            crate::listing::small_columns(active_list);
        }
        if !p_main.is_null() {
            crate::dual::with_pane_in_st(p_main, || {
                let p_details = SendMessageW(p_main, LVM_GETVIEW, 0, 0) == LV_VIEW_DETAILS as isize;
                if p_details {
                    let mut cr: RECT = std::mem::zeroed();
                    GetClientRect(p_main, &mut cr);
                    if cr.right > 0 { fit_browser_columns_opt(p_main, cr.right, false); }
                } else if !p_active.is_null() {
                    crate::listing::small_columns(p_active);
                }
            });
        }
        invalidate_heading_cache();
        drop(_gpg);
        drop(_gpm);
        drop(_gg);
        drop(_gm);
        for wnd in [hdr_l, hdr_r, splitter, active_list, p_active] {
            if !wnd.is_null() {
                InvalidateRect(wnd, ptr::null(), 0);
            }
        }
        if live {
            for wnd in [active_list, p_active, hdr_l, hdr_r, splitter] {
                if !wnd.is_null() {
                    RedrawWindow(wnd, ptr::null(), ptr::null_mut(), RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_NOERASE | RDW_UPDATENOW);
                }
            }
        }
        return;
    }
    let new_client_w = (new_list_w - nc_w).max(0);
    thread_local! { static LAST_SIZE: Cell<(i32, i32)> = const { Cell::new((-1, -1)) }; }
    let (prev_nw, prev_dw, prev_sz) = (NAV_LAST_NW.get(), NAV_LAST_DW.get(), LAST_SIZE.get());
    if live && prev_nw == nw && prev_dw == dw && prev_sz == (cw, ch) {
        return;
    }
    NAV_LAST_NW.set(nw);
    NAV_LAST_DW.set(dw);
    LAST_SIZE.set((cw, ch));
    let _gm = overlays::layout_guard(main_list);
    let _gg = overlays::layout_guard(glist);
    // Live resize (drag / animation): the list moves sideways by the same amount its Name column changes, so Date, Type and
    // Size stay put on screen. Two blits used to break that: SetWindowPos copied the old picture to the new origin (the
    // columns jumped by the move) and LVM_SETCOLUMNWIDTH scrolled them back. Freeze the list, move it without copying its
    // bits, fix the column, then paint it once.
    if live && !active_list.is_null() { SendMessageW(active_list, WM_SETREDRAW, 0, 0); }
    let main_suppressed = live && active_list == main_list;
    if main_details && new_client_w < old_client_w { fit_browser_columns_opt(main_list, new_client_w, main_suppressed); }
    let list_flags = SWP_NOZORDER | SWP_NOACTIVATE | if live { SWP_NOCOPYBITS } else { 0 };
    let col_wnd = if crate::columns::is_visible() { crate::columns::window() } else { ptr::null_mut() };
    let show_fbar = !fbar.is_null() && fbar_h > 0;
    let count = 1 + (show_fbar as i32) + (!main_list.is_null() as i32) + (!glist.is_null() as i32) + (!side.is_null() as i32) + (!col_wnd.is_null() as i32);
    let mut hdwp = BeginDeferWindowPos(count);
    if !hdwp.is_null() {
        hdwp = DeferWindowPos(hdwp, nav, ptr::null_mut(), 0, top, nw, h, SWP_NOZORDER | SWP_NOACTIVATE);
        if !hdwp.is_null() && !side.is_null() {
            hdwp = DeferWindowPos(hdwp, side, ptr::null_mut(), cw - dw, top, dw, h, SWP_NOZORDER | SWP_NOACTIVATE | if live { SWP_NOCOPYBITS } else { 0 });
        }
        if !hdwp.is_null() && show_fbar {
            hdwp = DeferWindowPos(hdwp, fbar, ptr::null_mut(), nw, top, fbar_w, fbar_h, list_flags);
        }
        if !hdwp.is_null() && !main_list.is_null() {
            hdwp = DeferWindowPos(hdwp, main_list, ptr::null_mut(), lx, content_top, new_list_w, content_h, list_flags);
        }
        if !hdwp.is_null() && !glist.is_null() {
            hdwp = DeferWindowPos(hdwp, glist, ptr::null_mut(), lx, content_top, new_list_w, content_h, list_flags);
        }
        if !hdwp.is_null() && !col_wnd.is_null() {
            hdwp = DeferWindowPos(hdwp, col_wnd, ptr::null_mut(), lx, content_top, new_list_w, content_h, list_flags);
        }
        if !hdwp.is_null() { EndDeferWindowPos(hdwp); }
    } else {
        MoveWindow(nav, 0, top, nw, h, 1);
        if !side.is_null() { MoveWindow(side, cw - dw, top, dw, h, 1); }
        if show_fbar { MoveWindow(fbar, nw, top, fbar_w, fbar_h, 1); }
        if !main_list.is_null() { MoveWindow(main_list, lx, content_top, new_list_w, content_h, 1); }
        if !glist.is_null() { MoveWindow(glist, lx, content_top, new_list_w, content_h, 1); }
        if !col_wnd.is_null() { MoveWindow(col_wnd, lx, content_top, new_list_w, content_h, 1); }
    }
    // A height change or a pane can add/remove the scrollbar. Refit Details columns only in Details view,
    // and preserve Small Icons / List column spacing after resizing (#3611).
    if main_details {
        let mut cr: RECT = std::mem::zeroed();
        GetClientRect(main_list, &mut cr);
        if cr.right > 0 { fit_browser_columns_opt(main_list, cr.right, main_suppressed); }
    } else if !active_list.is_null() {
        crate::listing::small_columns(active_list);
    }
    invalidate_heading_cache();
    if live && !active_list.is_null() { SendMessageW(active_list, WM_SETREDRAW, 1, 0); }
    drop(_gg);
    drop(_gm);
    if live {
        if !active_list.is_null() {
            RedrawWindow(active_list, ptr::null(), ptr::null_mut(), RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_NOERASE | RDW_UPDATENOW);
        }
        // repaint only what moved, in the same frame as the list: the navigation pane stays put during a details pane drag,
        // and the pane repaints right away instead of waiting behind the pointer messages
        if prev_nw != nw { RedrawWindow(nav, ptr::null(), ptr::null_mut(), RDW_INVALIDATE | RDW_NOERASE | RDW_UPDATENOW); }
        if prev_dw != dw && !side.is_null() { RedrawWindow(side, ptr::null(), ptr::null_mut(), RDW_INVALIDATE | RDW_NOERASE | RDW_UPDATENOW); }
    }
}

/// Lays out the navigation pane, the file list views and the details pane again (used while the details pane is dragged).
pub(crate) unsafe fn relayout_pane(h: HWND) {
    let mut pr: RECT = std::mem::zeroed();
    GetClientRect(GetParent(h), &mut pr);
    layout_nav_and_list(pr.right, pr.bottom);
}

/// Chrome on top, the pane on the left (hidden when the window is narrow), the list takes the rest.
pub unsafe fn layout_children(cw: i32, ch: i32) {
    let chrome = ST.with(|c| c.try_borrow().map_or(ptr::null_mut(), |s| s.tab));
    MoveWindow(chrome, 0, 0, cw, chrome_height(cw), 1);
    if !chrome.is_null() { InvalidateRect(chrome, ptr::null(), 0); }
    layout_nav_and_list(cw, ch);
}

/// The pane's scroll offset after moving by `by` px: never past the first or the last item.
pub(crate) fn nav_clamp(cur: i32, by: i32, content: i32, view: i32) -> i32 {
    (cur + by).min(content - view).max(0)
}

/// The height of all the rows with the space around them (px).
pub(crate) fn nav_content() -> i32 {
    NAV.with_borrow(|n| n.iter().map(nav_h).sum::<i32>()) + sc(16)
}

pub(crate) unsafe fn nav_scroll(hwnd: HWND, by: i32) {
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut cr);
    let s = nav_clamp(NAVSCROLL.get(), by, nav_content(), cr.bottom);
    if NAVSCROLL.replace(s) != s { InvalidateRect(hwnd, ptr::null(), 0); }
}

/// Drives scroll together with Quick access and Favorites as a single continuous list (matching v0.9.0),
/// so systems with many volumes do not lose Quick access space to a pinned bottom block.
pub(crate) fn docked_drives(_rows: &[NavItem], _height: i32, _scroll: i32) -> Option<(usize, i32)> {
    None
}

/// Drawing, opening a folder and dropping files must all use the same visible rows.
pub(crate) fn pane_rows(rows: &[NavItem], height: i32, scroll: i32) -> impl Iterator<Item = (usize, &NavItem, i32)> {
    let dock = docked_drives(rows, height, scroll);
    let mut y = sc(8) - scroll;
    rows.iter().enumerate().filter_map(move |(i, it)| {
        if let Some((_, pos)) = dock.filter(|&(first, _)| i == first) { y = pos; }
        let top = y;
        y += nav_h(it);
        if let Some((first, pos)) = dock {
            if (i < first && y > pos) || (i > first && top >= height - sc(8)) { return None; }
        }
        (y > 0 && top < height).then_some((i, it, top))
    })
}

fn hit_row(rows: &[NavItem], y: i32, height: i32, scroll: i32) -> Option<usize> {
    if y < 0 || y >= height { return None; }
    pane_rows(rows, height, scroll).find_map(|(i, it, top)| {
        (y >= top && y < top + nav_h(it) && !it.path.as_os_str().is_empty()).then_some(i)
    })
}

/// Index under the pointer, using the same drive positions as paint_nav.
pub(crate) fn nav_hit(y: i32) -> Option<usize> {
    let mut cr = RECT::default();
    let hwnd = NAVWND.get() as HWND;
    if !hwnd.is_null() { unsafe { GetClientRect(hwnd, &mut cr); } }
    NAV.with_borrow(|n| hit_row(n, y, cr.bottom, NAVSCROLL.get()))
}

/// Any row under y: a section heading too.
pub(crate) fn nav_row_at(y: i32) -> Option<usize> {
    let mut cr = RECT::default();
    let hwnd = NAVWND.get() as HWND;
    if !hwnd.is_null() { unsafe { GetClientRect(hwnd, &mut cr); } }
    if y < 0 || y >= cr.bottom { return None; }
    NAV.with_borrow(|n| pane_rows(n, cr.bottom, NAVSCROLL.get()).find_map(|(i, it, top)| (y >= top && y < top + nav_h(it)).then_some(i)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drives_keep_their_capacity_and_click_area_in_folders_and_this_pc() {
        let _guard = compact::TESTING.lock().unwrap_or_else(|e| e.into_inner());
        let row = |p: &str, cap| NavItem { path: p.into(), title: String::new(), glyph: "", cap, sec: None };
        let mut rows: Vec<_> = (0..13).map(|_| row("pin", None)).collect();
        rows.extend([row(THIS_PC, None), row("C:", Some((12, 100))), row("D:", Some((20, 200))),
            row("E:", Some((10, 10))), row(MAPDRIVE, None)]);
        for dpi in [96, 144, 168, 192] {
            set_dpi(dpi);
            for dir in [THIS_PC, r"C:\", r"C:\Users", r"D:\Pictures"] {
                ST.with_borrow_mut(|s| s.dir = dir.into());
                let (view, drive, line) = (sc(490), sc(compact::cur().nav_drive), sc(compact::cur().nav_row));
                assert_eq!(nav_h(&rows[14]), drive);
                assert_eq!(docked_drives(&rows, view, 0), None, "drives scroll with the list instead of pinning");
                let scroll = rows.iter().map(nav_h).sum::<i32>() + sc(16) - view;
                let this_pc_top = sc(8) - scroll + rows[..13].iter().map(nav_h).sum::<i32>();
                assert_eq!(hit_row(&rows, sc(8) + line, view, 0), Some(1));
                assert!(pane_rows(&rows, view, 0).next().is_some());
                for k in 0..3 {
                    let end = this_pc_top + line + (k + 1) * drive;
                    for y in [end - drive, end - 1] {
                        assert_eq!(hit_row(&rows, y, view, scroll), Some(14 + k as usize));
                    }
                }
                assert_eq!(hit_row(&rows, view - sc(9), view, scroll), Some(17));
                assert_eq!(docked_drives(&rows, sc(140), 0), None);
                assert_eq!(docked_drives(&rows, sc(900), 0), None);
            }
        }
        set_dpi(96);
    }
}
