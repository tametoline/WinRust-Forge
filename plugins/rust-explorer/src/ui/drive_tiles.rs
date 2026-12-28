//! This PC in the icon views: a drive is a tile with its icon, name, usage bar and free space, and Favorites sit below
//! in their own section as matching folder tiles (icon, color label, name, path), in every size Ctrl+wheel steps through.
//! The list view knows each tile as one big (empty) picture plus the label's line, so its own hit test, keyboard, group
//! headings, and scrolling work on whole tiles; the tile itself is painted here.
#![allow(unsafe_op_in_unsafe_fn)]
use super::*;
use windows_sys::Win32::{Graphics::GdiPlus::*, UI::Input::KeyboardAndMouse::GetFocus};

const PAD: i32 = 10; // from the card's edge to what is on it, and between the icon and the text
const TEXT_W: i32 = 200; // the text and the bar are never narrower
const TITLE_H: i32 = 20;
const BAR_H: i32 = 8;
const NOTE_H: i32 = 18;
const BAR_GAP: i32 = 3; // above and below the bar
const TEXT_H: i32 = TITLE_H + BAR_GAP + BAR_H + BAR_GAP + NOTE_H;

/// The size of a tile with its margins, in logical pixels, and whether the text stands beside the icon or under it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Tile { pub(crate) w: i32, pub(crate) h: i32, pub(crate) icon: i32, pub(crate) beside: bool }

/// The tile for a picture size of the icon views (one of THUMB_SIZES).
pub(crate) fn tile(icon: i32) -> Tile {
    let beside = icon <= 96;
    let (w, h) = if beside { (icon + PAD + TEXT_W, icon.max(TEXT_H)) } else { (icon.max(TEXT_W), icon + PAD + TEXT_H) };
    Tile { w: w + 2 * (PAD + GRID_CARD_X), h: h + 2 * PAD + GRID_CARD_TOP + GRID_CARD_BOTTOM, icon, beside }
}

// Per-list empty image lists that give This PC tiles their cell size (keyed by `list as isize` so dual-pane never clobbers the other pane).
thread_local! { static IMAGES: RefCell<HashMap<isize, isize>> = RefCell::new(HashMap::new()); }

/// `list` shows This PC as tiles now.
pub(crate) fn on(list: HWND) -> bool {
    ST.with(|c| c.try_borrow().is_ok_and(|s| s.thumbs && s.list == list && this_pc(&s.dir))) && !searching()
}

/// Gives `list` cells of the current tile size.
pub(crate) unsafe fn lay_out(list: HWND, line_h: i32) {
    let t = tile(view_size());
    let (cw, ch) = (sc(t.w), sc(t.h));
    let new = ImageList_Create(cw, (ch - line_h).max(1), ILC_COLOR32, 1, 1) as isize;
    if new == 0 { return; }
    put(list, LVM_SETIMAGELIST, LVSIL_NORMAL as usize, new);
    let old_il = IMAGES.with_borrow_mut(|m| m.insert(list as isize, new)).unwrap_or(0);
    if old_il != 0 {
        ImageList_Destroy(old_il as _);
    }
    let gap = compact::cur();
    put(list, LVM_SETICONSPACING, 0, (((ch + sc(gap.grid_gap_y)) as isize) << 16) | (cw + sc(gap.grid_gap_x)) as isize);
}

/// `list` shows something else again: it gets its own normal image list (`ghiml` or `himl`) back without touching the other dual pane.
pub(crate) unsafe fn leave(list: HWND) {
    if list.is_null() { return; }
    let Some(il) = IMAGES.with_borrow_mut(|m| m.remove(&(list as isize))) else { return };
    if il == 0 { return; }
    if put(list, LVM_GETIMAGELIST, LVSIL_NORMAL as usize, 0) == il {
        let restore = ST.with_borrow(|s| {
            if s.glist == list {
                Some(s.ghiml)
            } else if s.main_list == list {
                Some(s.himl)
            } else {
                None
            }
        })
        .or_else(|| crate::dual::image_list_for_hwnd(list))
        .unwrap_or(0);
        put(list, LVM_SETIMAGELIST, LVSIL_NORMAL as usize, restore);
    }
    ImageList_Destroy(il as _);
}

/// The usage bar of a drive like Windows' "This PC": accent, red once the drive is more than 90 % full.
pub(crate) unsafe fn usage_bar(dc: HDC, bar: RECT, back: u32, (free, total): (u64, u64)) {
    let (h, used) = (bar.bottom - bar.top, 1.0 - free as f32 / total as f32);
    fill(dc, bar, mix(back, pal().text, 0.12), h);
    let w = ((bar.right - bar.left) as f32 * used) as i32;
    fill(dc, rc(bar.left, bar.top, bar.left + w.max(h), bar.bottom), if used > 0.9 { winrust_common::style::BAD } else { pal().accent }, h);
}

/// "56 GB free of 238 GB"
pub(crate) fn free_text((free, total): (u64, u64)) -> String {
    let gb = |b: u64| b as f64 / 1_073_741_824.0;
    // whole gigabytes would read "0 GB", or a number of four digits
    if free < 1 << 30 || !(10 << 30..1 << 40).contains(&total) {
        tf!("{} свободно из {}", "{} free of {}", ar: "{} حرة من {}", ja: "{} 空き / {}", pt: "{} livres de {}", zh: "{} 可用，共 {}", es: "{} libres de {}", de: "{} frei von {}", fr: "{} libres sur {}", tr: "{} boş / {}", tw: "可用 {}，共 {}", uk: "{} вільно з {}", pl: "{} wolne z {}", size_text(free), size_text(total))
    } else {
        tf!("Свободно {} ГБ из {} ГБ", "{} GB free of {} GB", ar: "{} GB حرة من {} GB", ja: "空き {} GB / {} GB", pt: "{} GB livres de {} GB", zh: "可用 {} GB，共 {} GB", es: "{} GB libres de {} GB", de: "{} GB frei von {} GB", fr: "{} Go libres sur {} Go", tr: "{} GB boş / {} GB", tw: "可用 {} GB，共 {} GB", uk: "Вільно {} ГБ із {} ГБ", pl: "{} GB wolne z {} GB", format!("{:.0}", gb(free)), format!("{:.0}", gb(total)))
    }
}

/// NM_CUSTOMDRAW of an ungrouped list while it shows tiles.
pub(crate) unsafe fn draw(cd: &NMLVCUSTOMDRAW) -> LRESULT {
    let (dc, list) = (cd.nmcd.hdc, cd.nmcd.hdr.hwndFrom);
    match cd.nmcd.dwDrawStage {
        CDDS_PREPAINT => (CDRF_NOTIFYITEMDRAW | CDRF_NOTIFYPOSTPAINT) as isize,
        CDDS_POSTPAINT => {
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(list, &mut cr);
            if let Some(mr) = marquee_rect_for(list) { draw_marquee(dc, cr, mr); }
            CDRF_DODEFAULT as isize
        }
        CDDS_ITEMPREPAINT => draw_item(cd),
        _ => CDRF_DODEFAULT as isize,
    }
}

/// Paints a single This PC tile item (either a drive or a favorite folder) during `CDDS_ITEMPREPAINT`.
pub(crate) unsafe fn draw_item(cd: &NMLVCUSTOMDRAW) -> LRESULT {
    let (dc, list, i) = (cd.nmcd.hdc, cd.nmcd.hdr.hwndFrom, cd.nmcd.dwItemSpec);
    let row = ST.with(|c| {
        c.try_borrow().ok().and_then(|s| {
            let r = s.rows.get(i)?;
            let is_fav = is_pc_favorite(r);
            let fetch = (is_fav && r.icon < 0).then(|| (s.dir.clone(), r.name.clone()));
            Some((r.name.clone(), r.icon, is_fav, fetch))
        })
    });
    let Some((name, mut icon, is_fav, fetch)) = row else { return CDRF_DODEFAULT as isize };
    if let Some((dir, fname)) = fetch {
        icon = icon_soon(GetParent(list), &dir, i, &fname, true);
    }
    let t = tile(view_size());
    let mut r = RECT { left: LVIR_ICON as i32, ..std::mem::zeroed() };
    SendMessageW(list, LVM_GETITEMRECT, i, &mut r as *mut _ as isize);
    let mid = (r.left + r.right) / 2;
    let cell = rc(mid - sc(t.w) / 2, r.top, mid - sc(t.w) / 2 + sc(t.w), r.top + sc(t.h));
    fill_rect_solid(dc, &cell, listbg());
    let sel = SendMessageW(list, LVM_GETITEMSTATE, i, (LVIS_SELECTED | LVIS_DROPHILITED) as isize) != 0; // or a drag is over it
    let back = card_bg(sel, ROWHOT.get() == i as isize, GetFocus() == list);
    if is_fav {
        draw_favorite_tile(dc, grid_card_rect(cell), t, &name, icon, back);
    } else {
        draw_tile(dc, grid_card_rect(cell), t, &name, icon, back);
    }
    CDRF_SKIPDEFAULT as isize
}

unsafe fn draw_tile(dc: HDC, card: RECT, t: Tile, root: &str, icon: i32, back: u32) {
    let Some((title, kind, cap)) = drive_info(root) else { return };
    if back != listbg() { fill(dc, card, back, sc(10)); }
    let (pad, px) = (sc(PAD), sc(t.icon));
    let text_h = sc(if cap.is_some() { TEXT_H } else { TITLE_H + NOTE_H }); // a drive without a known capacity has no bar
    let (ix, iy, left, mut y) = if t.beside {
        let mid = (card.top + card.bottom) / 2;
        (card.left + pad, mid - px / 2, card.left + 2 * pad + px, mid - text_h / 2)
    } else {
        ((card.left + card.right - px) / 2, card.top + pad, card.left + pad, card.top + 2 * pad + px)
    };
    draw_icon(dc, icon, ix, iy, px);
    let (right, align) = (card.right - pad, if t.beside { DT_LEFT } else { DT_CENTER });
    let (f_name, f_note) = list_fonts();
    SetBkMode(dc, TRANSPARENT as i32);
    let old = SelectObject(dc, f_name as HFONT);
    text(dc, &title, rc(left, y, right, y + sc(TITLE_H)), pal().text, align);
    y += sc(TITLE_H);
    if let Some(cap) = cap {
        y += sc(BAR_GAP);
        usage_bar(dc, rc(left, y, right, y + sc(BAR_H)), back, cap);
        y += sc(BAR_H + BAR_GAP);
    }
    SelectObject(dc, f_note as HFONT);
    text(dc, &cap.map_or_else(|| kind.to_string(), free_text), rc(left, y, right, y + sc(NOTE_H)), pal().dim, align);
    SelectObject(dc, old);
}

/// Paints a Favorite folder tile below the drives on This PC: folder icon + color label dot, colored star + name, and full path.
unsafe fn draw_favorite_tile(dc: HDC, card: RECT, t: Tile, path_str: &str, icon: i32, back: u32) {
    if back != listbg() { fill(dc, card, back, sc(10)); }
    let path = Path::new(path_str);
    let title = label(path);
    let label_color = labels::color(path);
    let (pad, px) = (sc(PAD), sc(t.icon));
    let text_h = sc(TITLE_H + BAR_GAP + NOTE_H);
    let (ix, iy, left, mut y) = if t.beside {
        let mid = (card.top + card.bottom) / 2;
        (card.left + pad, mid - px / 2, card.left + 2 * pad + px, mid - text_h / 2)
    } else {
        ((card.left + card.right - px) / 2, card.top + pad, card.left + pad, card.top + 2 * pad + px)
    };
    draw_icon(dc, icon, ix, iy, px);
    if let Some(col) = label_color {
        let rad = (px / 10).clamp(sc(4), sc(7));
        let cx = ix + px - rad / 2;
        let cy = iy + rad / 2;
        fill(dc, rc(cx - rad, cy - rad, cx + rad, cy + rad), col, rad * 2);
    }
    let (right, align) = (card.right - pad, if t.beside { DT_LEFT } else { DT_CENTER });
    let (f_name, f_note) = list_fonts();
    SetBkMode(dc, TRANSPARENT as i32);
    let old = SelectObject(dc, f_name as HFONT);
    let title_left = if let Some(col) = label_color && t.beside {
        let f_star = kept_font(12, 400, winrust_common::style::icon_face()) as HFONT;
        SelectObject(dc, f_star);
        text(dc, FAVORITE_GLYPH, rc(left, y, left + sc(16), y + sc(TITLE_H)), col, DT_LEFT);
        SelectObject(dc, f_name as HFONT);
        left + sc(18)
    } else {
        left
    };
    text(dc, &title, rc(title_left, y, right, y + sc(TITLE_H)), pal().text, align);
    y += sc(TITLE_H + BAR_GAP);
    SelectObject(dc, f_note as HFONT);
    text(dc, path_str, rc(left, y, right, y + sc(NOTE_H)), pal().dim, align | DT_PATH_ELLIPSIS);
    SelectObject(dc, old);
}

/// The system image list's icon `idx` at `px` pixels, from its sharpest source.
unsafe fn draw_icon(dc: HDC, idx: i32, x: i32, y: i32, px: i32) {
    let (bmp, mut g) = (crate::desk_icons::ensure_cached(idx, px), ptr::null_mut());
    if !bmp.is_null() && GdipCreateFromHDC(dc, &mut g) == 0 && !g.is_null() {
        GdipDrawImageRectI(g, bmp as *mut GpImage, x, y, px, px);
        GdipDeleteGraphics(g);
    } else if idx >= 0 {
        ImageList_Draw(small_icons() as _, idx, dc, x, y, ILD_TRANSPARENT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_view_size_has_a_tile_that_holds_its_icon_and_text() {
        for size in THUMB_SIZES {
            let t = tile(size);
            let (w, h) = (t.w - 2 * (PAD + GRID_CARD_X), t.h - 2 * PAD - GRID_CARD_TOP - GRID_CARD_BOTTOM);
            let (need_w, need_h) = if t.beside { (size + PAD + TEXT_W, size.max(TEXT_H)) } else { (size.max(TEXT_W), size + PAD + TEXT_H) };
            assert!(w >= need_w && h >= need_h, "{size}: {t:?}");
        }
    }

    #[test]
    fn a_bigger_view_never_has_a_lower_tile() {
        assert!(THUMB_SIZES.windows(2).all(|s| tile(s[0]).h <= tile(s[1]).h));
        assert!(tile(96).beside && !tile(128).beside);
    }

    #[test]
    fn free_space_is_told_in_whole_gigabytes() {
        assert_eq!(free_text((60 << 30, 238 << 30)), "Свободно 60 ГБ из 238 ГБ");
        assert_eq!(free_text((300 << 30, 2 << 40)), "300.00 GB свободно из 2.00 TB");
    }
}
