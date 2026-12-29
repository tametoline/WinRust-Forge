//! Double-buffered GDI / GDI+ renderer for macOS Finder-style Miller Columns (`RxColumnsWnd`).
#![allow(unsafe_op_in_unsafe_fn)]

use super::*;
use std::mem::size_of;
use windows_sys::Win32::{
    Graphics::Gdi::*,
    UI::Controls::{CLR_NONE, ILD_BLEND50, ILD_TRANSPARENT, ImageList_DrawEx},
};
use winrust_common::style::{icon_face, mix, ui_face};

pub(super) fn hscroll_needed(st: &ColState, cw: i32) -> bool {
    cw > 0 && total_content_w(st) > cw
}

pub(super) fn hscroll_bar_rect(st: &ColState, cw: i32, ch: i32) -> Option<RECT> {
    if !hscroll_needed(st, cw) {
        return None;
    }
    let bh = ui::sc(HSCROLL_H_DIP);
    Some(RECT { left: 0, top: (ch - bh).max(0), right: cw, bottom: ch })
}

pub(super) fn hscroll_thumb_rect(st: &ColState, cw: i32, ch: i32) -> Option<RECT> {
    let bar = hscroll_bar_rect(st, cw, ch)?;
    let total = total_content_w(st).max(1);
    let pad = ui::sc(3);
    let track_l = bar.left + pad;
    let track_w = (bar.right - bar.left - 2 * pad).max(1);
    let thumb_w = ((cw as i64 * track_w as i64) / total as i64)
        .clamp(ui::sc(36) as i64, track_w as i64) as i32;
    let max_scroll = (total - cw).max(1);
    let max_offset = (track_w - thumb_w).max(0);
    let thumb_x = track_l + ((st.scroll_x.clamp(0, max_scroll) as i64 * max_offset as i64) / max_scroll as i64) as i32;
    Some(RECT {
        left: thumb_x,
        top: bar.top + ui::sc(2),
        right: thumb_x + thumb_w,
        bottom: bar.bottom - ui::sc(2),
    })
}

pub(super) fn sort_chip_rect(col_l: i32, col_r: i32, hdr_h: i32) -> RECT {
    let w = (col_r - col_l).max(0);
    let pad_x = ui::sc(6);
    let pad_y = ui::sc(3);
    let chip_w = ui::sc(62).min(((w - 2 * pad_x) / 2).max(ui::sc(42))).max(0);
    let right = (col_r - pad_x).max(col_l);
    let left = (right - chip_w).max(col_l + pad_x);
    RECT {
        left,
        top: pad_y,
        right,
        bottom: (hdr_h - pad_y).max(pad_y),
    }
}

pub(super) fn vscroll_thumb_rect(col: &Column, col_r: i32, top_y: i32, bottom_y: i32) -> Option<RECT> {
    let view_h = (bottom_y - top_y).max(0);
    let rh = row_h_px();
    let content_h = col.rows.len() as i32 * rh + ui::sc(8);
    if view_h <= 0 || content_h <= view_h {
        return None;
    }
    let sw = ui::sc(VSCROLL_W_DIP);
    let pad = ui::sc(3);
    let track_h = (view_h - 2 * pad).max(1);
    let thumb_h = ((view_h as i64 * track_h as i64) / content_h as i64)
        .clamp(ui::sc(26) as i64, track_h as i64) as i32;
    let max_scroll = (content_h - view_h).max(1);
    let max_offset = (track_h - thumb_h).max(0);
    let thumb_y = top_y + pad + ((col.scroll_y.clamp(0, max_scroll) as i64 * max_offset as i64) / max_scroll as i64) as i32;
    Some(RECT {
        left: col_r - sw - ui::sc(2),
        top: thumb_y,
        right: col_r - ui::sc(2),
        bottom: thumb_y + thumb_h,
    })
}

pub(super) fn row_rect_at(col: &Column, col_l: i32, col_r: i32, hdr_h: i32, content_h: i32, rh: i32, ri: usize) -> RECT {
    let has_vscroll = vscroll_thumb_rect(col, col_r, hdr_h, content_h).is_some();
    let right_pad = if has_vscroll { ui::sc(VSCROLL_W_DIP + 6) } else { ui::sc(6) };
    let ry = hdr_h + ui::sc(4) + ri as i32 * rh - col.scroll_y;
    RECT {
        left: col_l + ui::sc(5),
        top: ry + ui::sc(1),
        right: col_r - right_pad,
        bottom: ry + rh - ui::sc(1),
    }
}

pub(super) unsafe fn paint(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut cr);
    let (cw, ch) = (cr.right, cr.bottom);
    if cw <= 0 || ch <= 0 {
        EndPaint(hwnd, &ps);
        return;
    }

    let mem = CreateCompatibleDC(hdc);
    let bmp = CreateCompatibleBitmap(hdc, cw, ch);
    let old_bmp = SelectObject(mem, bmp);

    let bg = ui::listbg();
    let p = ui::pal();
    let light = winrust_common::style::style().light();
    ui::fill_rect_solid(mem, &cr, bg);

    let f_text = ui::font(13, 400, ui_face()) as HFONT;
    let f_bold = ui::font(13, 600, ui_face()) as HFONT;
    let f_small = ui::font(12, 400, ui_face()) as HFONT;
    let f_hdr = ui::font(12, 600, ui_face()) as HFONT;
    let f_chip = ui::font(11, 400, ui_face()) as HFONT;
    let f_title = ui::font(14, 600, ui_face()) as HFONT;
    let f_icon = ui::font(11, 400, icon_face()) as HFONT;
    let old_font = SelectObject(mem, f_text);
    SetBkMode(mem, TRANSPARENT as i32);

    CS.with_borrow(|st| {
        let content_h = if hscroll_needed(st, cw) {
            (ch - ui::sc(HSCROLL_H_DIP)).max(0)
        } else {
            ch
        };
        let hdr_h = hdr_h_px().min(content_h);
        let rows_h = (content_h - hdr_h).max(0);
        let rh = row_h_px();
        let divider_c = mix(bg, p.text, if light { 0.14 } else { 0.11 });
        let hdr_line_c = mix(bg, p.text, if light { 0.10 } else { 0.08 });
        let hdr_bg_act = mix(bg, p.text, if light { 0.05 } else { 0.045 });
        let hdr_bg_idle = mix(bg, p.text, if light { 0.02 } else { 0.018 });
        let zebra_c = mix(bg, p.text, if light { 0.03 } else { 0.025 });
        let hover_c = mix(bg, p.text, if light { 0.07 } else { 0.07 });
        let chip_hover_c = mix(bg, p.text, if light { 0.12 } else { 0.12 });
        let trail_c = mix(bg, p.text, if light { 0.12 } else { 0.14 });
        let sel_bg = p.accent;
        let sel_fg = if is_bright(sel_bg) { 0x0014_1414 } else { 0x00FF_FFFF };
        let drop_bg = mix(bg, p.accent, 0.25);
        let zebra_on = ui::zebra::on();
        let icon_px = ui::sc(16);
        let small_il = ui::small_icons();
        let main = st.main;
        let focused = GetFocus() == hwnd;

        let mut x = -st.scroll_x;
        for (ci, col) in st.cols.iter().enumerate() {
            let w = col_w_px(col);
            let col_l = x;
            let col_r = x + w;
            x = col_r;

            if col_r <= 0 || col_l >= cw {
                continue;
            }

            let is_active = ci == st.active_col;

            // 1. Per-column compact mini-header (folder name + sort chip)
            let saved_hdr = SaveDC(mem);
            IntersectClipRect(mem, col_l.max(0), 0, col_r.min(cw), hdr_h);
            let hdr_r = RECT { left: col_l, top: 0, right: col_r, bottom: hdr_h };
            ui::fill_rect_solid(mem, &hdr_r, if is_active { hdr_bg_act } else { hdr_bg_idle });
            if is_active {
                let top_accent = RECT { left: col_l, top: 0, right: col_r, bottom: ui::sc(2).max(2) };
                ui::fill_rect_solid(mem, &top_accent, if focused { p.accent } else { mix(p.accent, divider_c, 0.5) });
            }
            let chip_r = sort_chip_rect(col_l, col_r, hdr_h);
            let chip_hover = st.hover_sort == Some(ci);
            if chip_hover {
                ui::fill(mem, chip_r, chip_hover_c, ui::sc(4));
            }
            SelectObject(mem, f_chip);
            let chip_fg = if chip_hover {
                p.text
            } else if is_active {
                mix(p.dim, p.text, 0.4)
            } else {
                p.dim
            };
            let chip_text = sort_chip_label(col.sort);
            ui::text(mem, &chip_text, chip_r, chip_fg, DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);

            SelectObject(mem, f_hdr);
            let title_r = RECT {
                left: col_l + ui::sc(10),
                top: 0,
                right: (chip_r.left - ui::sc(4)).max(col_l + ui::sc(14)),
                bottom: hdr_h,
            };
            let title_fg = if is_active { p.text } else { mix(p.dim, p.text, 0.35) };
            let title = label(&col.dir);
            ui::text(mem, &title, title_r, title_fg, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);

            let hdr_sep = RECT { left: col_l, top: (hdr_h - 1).max(0), right: col_r, bottom: hdr_h };
            ui::fill_rect_solid(mem, &hdr_sep, hdr_line_c);
            RestoreDC(mem, saved_hdr);

            // 2. Scrollable rows area below header
            let saved_dc = SaveDC(mem);
            IntersectClipRect(mem, col_l.max(0), hdr_h, col_r.min(cw), content_h);

            // Drop highlight over entire column background
            if st.drop_lit == Some(DropLit::Col(ci)) {
                let hr = RECT { left: col_l + 2, top: hdr_h + 2, right: col_r - 2, bottom: content_h - 2 };
                ui::fill(mem, hr, drop_bg, ui::sc(4));
            }

            if col.loading && col.rows.is_empty() {
                SelectObject(mem, f_small);
                let msg = t!(
                    "Загрузка…", "Loading…",
                    ja: "読み込み中…", zh: "正在加载…", ko: "로드 중…",
                    de: "Wird geladen…", fr: "Chargement…", es: "Cargando…", pt: "Carregando…",
                    tw: "載入中…", tr: "Yükleniyor…", ar: "جارٍ التحميل…", uk: "Завантаження…", pl: "Ładowanie…"
                );
                let tr = RECT { left: col_l + ui::sc(12), top: hdr_h + ui::sc(14), right: col_r - ui::sc(12), bottom: hdr_h + ui::sc(40) };
                ui::text(mem, msg, tr, p.dim, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
            } else if let Some(ref err) = col.error {
                SelectObject(mem, f_small);
                let tr = RECT { left: col_l + ui::sc(12), top: hdr_h + ui::sc(14), right: col_r - ui::sc(12), bottom: content_h - ui::sc(12) };
                ui::text(mem, err, tr, p.dim, DT_LEFT | DT_WORDBREAK | DT_END_ELLIPSIS);
            } else if col.rows.is_empty() {
                SelectObject(mem, f_small);
                let msg = if is_active && filter::is_active() {
                    t!(
                        "Нет элементов, соответствующих фильтру", "No items match the filter",
                        ja: "フィルターに一致する項目はありません", zh: "没有符合筛选条件的项目", ko: "필터와 일치하는 항목이 없습니다",
                        de: "Keine Elemente entsprechen dem Filter", fr: "Aucun élément ne correspond au filtre", es: "No hay elementos que coincidan con el filtro", pt: "Nenhum item corresponde ao filtro",
                        tw: "沒有符合篩選條件的項目", tr: "Filtreyle eşleşen öğe yok", ar: "لا توجد عناصر تطابق التصفية", uk: "Немає елементів, що відповідають фільтру", pl: "Brak elementów pasujących do filtra"
                    )
                } else {
                    t!(
                        "Эта папка пуста", "This folder is empty",
                        ja: "このフォルダーは空です", zh: "此文件夹为空", ko: "이 폴더는 비어 있습니다",
                        de: "Dieser Ordner ist leer", fr: "Ce dossier est vide", es: "Esta carpeta está vacía", pt: "Esta pasta está vazia",
                        tw: "此資料夾是空的", tr: "Bu klasör boş", ar: "هذا المجلد فارغ", uk: "Ця тека порожня", pl: "Ten folder jest pusty"
                    )
                };
                let tr = RECT { left: col_l + ui::sc(12), top: hdr_h + ui::sc(14), right: col_r - ui::sc(12), bottom: hdr_h + ui::sc(40) };
                ui::text(mem, msg, tr, p.dim, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
            } else {
                let has_vscroll = vscroll_thumb_rect(col, col_r, hdr_h, content_h).is_some();
                let right_pad = if has_vscroll { ui::sc(VSCROLL_W_DIP + 6) } else { ui::sc(6) };
                let first_vis = (col.scroll_y / rh).max(0) as usize;
                let last_vis = (((col.scroll_y + rows_h) / rh) + 1).max(0) as usize;
                let end_vis = last_vis.min(col.rows.len());
                let is_gd_dir = gdrive::is_gdrive_path(&col.dir);

                for ri in first_vis..end_vis {
                    let r = &col.rows[ri];
                    let ry = hdr_h + ui::sc(4) + ri as i32 * rh - col.scroll_y;
                    if ry + rh <= hdr_h || ry >= content_h {
                        continue;
                    }
                    let row_rect = RECT {
                        left: col_l + ui::sc(5),
                        top: ry + ui::sc(1),
                        right: col_r - right_pad,
                        bottom: ry + rh - ui::sc(1),
                    };

                    let is_sel = is_active && col.selected.contains(&ri);
                    let is_trail = !is_active
                        && col.trail_name.as_deref().is_some_and(|t| r.name.eq_ignore_ascii_case(t));
                    let is_drop = st.drop_lit == Some(DropLit::Row(ci, ri));
                    let is_hover = st.hover == Some((ci, ri));

                    let (row_bg, text_col) = if is_drop {
                        ui::fill(mem, row_rect, drop_bg, ui::sc(4));
                        (drop_bg, p.text)
                    } else if is_sel {
                        let fill_c = if focused { sel_bg } else { mix(sel_bg, trail_c, 0.42) };
                        ui::fill(mem, row_rect, fill_c, ui::sc(4));
                        (fill_c, if focused { sel_fg } else { p.text })
                    } else if is_trail {
                        ui::fill(mem, row_rect, trail_c, ui::sc(4));
                        (trail_c, p.text)
                    } else if is_hover {
                        ui::fill(mem, row_rect, hover_c, ui::sc(4));
                        (hover_c, p.text)
                    } else {
                        if zebra_on && ri % 2 == 1 {
                            ui::fill(mem, row_rect, zebra_c, ui::sc(3));
                            (zebra_c, p.text)
                        } else {
                            (bg, p.text)
                        }
                    };

                    let full_path = crate::exact::row_path(&col.dir, &r.name);
                    let cut = clipcue::state(&full_path) == clipcue::CUT;

                    // System 16x16 shell icon (leaves a clean top-left lane when blue diamond markers are enabled)
                    let icon_x = row_rect.left + ui::sc(if marks::on() { 14 } else { 6 });
                    let icon_y = ry + (rh - icon_px) / 2;
                    let icon_idx = wnd::icon_for(hwnd, &full_path, &r.name, r.dir);
                    if small_il != 0 && icon_idx >= 0 {
                        let flags = ILD_TRANSPARENT | if cut { ILD_BLEND50 } else { 0 };
                        ImageList_DrawEx(
                            small_il as _,
                            icon_idx,
                            mem,
                            icon_x,
                            icon_y,
                            icon_px,
                            icon_px,
                            CLR_NONE as u32,
                            if cut { bg } else { CLR_NONE as u32 },
                            flags,
                        );
                    }
                    let mut drew_badge = false;
                    if is_gd_dir {
                        let gd = gdrive::state_soon(main, &col.dir, ri, &full_path, r.dir);
                        if gd.has_badge() {
                            gdrive::icons::draw_overlay(mem, icon_x, icon_y, icon_px, gd);
                            drew_badge = true;
                        }
                    }
                    if !drew_badge {
                        if r.dir && junction::is_junction_row(Some(&col.dir), &r.name, r.time) {
                            desk_arrow::draw_junction_overlay(mem, icon_x, icon_y, icon_px);
                        } else if !r.dir && desk_arrow::is_shortcut_name(&r.name) {
                            desk_arrow::draw_overlay(mem, icon_x, icon_y, icon_px);
                        }
                    }

                    // Right side: folder chevron + optional color label dot
                    let mut text_right = row_rect.right - ui::sc(6);
                    if r.dir {
                        let chev_w = ui::sc(14);
                        let chev_r = RECT {
                            left: text_right - chev_w,
                            top: row_rect.top,
                            right: text_right,
                            bottom: row_rect.bottom,
                        };
                        SelectObject(mem, f_icon);
                        let chev_c = if is_sel && focused { sel_fg } else { p.dim };
                        ui::text(mem, "\u{E76C}", chev_r, chev_c, DT_CENTER | DT_SINGLELINE | DT_VCENTER);
                        text_right -= chev_w + ui::sc(2);
                    }
                    if r.dir {
                        if let Some(dot_c) = labels::color(&full_path) {
                            let cx = text_right - ui::sc(5);
                            let cy = ry + rh / 2;
                            ui::spot(mem, cx, cy, dot_c);
                            text_right -= ui::sc(12);
                        }
                    }

                    // Display name (hides .lnk / .url / .pif extensions like Details view)
                    let label = shown_name(&r.name, r.dir);
                    let text_rect = RECT {
                        left: icon_x + icon_px + ui::sc(7),
                        top: row_rect.top,
                        right: text_right.max(icon_x + icon_px + ui::sc(12)),
                        bottom: row_rect.bottom,
                    };
                    SelectObject(mem, if is_sel || is_trail { f_bold } else { f_text });
                    let fg = if cut && !is_sel { mix(text_col, bg, 0.45) } else { text_col };
                    ui::text(mem, &label, text_rect, fg, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);

                    // Top-left blue diamond quick-marker (strictly smaller than circular color label dot)
                    if marks::on() && !r.hdr && !is_special_row(&r.name) {
                        let marked = marks::has_any() && marks::is_marked(&full_path);
                        let over_mark = st.hover_mark == Some((ci, ri));
                        if marked || is_hover || over_mark {
                            let geom = marks::column_mark_geometry(row_rect);
                            marks::draw_diamond(mem, geom.cx, geom.cy, geom.radius, marked, over_mark, row_bg);
                        }
                    }
                }

                // Vertical scrollbar thumb
                if let Some(thumb) = vscroll_thumb_rect(col, col_r, hdr_h, content_h) {
                    let is_drag = matches!(st.drag, Some(DragKind::VScroll(c, _, _)) if c == ci);
                    let tc = mix(bg, p.text, if is_drag { 0.42 } else { 0.22 });
                    ui::fill(mem, thumb, tc, ui::sc(3));
                }
            }

            RestoreDC(mem, saved_dc);

            // Column vertical divider line on right edge
            let div_col = if st.hover_divider == Some(ci) || matches!(st.drag, Some(DragKind::Divider(c, _, _)) if c == ci) {
                p.accent
            } else {
                divider_c
            };
            let div_w = if div_col == p.accent { ui::sc(2).max(2) } else { 1 };
            let div_r = RECT { left: col_r - div_w, top: 0, right: col_r, bottom: content_h };
            ui::fill_rect_solid(mem, &div_r, div_col);
        }

        // Rightmost Preview Column (when a single file is selected)
        if let Some(ref prev) = st.preview {
            let pw = preview_w_px(st);
            let pl = x;
            let pr = x + pw;
            if pr > 0 && pl < cw {
                let saved_dc = SaveDC(mem);
                IntersectClipRect(mem, pl.max(0), 0, pr.min(cw), content_h);
                // Matching top mini-header bar for visual continuity
                let phdr = RECT { left: pl, top: 0, right: pr, bottom: hdr_h };
                ui::fill_rect_solid(mem, &phdr, hdr_bg_idle);
                SelectObject(mem, f_hdr);
                let plbl = t!(
                    "Просмотр", "Preview",
                    ja: "プレビュー", zh: "预览", ko: "미리 보기",
                    de: "Vorschau", fr: "Aperçu", es: "Vista previa", pt: "Pré-visualização",
                    tw: "預覽", tr: "Önizleme", ar: "معاينة", uk: "Попередній перегляд", pl: "Podgląd"
                );
                let plbl_r = RECT { left: pl + ui::sc(12), top: 0, right: pr - ui::sc(10), bottom: hdr_h };
                ui::text(mem, plbl, plbl_r, p.dim, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
                let phdr_sep = RECT { left: pl, top: (hdr_h - 1).max(0), right: pr, bottom: hdr_h };
                ui::fill_rect_solid(mem, &phdr_sep, hdr_line_c);

                paint_preview(mem, prev, pl, pr, hdr_h, content_h, bg, p, light, f_title, f_text, f_small);
                RestoreDC(mem, saved_dc);

                let div_col = if st.hover_preview_divider || matches!(st.drag, Some(DragKind::PreviewDivider(_, _))) {
                    p.accent
                } else {
                    divider_c
                };
                let div_w = if div_col == p.accent { ui::sc(2).max(2) } else { 1 };
                let div_r = RECT { left: pr - div_w, top: 0, right: pr, bottom: content_h };
                ui::fill_rect_solid(mem, &div_r, div_col);
            }
        }

        // Bottom horizontal scrollbar
        if let Some(bar) = hscroll_bar_rect(st, cw, ch) {
            let bar_bg = mix(bg, p.text, if light { 0.04 } else { 0.03 });
            ui::fill_rect_solid(mem, &bar, bar_bg);
            let top_line = RECT { left: bar.left, top: bar.top, right: bar.right, bottom: bar.top + 1 };
            ui::fill_rect_solid(mem, &top_line, divider_c);
            if let Some(thumb) = hscroll_thumb_rect(st, cw, ch) {
                let is_drag = matches!(st.drag, Some(DragKind::HScroll(_, _)));
                let tc = mix(bg, p.text, if is_drag { 0.45 } else { 0.25 });
                ui::fill(mem, thumb, tc, ui::sc(4));
            }
        }
    });

    SelectObject(mem, old_font);
    DeleteObject(f_text as HGDIOBJ);
    DeleteObject(f_bold as HGDIOBJ);
    DeleteObject(f_small as HGDIOBJ);
    DeleteObject(f_hdr as HGDIOBJ);
    DeleteObject(f_chip as HGDIOBJ);
    DeleteObject(f_title as HGDIOBJ);
    DeleteObject(f_icon as HGDIOBJ);

    BitBlt(hdc, 0, 0, cw, ch, mem, 0, 0, SRCCOPY);
    SelectObject(mem, old_bmp);
    DeleteObject(bmp as HGDIOBJ);
    DeleteDC(mem);
    EndPaint(hwnd, &ps);
}

unsafe fn paint_preview(
    dc: HDC,
    prev: &PreviewState,
    pl: i32,
    pr: i32,
    top_y: i32,
    h: i32,
    bg: u32,
    p: &winrust_common::style::Pal,
    light: bool,
    f_title: HFONT,
    f_text: HFONT,
    f_small: HFONT,
) {
    let pad = ui::sc(16);
    let inner_w = (pr - pl - 2 * pad).max(40);
    let mut y = top_y + ui::sc(14);

    // Thumbnail / preview frame
    let avail_h_total = (h - top_y).max(0);
    let box_h = ui::sc(170).min((avail_h_total / 2).max(ui::sc(96)));
    let frame = RECT { left: pl + pad, top: y, right: pr - pad, bottom: y + box_h };
    let card_bg = mix(bg, p.text, if light { 0.04 } else { 0.05 });
    ui::fill(dc, frame, card_bg, ui::sc(8));

    if prev.bmp != 0 {
        let mut bm: BITMAP = std::mem::zeroed();
        if GetObjectW(prev.bmp as HGDIOBJ, size_of::<BITMAP>() as i32, &mut bm as *mut _ as *mut _) > 0
            && bm.bmWidth > 0 && bm.bmHeight > 0
        {
            let avail_w = (frame.right - frame.left - ui::sc(12)).max(1);
            let avail_h = (frame.bottom - frame.top - ui::sc(12)).max(1);
            let scale = (avail_w as f32 / bm.bmWidth as f32).min(avail_h as f32 / bm.bmHeight as f32).min(1.0);
            let dw = ((bm.bmWidth as f32 * scale).round() as i32).max(1);
            let dh = ((bm.bmHeight as f32 * scale).round() as i32).max(1);
            let dx = frame.left + (frame.right - frame.left - dw) / 2;
            let dy = frame.top + (frame.bottom - frame.top - dh) / 2;
            let src_dc = CreateCompatibleDC(dc);
            let old = SelectObject(src_dc, prev.bmp as HGDIOBJ);
            SetStretchBltMode(dc, HALFTONE);
            SetBrushOrgEx(dc, 0, 0, ptr::null_mut());
            StretchBlt(dc, dx, dy, dw, dh, src_dc, 0, 0, bm.bmWidth, bm.bmHeight, SRCCOPY);
            SelectObject(src_dc, old);
            DeleteDC(src_dc);
        }
    } else if prev.loading {
        SelectObject(dc, f_small);
        let msg = t!("読み込み中…", "Loading…", ja: "読み込み中…");
        ui::text(dc, msg, frame, p.dim, DT_CENTER | DT_SINGLELINE | DT_VCENTER);
    } else {
        // Large centered file icon fallback
        let icon_idx = wnd::icon_for(ptr::null_mut(), &prev.path, &prev.name, false);
        let il = ui::small_icons();
        if il != 0 && icon_idx >= 0 {
            let sz = ui::sc(32);
            let dx = frame.left + (frame.right - frame.left - sz) / 2;
            let dy = frame.top + (frame.bottom - frame.top - sz) / 2;
            ImageList_DrawEx(il as _, icon_idx, dc, dx, dy, sz, sz, CLR_NONE as u32, CLR_NONE as u32, ILD_TRANSPARENT);
        }
    }
    y = frame.bottom + ui::sc(14);

    // File name (wrapped up to 3 lines)
    SelectObject(dc, f_title);
    let shown = shown_name(&prev.name, false);
    let mut name_r = RECT { left: pl + pad, top: y, right: pl + pad + inner_w, bottom: y + ui::sc(58) };
    let needed = DrawTextW(
        dc,
        w(&shown).as_ptr(),
        -1,
        &mut name_r,
        DT_LEFT | DT_WORDBREAK | DT_EDITCONTROL | DT_NOPREFIX | DT_CALCRECT,
    );
    let name_h = needed.clamp(ui::sc(20), ui::sc(58));
    let draw_name_r = RECT { left: pl + pad, top: y, right: pl + pad + inner_w, bottom: y + name_h };
    ui::text(dc, &shown, draw_name_r, p.text, DT_LEFT | DT_WORDBREAK | DT_EDITCONTROL | DT_END_ELLIPSIS | DT_NOPREFIX);
    y += name_h + ui::sc(4);

    // Subtitle: type + size
    SelectObject(dc, f_small);
    let sub = if prev.size != SIZE_UNKNOWN {
        format!("{} · {}", prev.type_text, listing::size_text(prev.size))
    } else {
        prev.type_text.clone()
    };
    let sub_r = RECT { left: pl + pad, top: y, right: pr - pad, bottom: y + ui::sc(18) };
    ui::text(dc, &sub, sub_r, p.dim, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
    y += ui::sc(24);

    // Separator
    let sep = RECT { left: pl + pad, top: y, right: pr - pad, bottom: y + 1 };
    ui::fill_rect_solid(dc, &sep, mix(bg, p.text, if light { 0.14 } else { 0.10 }));
    y += ui::sc(10);

    // Metadata rows (macOS Finder Inspector style)
    let mut meta: Vec<(&str, String)> = Vec::new();
    meta.push((
        t!("Тип", "Kind", ja: "種類", zh: "种类", ko: "종류", de: "Art", fr: "Type", es: "Tipo", pt: "Tipo"),
        prev.type_text.clone(),
    ));
    if prev.size != SIZE_UNKNOWN {
        meta.push((
            t!("Размер", "Size", ja: "サイズ", zh: "大小", ko: "크기", de: "Größe", fr: "Taille", es: "Tamaño", pt: "Tamanho"),
            listing::size_text(prev.size),
        ));
    }
    if prev.time != 0 {
        meta.push((
            t!("Изменён", "Modified", ja: "更新日時", zh: "修改日期", ko: "수정한 날짜", de: "Geändert", fr: "Modifié", es: "Modificado", pt: "Modificado"),
            listing::date_text(prev.time),
        ));
    }
    if let Some((iw, ih)) = prev.dims {
        meta.push((
            t!("Размеры", "Dimensions", ja: "解像度", zh: "尺寸", ko: "크기(픽셀)", de: "Abmessungen", fr: "Dimensions", es: "Dimensiones", pt: "Dimensões"),
            format!("{iw} × {ih}"),
        ));
    }

    let row_step = ui::sc(24);
    let lbl_w = ui::sc(74).min(inner_w / 2);
    for (k, v) in meta {
        if y + row_step > h - ui::sc(8) {
            break;
        }
        let kr = RECT { left: pl + pad, top: y, right: pl + pad + lbl_w, bottom: y + row_step };
        let vr = RECT { left: pl + pad + lbl_w + ui::sc(6), top: y, right: pr - pad, bottom: y + row_step };
        SelectObject(dc, f_small);
        ui::text(dc, k, kr, p.dim, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
        SelectObject(dc, f_text);
        ui::text(dc, &v, vr, p.text, DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
        y += row_step;
    }
}

fn is_bright(bgr: u32) -> bool {
    let r = (bgr & 0xFF) as f32;
    let g = ((bgr >> 8) & 0xFF) as f32;
    let b = ((bgr >> 16) & 0xFF) as f32;
    (0.299 * r + 0.587 * g + 0.114 * b) > 155.0
}
