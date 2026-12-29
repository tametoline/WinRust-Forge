//! rust-explorer: custom-draw guards, painted-item tracking, and item overlays (shortcut arrows & check boxes, #2759).
#![allow(unsafe_op_in_unsafe_fn)]
use super::*;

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
            if cd.dwItemType == LVCDI_ITEM { record_painted_item(list, cd.nmcd.hdc, cd.nmcd.dwItemSpec); }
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
}
