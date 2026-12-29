//! rust-explorer: custom-draw guards, painted-item tracking, and item overlays (shortcut arrows & check boxes, #2759).
#![allow(unsafe_op_in_unsafe_fn)]
use super::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetFocus;

pub(crate) mod checks;

/// `NMLVCUSTOMDRAW.dwItemType` constants from Win32 `commctrl.h`.
pub(crate) const LVCDI_ITEM: u32 = 0x0000_0000;
pub(crate) const LVCDI_GROUP: u32 = 0x0000_0001;
pub(crate) const LVCDI_ITEMSLIST: u32 = 0x0000_0002;

thread_local! {
    static LAYOUT_DEPTH: RefCell<HashMap<isize, u32>> = RefCell::new(HashMap::new());
    static OVERLAY_ACTIVE: Cell<bool> = const { Cell::new(false) };
    /// Balanced stack of active `(list_hwnd, hdc, painted_items)` frames so nested/reentrant paints never clobber outer frames.
    static PAINTED_FRAMES: RefCell<Vec<(isize, isize, Vec<usize>)>> = const { RefCell::new(Vec::new()) };
    #[cfg(test)]
    static TEST_OVERLAY_STATS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

#[cfg(test)]
pub(crate) fn record_test_overlay_pass(items: usize) {
    let (passes, total) = TEST_OVERLAY_STATS.get();
    TEST_OVERLAY_STATS.set((passes + 1, total + items));
}

#[cfg(test)]
pub(crate) fn take_test_overlay_stats() -> (usize, usize) {
    TEST_OVERLAY_STATS.replace((0, 0))
}

/// True when `r` has positive width and height.
#[inline]
pub(crate) fn non_empty_rect(r: RECT) -> bool { r.right > r.left && r.bottom > r.top }

/// True when two rectangles overlap with non-zero area.
#[inline]
pub(crate) fn rects_intersect(a: RECT, b: RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

/// Pure predicate for a whole-list custom-draw surface notification (rejects empty-rect layout/measurement passes
/// and per-item/per-group sub-notifications that arrive outside the final double-buffered frame).
#[inline]
pub(crate) fn list_surface_rect(item_type: u32, r: RECT) -> bool {
    item_type == LVCDI_ITEMSLIST && non_empty_rect(r)
}

/// True when `cd` is a genuine whole-list paint pass (`LVCDI_ITEMSLIST` with a non-empty paint rectangle).
#[inline]
pub(crate) fn list_surface(cd: &NMLVCUSTOMDRAW) -> bool {
    list_surface_rect(cd.dwItemType, cd.nmcd.rc)
}

/// Scoped per-HWND layout guard: suppresses custom-draw overlays & group headings while the list's view mode,
/// image lists, spacing, groups, or rows are being mutated.
pub(crate) struct LayoutGuard(isize);

impl Drop for LayoutGuard {
    fn drop(&mut self) {
        if self.0 == 0 { return; }
        LAYOUT_DEPTH.with_borrow_mut(|m| {
            if let Some(d) = m.get_mut(&self.0) {
                *d = d.saturating_sub(1);
                if *d == 0 { m.remove(&self.0); }
            }
        });
    }
}

pub(crate) fn layout_guard(list: HWND) -> LayoutGuard {
    let key = list as isize;
    if key != 0 {
        LAYOUT_DEPTH.with_borrow_mut(|m| *m.entry(key).or_insert(0) += 1);
    }
    LayoutGuard(key)
}

#[inline]
pub(crate) fn in_layout(list: HWND) -> bool {
    let key = list as isize;
    key != 0 && LAYOUT_DEPTH.with_borrow(|m| m.get(&key).copied().unwrap_or(0) > 0)
}

/// Reentrancy guard preventing nested `NM_CUSTOMDRAW` callbacks triggered by item queries from recursing into overlays.
pub(crate) struct OverlayPaintGuard;

impl Drop for OverlayPaintGuard {
    fn drop(&mut self) { OVERLAY_ACTIVE.set(false); }
}

pub(crate) fn try_enter_overlay_paint() -> Option<OverlayPaintGuard> {
    if OVERLAY_ACTIVE.replace(true) { None } else { Some(OverlayPaintGuard) }
}

/// Pushes a balanced painted-item frame for `(list, dc)` during a valid `CDDS_PREPAINT`.
/// Always pushes a fresh frame (never overwrites top) so even same-DC reentrant paints stay balanced.
pub(crate) fn begin_paint_frame(list: HWND, dc: HDC) {
    let key = (list as isize, dc as isize);
    PAINTED_FRAMES.with_borrow_mut(|stack| {
        if stack.len() >= 16 { stack.remove(0); }
        stack.push((key.0, key.1, Vec::with_capacity(64)));
    });
}

/// Records `item` as painted during the active `CDDS_PREPAINT`..`CDDS_POSTPAINT` frame of `(list, dc)`.
pub(crate) fn record_painted_item(list: HWND, dc: HDC, item: usize) {
    let key = (list as isize, dc as isize);
    PAINTED_FRAMES.with_borrow_mut(|stack| {
        if let Some(frame) = stack.iter_mut().rev().find(|f| (f.0, f.1) == key) {
            frame.2.push(item);
        }
    });
}

/// Consumes and deduplicates the item indices painted in the matching `(list, dc)` frame without disturbing outer frames.
pub(crate) fn take_painted_items(list: HWND, dc: HDC) -> Vec<usize> {
    let key = (list as isize, dc as isize);
    let mut items = PAINTED_FRAMES.with_borrow_mut(|stack| {
        stack.iter().rposition(|f| (f.0, f.1) == key).map_or_else(Vec::new, |idx| stack.remove(idx).2)
    });
    if items.len() > 1 {
        items.sort_unstable();
        items.dedup();
    }
    items
}

/// Dirty clip rectangle of `dc` intersected with `cr`.
pub(crate) unsafe fn clip_rect(dc: HDC, cr: RECT) -> RECT {
    let mut cb: RECT = std::mem::zeroed();
    if GetClipBox(dc, &mut cb) != 0 && non_empty_rect(cb) {
        rc(cb.left.max(cr.left), cb.top.max(cr.top), cb.right.min(cr.right), cb.bottom.min(cr.bottom))
    } else {
        cr
    }
}

/// The square of item `i`'s picture in the icon views, while a part of it shows inside `cr`.
/// The grouped view puts transparent rows above it.
pub(crate) unsafe fn picture(list: HWND, i: usize, cr: RECT) -> Option<RECT> {
    let mut r = RECT { left: LVIR_ICON as i32, ..std::mem::zeroed() };
    if SendMessageW(list, LVM_GETITEMRECT, i, &mut r as *mut _ as isize) == 0 { return None; }
    if r.bottom <= cr.top || r.right <= cr.left || r.top >= cr.bottom || r.left >= cr.right { return None; }
    if r.bottom - r.top > r.right - r.left + 2 { r.top = r.bottom - (r.right - r.left); }
    Some(r)
}

/// Where a details row's icon starts, from the row's left edge: after the color-label lane and optional check box.
pub(crate) fn icon_x() -> i32 { sc(if checks::on() { 48 } else { 26 }) }

/// Horizontal centre of the folder color-label dot in Details view (strictly to the left of `checks::row_box`).
pub(crate) fn row_label_cx(row_left: i32) -> i32 { row_left + sc(16) }

/// Top-right colour-label dot rectangle inside an icon square `icon` of side `px`.
/// Stays in the top-right quadrant so it never overlaps top-left check boxes, bottom-left link arrows, or bottom-right type badges.
pub(crate) fn label_dot_rect(icon: RECT, px: i32) -> RECT {
    let d = if px >= sc(160) {
        sc(20)
    } else if px >= sc(72) {
        sc(14)
    } else if px >= sc(36) {
        sc(10)
    } else {
        sc(6)
    }
    .min((px / 2).max(2));
    let inset_x = if px >= sc(36) { (px / 18).max(sc(1)) } else { 0 };
    let inset_y = if px >= sc(36) { (px / 10).max(sc(1)) } else { 0 };
    let right = (icon.right - inset_x).min(icon.right);
    let left = (right - d).max(icon.left + px / 2);
    let top = (icon.top + inset_y).min(icon.top + (px / 2 - d).max(0));
    let bottom = (top + d).min(icon.top + px / 2);
    rc(left, top, right.max(left + 1), bottom.max(top + 1))
}

/// Draws folder colour-label dots in the top-right corner of painted icon-view folders intersecting `clip`.
pub(crate) unsafe fn draw_label_dots_for(list: HWND, dc: HDC, cr: RECT, clip: RECT, items: &[usize]) {
    if items.is_empty() || !non_empty_rect(clip) { return; }
    for &i in items {
        let color = ST.with(|c| {
            let st = c.try_borrow().ok()?;
            if this_pc(&st.dir) && !searching() { return None; }
            let r = st.rows.get(i)?;
            if !r.dir || r.hdr { return None; }
            let path = crate::exact::row_path(&st.dir, &r.name);
            labels::color(&path)
        });
        let Some(col) = color else { continue };
        let Some(r) = picture(list, i, cr) else { continue };
        if !rects_intersect(r, clip) { continue; }
        let px = (r.right - r.left).min(r.bottom - r.top);
        if px <= 0 { continue; }
        let dot = label_dot_rect(r, px);
        let d = (dot.right - dot.left).min(dot.bottom - dot.top);
        let ring = if px >= sc(72) { sc(2).max(2) } else { 1 };
        let outer = rc(dot.left - ring, dot.top - ring, dot.right + ring, dot.bottom + ring);
        fill(dc, outer, listbg(), d + ring * 2);
        fill(dc, dot, col, d);
    }
}

/// Draws `draw_fn` at ~45% alpha over `dc`'s existing pixels inside `(x, y, px, px)` (matches `draw_dimmed` for cut files).
unsafe fn draw_overlay_dimmed(dc: HDC, x: i32, y: i32, px: i32, draw_fn: impl FnOnce(HDC)) {
    let (mdc, bmp) = (CreateCompatibleDC(dc), CreateCompatibleBitmap(dc, px, px));
    if mdc.is_null() || bmp.is_null() {
        if !bmp.is_null() { DeleteObject(bmp); }
        if !mdc.is_null() { DeleteDC(mdc); }
        return;
    }
    let old = SelectObject(mdc, bmp);
    BitBlt(mdc, 0, 0, px, px, dc, x, y, SRCCOPY);
    draw_fn(mdc);
    let bf = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 115, AlphaFormat: 0 };
    AlphaBlend(dc, x, y, px, px, mdc, 0, 0, px, px, bf);
    SelectObject(mdc, old);
    DeleteObject(bmp);
    DeleteDC(mdc);
}

/// Draws bottom-left item overlays (Google Drive streaming/offline badges and .lnk/.url shortcut arrows)
/// over the painted rows `items` that intersect `clip`.
pub(crate) unsafe fn draw_link_arrows_for(list: HWND, dc: HDC, cr: RECT, clip: RECT, details: bool, items: &[usize]) {
    if items.is_empty() || !non_empty_rect(clip) { return; }
    let (mut iw, mut ih) = (0, 0);
    if details {
        let himl = SendMessageW(list, LVM_GETIMAGELIST, LVSIL_SMALL as usize, 0);
        if himl != 0 { ImageList_GetIconSize(himl as _, &mut iw, &mut ih); }
        if iw <= 0 || ih <= 0 { return; }
    }
    let hwnd = GetParent(list);
    let (dir_opt, is_search) = ST.with(|c| {
        c.try_borrow().ok().map_or((None, false), |st| {
            let skip = this_pc(&st.dir) && !searching();
            ((!skip).then(|| st.dir.clone()), searching())
        })
    });
    let Some(dir) = dir_opt else { return };
    let dir_is_gdrive = !desk() && (is_search || crate::gdrive::is_gdrive_path(&dir));
    let any_clip = clipcue::any();
    let spacing = compact::cur();
    for &i in items {
        let info = ST.with(|c| c.try_borrow().ok().and_then(|st| {
            let r = st.rows.get(i)?;
            if r.hdr { return None; }
            let link = crate::desk_arrow::is_shortcut_name(&r.name);
            let junction = !link && r.dir && crate::junction::is_junction_row(Some(&st.dir), &r.name, r.time);
            let need_path = dir_is_gdrive || ((link || junction) && any_clip);
            let path = need_path.then(|| crate::exact::row_path(&st.dir, &r.name));
            if !link && !junction && !dir_is_gdrive { return None; }
            let cut = any_clip && path.as_deref().is_some_and(|p| clipcue::state(p) == clipcue::CUT);
            let gdrive_req = dir_is_gdrive.then(|| (path.unwrap(), r.dir));
            Some((link, junction, cut, gdrive_req))
        }));
        let Some((link, junction, cut, gdrive_req)) = info else { continue };
        let gd_state = match gdrive_req {
            Some((path, is_dir)) if !is_search || crate::gdrive::is_gdrive_path(&path) => {
                crate::gdrive::state_soon(hwnd, &dir, i, &path, is_dir)
            }
            _ => crate::gdrive::GDriveState::Unknown,
        };
        let has_gd = gd_state.has_badge();
        if !has_gd && !link && !junction { continue; }
        let paint_at = |ox: i32, oy: i32, px: i32| {
            if cut {
                draw_overlay_dimmed(dc, ox, oy, px, |mdc| {
                    if has_gd {
                        crate::gdrive::icons::draw_overlay(mdc, 0, 0, px, gd_state);
                    } else if junction {
                        crate::desk_arrow::draw_junction_overlay(mdc, 0, 0, px);
                    } else {
                        crate::desk_arrow::draw_overlay(mdc, 0, 0, px);
                    }
                });
            } else if has_gd {
                crate::gdrive::icons::draw_overlay(dc, ox, oy, px, gd_state);
            } else if junction {
                crate::desk_arrow::draw_junction_overlay(dc, ox, oy, px);
            } else {
                crate::desk_arrow::draw_overlay(dc, ox, oy, px);
            }
        };
        if details {
            let mut r = RECT { left: LVIR_BOUNDS as i32, ..std::mem::zeroed() };
            if SendMessageW(list, LVM_GETITEMRECT, i, &mut r as *mut _ as isize) != 0 && rects_intersect(r, clip) {
                let (pt, pb) = (r.top + sc(spacing.card_top), r.bottom - sc(spacing.card_bottom));
                let px = iw.min(ih);
                paint_at(r.left + icon_x(), (pt + pb - ih) / 2 + (ih - px), px);
            }
        } else if let Some(r) = picture(list, i, cr) && rects_intersect(r, clip) {
            let px = (r.right - r.left).min(r.bottom - r.top);
            if px > 0 { paint_at(r.left, r.top, px); }
        }
    }
}

/// True when the native `SysListView32` theme (`DarkMode_Explorer` on dark themes or custom dark backgrounds)
/// renders `LISS_SELECTEDNOTFOCUS` darker than / indistinguishable from `base` and needs explicit unfocused selection chrome.
pub(crate) fn needs_unfocused_sel_paint(light_style: bool, base: u32) -> bool {
    if !light_style {
        return true;
    }
    let r = base & 0xFF;
    let g = (base >> 8) & 0xFF;
    let b = (base >> 16) & 0xFF;
    (r * 299 + g * 587 + b * 114) / 1000 < 128
}

/// Fill and border colors for an unfocused selected item in dark-themed icon/thumbnail/list views.
/// Slightly brighter than final target to compensate for `DarkMode_Explorer`'s subtle dark `LISS_SELECTEDNOTFOCUS` wash.
pub(crate) fn unfocused_sel_colors(base: u32, text: u32, accent: u32) -> (u32, u32) {
    let fill_c = mix(mix(base, text, 0.21), accent, 0.12);
    let border_c = mix(mix(base, text, 0.38), accent, 0.24);
    (fill_c, border_c)
}

/// Visual selection box for item `i` in icon/thumbnail/small-icon/list views.
/// Trims `GROUP_HEAD_PAD` transparent top padding on grouped large icons so the highlight hugs the thumbnail and label.
pub(crate) unsafe fn icon_item_sel_rect(list: HWND, i: usize) -> Option<RECT> {
    let mut r = RECT { left: LVIR_BOUNDS as i32, ..std::mem::zeroed() };
    if SendMessageW(list, LVM_GETITEMRECT, i, &mut r as *mut _ as isize) == 0 || !non_empty_rect(r) {
        return None;
    }
    if SendMessageW(list, LVM_GETVIEW, 0, 0) as u32 == LV_VIEW_ICON {
        let mut ir = RECT { left: LVIR_ICON as i32, ..std::mem::zeroed() };
        if SendMessageW(list, LVM_GETITEMRECT, i, &mut ir as *mut _ as isize) != 0 {
            let extra = (ir.bottom - ir.top) - (ir.right - ir.left);
            if extra > 2 {
                r.top = (r.top + extra).min(r.bottom.saturating_sub(1));
            }
        }
    }
    non_empty_rect(r).then_some(r)
}

#[inline]
unsafe fn is_unfocused_selected_item(list: HWND, i: usize) -> bool {
    !desk()
        && GetFocus() != list
        && needs_unfocused_sel_paint(winrust_common::style::style().light(), listbg())
        && (SendMessageW(list, LVM_GETITEMSTATE, i, (LVIS_SELECTED | LVIS_DROPHILITED) as isize) as u32
            & (LVIS_SELECTED | LVIS_DROPHILITED)) != 0
}

/// Paints the unfocused selection card fill underneath `SysListView32`'s icon and text during `CDDS_ITEMPREPAINT`.
pub(crate) unsafe fn paint_unfocused_sel_bg(cd: &NMLVCUSTOMDRAW) {
    let list = cd.nmcd.hdr.hwndFrom;
    let i = cd.nmcd.dwItemSpec;
    if !is_unfocused_selected_item(list, i) { return; }
    let Some(r) = icon_item_sel_rect(list, i) else { return };
    let (fill_c, _) = unfocused_sel_colors(listbg(), pal().text, pal().accent);
    fill(cd.nmcd.hdc, r, fill_c, sc(6));
}

/// Draws a crisp 1 px rounded outline around every painted unfocused selected item during `CDDS_POSTPAINT`,
/// replacing `DarkMode_Explorer`'s near-black `LISS_SELECTEDNOTFOCUS` edge without tinting thumbnails or text.
pub(crate) unsafe fn draw_unfocused_sel_borders_for(list: HWND, dc: HDC, clip: RECT, items: &[usize]) {
    if desk() || items.is_empty() || !non_empty_rect(clip) || GetFocus() == list { return; }
    let base = listbg();
    if !needs_unfocused_sel_paint(winrust_common::style::style().light(), base) { return; }
    let (_, border_c) = unfocused_sel_colors(base, pal().text, pal().accent);
    let rad = sc(6);
    for &i in items {
        let state = SendMessageW(list, LVM_GETITEMSTATE, i, (LVIS_SELECTED | LVIS_DROPHILITED) as isize) as u32;
        if state & (LVIS_SELECTED | LVIS_DROPHILITED) == 0 { continue; }
        let Some(r) = icon_item_sel_rect(list, i) else { continue };
        if !rects_intersect(r, clip) { continue; }
        stroke_rounded_rect(dc, r, border_c, rad);
    }
}

/// Custom-draw handler for the ungrouped icon/thumbnail/list view: ignores layout/measurement notifications and
/// active transitions, collects genuinely painted items, and paints overlays once on completed surface POSTPAINT.
pub(crate) unsafe fn icon_list_draw(cd: &NMLVCUSTOMDRAW) -> LRESULT {
    let list = cd.nmcd.hdr.hwndFrom;
    if in_layout(list) { return CDRF_DODEFAULT as isize; }
    match cd.nmcd.dwDrawStage {
        CDDS_PREPAINT => {
            if !list_surface(cd) { return CDRF_DODEFAULT as isize; }
            begin_paint_frame(list, cd.nmcd.hdc);
            (CDRF_NOTIFYITEMDRAW | CDRF_NOTIFYPOSTPAINT) as isize
        }
        CDDS_ITEMPREPAINT => {
            if cd.dwItemType == LVCDI_ITEM {
                record_painted_item(list, cd.nmcd.hdc, cd.nmcd.dwItemSpec);
                paint_unfocused_sel_bg(cd);
            }
            CDRF_DODEFAULT as isize
        }
        CDDS_POSTPAINT => {
            if !list_surface(cd) { return CDRF_DODEFAULT as isize; }
            let items = take_painted_items(list, cd.nmcd.hdc);
            let Some(_guard) = try_enter_overlay_paint() else { return CDRF_DODEFAULT as isize };
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(list, &mut cr);
            let clip = clip_rect(cd.nmcd.hdc, cr);
            #[cfg(test)]
            record_test_overlay_pass(items.len());
            draw_unfocused_sel_borders_for(list, cd.nmcd.hdc, clip, &items);
            draw_link_arrows_for(list, cd.nmcd.hdc, cr, clip, false, &items);
            if !desk() && type_badges::on() { type_badges::draw_for(list, cd.nmcd.hdc, cr, clip, &items); }
            if !desk() { draw_label_dots_for(list, cd.nmcd.hdc, cr, clip, &items); }
            if !desk() && crate::marks::on() { crate::marks::draw_icon_for_items(list, cd.nmcd.hdc, cr, clip, &items); }
            checks::draw_for(list, cd.nmcd.hdc, cr, clip, &items);
            if !desk() && SendMessageW(list, LVM_GETITEMCOUNT, 0, 0) == 0 && crate::listing::loading() {
                super::paint_loading_empty(cd.nmcd.hdc, cr);
            }
            if let Some(mr) = marquee_rect_for(list) { draw_marquee(cd.nmcd.hdc, cr, mr); }
            CDRF_DODEFAULT as isize
        }
        _ => CDRF_DODEFAULT as isize,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_surface_accepts_only_nonempty_itemslist_notifications() {
        let full = rc(0, 0, 800, 600);
        let empty = rc(0, 0, 0, 0);
        assert!(list_surface_rect(LVCDI_ITEMSLIST, full));
        assert!(!list_surface_rect(LVCDI_ITEMSLIST, empty));
        assert!(!list_surface_rect(LVCDI_ITEMSLIST, rc(10, 10, 10, 50)));
        assert!(!list_surface_rect(LVCDI_ITEM, full));
        assert!(!list_surface_rect(LVCDI_ITEM, empty));
        assert!(!list_surface_rect(LVCDI_GROUP, full));
    }

    #[test]
    fn layout_guard_nests_per_hwnd_and_overlay_guard_blocks_reentrancy() {
        let a = 0x1001 as HWND;
        let b = 0x1002 as HWND;
        assert!(!in_layout(a) && !in_layout(b));
        {
            let _g1 = layout_guard(a);
            assert!(in_layout(a) && !in_layout(b));
            {
                let _g2 = layout_guard(a);
                let _gb = layout_guard(b);
                assert!(in_layout(a) && in_layout(b));
            }
            assert!(in_layout(a) && !in_layout(b));
        }
        assert!(!in_layout(a) && !in_layout(b));

        let og = try_enter_overlay_paint().expect("outer overlay pass enters");
        assert!(try_enter_overlay_paint().is_none(), "nested overlay pass is blocked");
        drop(og);
        assert!(try_enter_overlay_paint().is_some(), "re-enters cleanly after drop");
    }

    #[test]
    fn painted_frames_stay_balanced_across_nested_reentrant_paints() {
        let a = 0x2001 as HWND;
        let b = 0x2002 as HWND;
        let dc1 = 0x3001 as HDC;
        let dc2 = 0x3002 as HDC;
        begin_paint_frame(a, dc1);
        record_painted_item(a, dc1, 5);
        // Nested paint on a different DC must not clobber the outer frame.
        begin_paint_frame(a, dc2);
        record_painted_item(a, dc2, 99);
        record_painted_item(b, dc2, 77);
        assert_eq!(take_painted_items(a, dc2), [99]);
        // Nested paint on the EXACT SAME (HWND, HDC) must ALSO stay balanced without clearing the outer frame!
        begin_paint_frame(a, dc1);
        record_painted_item(a, dc1, 42);
        assert_eq!(take_painted_items(a, dc1), [42]);
        record_painted_item(a, dc1, 2);
        record_painted_item(a, dc1, 5);
        assert!(take_painted_items(b, dc1).is_empty());
        assert_eq!(take_painted_items(a, dc1), [2, 5]);
        assert!(take_painted_items(a, dc1).is_empty());
    }

    #[test]
    fn label_dot_fits_top_right_without_overlapping_checks_arrows_or_type_badges() {
        set_dpi(96);
        let overlap = |a: RECT, b: RECT| rects_intersect(a, b);
        for px in [viewmode::SMALL, 48, 96, 256] {
            let icon = rc(10, 20, 10 + px, 20 + px);
            let dot = label_dot_rect(icon, px);
            assert!(dot.right > dot.left && dot.bottom > dot.top, "non-empty for {px}");
            assert!(dot.left >= icon.left + px / 2 && dot.right <= icon.right, "right half for {px}");
            assert!(dot.top >= icon.top && dot.bottom <= icon.top + px / 2, "top half for {px}");
            let arrow = rc(icon.left, icon.top + px / 2, icon.left + px / 2, icon.bottom);
            assert!(!overlap(dot, arrow), "no overlap with link arrow for {px}");
            if px >= 48 {
                let check = rc(icon.left + sc(GRID_CARD_X), icon.top + sc(GRID_CARD_TOP), icon.left + sc(GRID_CARD_X) + sc(16), icon.top + sc(GRID_CARD_TOP) + sc(16));
                assert!(!overlap(dot, check), "no overlap with check box for {px}");
            }
        }
        // Details view lane: selection bar (6..9) < color dot (12..20) < check box (24..40) < icon (48..64)
        let pill = rc(sc(CARD_X), 0, sc(400), sc(30));
        let cx = row_label_cx(0);
        let dot = rc(cx - sc(4), sc(11), cx + sc(4), sc(19));
        let sel_bar = rc(pill.left, sc(8), pill.left + sc(3), sc(22));
        let check = checks::row_box(0, pill);
        assert!(sel_bar.right < dot.left && dot.right < check.left);
        checks::set(true);
        assert!(check.right < icon_x());
        checks::set(false);
        assert!(dot.right < icon_x());
    }

    #[test]
    fn unfocused_sel_helpers_detect_dark_surfaces_and_brighten_colors() {
        assert!(needs_unfocused_sel_paint(false, 0x0019_1919));
        assert!(needs_unfocused_sel_paint(true, 0x0019_1919), "custom dark bg on light style");
        assert!(!needs_unfocused_sel_paint(true, 0x00FF_FFFF));
        let base = 0x0019_1919;
        let (fill_c, border_c) = unfocused_sel_colors(base, 0x00FF_FFFF, 0x00FF_CD60);
        let luma = |c: u32| ((c & 0xFF) * 299 + ((c >> 8) & 0xFF) * 587 + ((c >> 16) & 0xFF) * 114) / 1000;
        assert!(luma(fill_c) > luma(base) + 30, "fill must stand out clearly above dark bg: {fill_c:#08x}");
        assert!(luma(border_c) > luma(fill_c) + 20, "border must stand out clearly above fill: {border_c:#08x}");
    }

    #[test]
    fn unfocused_multi_selection_is_visibly_painted_in_dark_icon_and_list_views() {
        use windows_sys::Win32::UI::Controls::{
            ICC_LISTVIEW_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx,
            LVCF_WIDTH, LVCOLUMNW, LVIF_TEXT, LVITEMW, LVM_INSERTCOLUMNW, LVM_INSERTITEMW,
            LVM_SETIMAGELIST, LVM_SETVIEW, LV_VIEW_ICON, LV_VIEW_LIST, LV_VIEW_SMALLICON,
            LVSIL_NORMAL, LVSIL_SMALL, LVS_ICON, LVS_SHOWSELALWAYS,
        };
        unsafe extern "system" fn host_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
            if m == WM_NOTIFY {
                let nm = &*(lp as *const NMHDR);
                if nm.code == NM_CUSTOMDRAW {
                    return icon_list_draw(&*(lp as *const NMLVCUSTOMDRAW));
                }
            }
            DefWindowProcW(h, m, wp, lp)
        }
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_LISTVIEW_CLASSES,
            });
            init_scale();
            gdiplus_start();
            let inst = GetModuleHandleW(ptr::null());
            let cls = w("RxUnfocusedSelPixelTest");
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(host_proc),
                hInstance: inst,
                lpszClassName: cls.as_ptr(),
                ..std::mem::zeroed()
            });
            let host = CreateWindowExW(
                0, cls.as_ptr(), ptr::null(), WS_OVERLAPPEDWINDOW,
                -2000, -2000, 480, 320, ptr::null_mut(), ptr::null_mut(), inst, ptr::null(),
            );
            assert!(!host.is_null());
            let list = CreateWindowExW(
                0, w("SysListView32").as_ptr(), ptr::null(),
                WS_CHILD | WS_VISIBLE | LVS_ICON | LVS_SHOWSELALWAYS,
                0, 0, 460, 280, host, 1 as _, inst, ptr::null(),
            );
            assert!(!list.is_null());
            assert_ne!(windows_sys::Win32::UI::Input::KeyboardAndMouse::GetFocus(), list);
            SetWindowTheme(list, w("DarkMode_Explorer").as_ptr(), ptr::null());
            let base = listbg();
            SendMessageW(list, LVM_SETBKCOLOR, 0, base as isize);
            SendMessageW(list, LVM_SETTEXTBKCOLOR, 0, base as isize);
            SendMessageW(list, LVM_SETTEXTCOLOR, 0, pal().text as isize);
            let himl_big = ImageList_Create(48, 48, ILC_COLOR32, 3, 1);
            let himl_sm = ImageList_Create(16, 16, ILC_COLOR32, 3, 1);
            SendMessageW(list, LVM_SETIMAGELIST, LVSIL_NORMAL as usize, himl_big as isize);
            SendMessageW(list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, himl_sm as isize);
            let mut col = LVCOLUMNW { mask: LVCF_WIDTH, cx: 140, ..std::mem::zeroed() };
            SendMessageW(list, LVM_INSERTCOLUMNW, 0, &mut col as *mut _ as isize);
            for (idx, name) in ["alpha.png", "beta.png", "gamma.png"].iter().enumerate() {
                let mut wide = w(name);
                let mut it = LVITEMW {
                    mask: LVIF_TEXT,
                    iItem: idx as i32,
                    pszText: wide.as_mut_ptr(),
                    ..std::mem::zeroed()
                };
                SendMessageW(list, LVM_INSERTITEMW, 0, &mut it as *mut _ as isize);
            }
            for &sel_idx in &[0usize, 2usize] {
                let it = LVITEMW { stateMask: LVIS_SELECTED, state: LVIS_SELECTED, ..std::mem::zeroed() };
                SendMessageW(list, LVM_SETITEMSTATE, sel_idx, &it as *const _ as isize);
            }

            let luma_bgra = |p: u32| -> i32 {
                let b = (p & 0xFF) as i32;
                let g = ((p >> 8) & 0xFF) as i32;
                let r = ((p >> 16) & 0xFF) as i32;
                (r * 299 + g * 587 + b * 114) / 1000
            };

            for (label, view) in [("ICON", LV_VIEW_ICON), ("SMALLICON", LV_VIEW_SMALLICON), ("LIST", LV_VIEW_LIST)] {
                SendMessageW(list, LVM_SETVIEW, view as usize, 0);
                let (w_px, h_px) = (460i32, 280i32);
                let dc = CreateCompatibleDC(ptr::null_mut());
                let mut bi: BITMAPINFO = std::mem::zeroed();
                bi.bmiHeader = BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w_px,
                    biHeight: -h_px,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..std::mem::zeroed()
                };
                let mut bits = ptr::null_mut();
                let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
                let old = SelectObject(dc, bmp);
                fill_rect_solid(dc, &rc(0, 0, w_px, h_px), base);
                SendMessageW(list, WM_PRINTCLIENT, dc as usize, (PRF_CLIENT | PRF_ERASEBKGND) as isize);
                let pixels = std::slice::from_raw_parts(bits as *const u32, (w_px * h_px) as usize);

                let sample = |i: usize| {
                    let r = icon_item_sel_rect(list, i).expect("item rect");
                    let px_at = |x: i32, y: i32| pixels[(y.clamp(0, h_px - 1) * w_px + x.clamp(0, w_px - 1)) as usize];
                    let edge = px_at((r.left + r.right) / 2, r.top);
                    let fill_pt = px_at(r.left + 2, r.top + 2);
                    (r, edge, fill_pt)
                };
                let (_r0, e0, f0) = sample(0);
                let (_r1, e1, f1) = sample(1);
                let (_r2, e2, f2) = sample(2);
                if needs_unfocused_sel_paint(winrust_common::style::style().light(), base) {
                    assert!(luma_bgra(e0) > luma_bgra(e1) + 25, "{label}: selected item 0 border must be visibly brighter");
                    assert!(luma_bgra(e2) > luma_bgra(e1) + 25, "{label}: selected item 2 border must be visibly brighter");
                    assert!(luma_bgra(f0) > luma_bgra(f1) + 15, "{label}: selected item 0 fill must be visibly brighter");
                    assert!(luma_bgra(f2) > luma_bgra(f1) + 15, "{label}: selected item 2 fill must be visibly brighter");
                }
                SelectObject(dc, old);
                DeleteObject(bmp);
                DeleteDC(dc);
            }
            DestroyWindow(host);
            ImageList_Destroy(himl_big);
            ImageList_Destroy(himl_sm);
        }
    }
}
