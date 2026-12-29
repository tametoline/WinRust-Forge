//! Double-buffered Fluent GDI+ renderer for the `Ctrl+K` Quick Jump Command Palette (`RxPalette`).
#![allow(unsafe_op_in_unsafe_fn)]

use super::*;
use windows_sys::Win32::Graphics::Gdi::*;
use winrust_common::style::{icon_face, mix, ui_face};

pub(super) const HEADER_H_DIP: i32 = 48;
pub(super) const ROW_H_DIP: i32 = 44;
pub(super) const FOOTER_H_DIP: i32 = 28;
pub(super) const PAD_X_DIP: i32 = 10;

pub(super) fn list_top_px() -> i32 {
    ui::sc(HEADER_H_DIP) + 1
}

pub(super) fn list_bottom_px(ch: i32) -> i32 {
    (ch - ui::sc(FOOTER_H_DIP) - 1).max(list_top_px())
}

pub(super) fn row_h_px() -> i32 {
    ui::sc(ROW_H_DIP)
}

pub(super) unsafe fn paint(hw: HWND) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let wdc = BeginPaint(hw, &mut ps);
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(hw, &mut cr);
    let (cw, ch) = (cr.right, cr.bottom);
    if cw <= 0 || ch <= 0 {
        EndPaint(hw, &ps);
        return;
    }

    let dc = CreateCompatibleDC(wdc);
    let bmp = CreateCompatibleBitmap(wdc, cw, ch);
    let old_bmp = SelectObject(dc, bmp);

    let pal = ui::pal();
    let light = winrust_common::style::style().light();
    let bg = if light { winrust_common::style::card() } else { mix(pal.bg, 0, 0.14) };
    let hdr_bg = if light { pal.bg } else { mix(pal.bg, 0, 0.04) };
    let border_c = mix(pal.line, pal.text, if light { 0.18 } else { 0.16 });

    ui::fill_rect_solid(dc, &cr, bg);

    // Outer 1px border
    ui::fill_rect_solid(dc, &ui::rc(0, 0, cw, 1), border_c);
    ui::fill_rect_solid(dc, &ui::rc(0, ch - 1, cw, ch), border_c);
    ui::fill_rect_solid(dc, &ui::rc(0, 0, 1, ch), border_c);
    ui::fill_rect_solid(dc, &ui::rc(cw - 1, 0, cw, ch), border_c);

    // Header band (around native EDIT input)
    let hdr_h = ui::sc(HEADER_H_DIP);
    ui::fill_rect_solid(dc, &ui::rc(1, 1, cw - 1, hdr_h), hdr_bg);
    ui::fill_rect_solid(dc, &ui::rc(1, hdr_h, cw - 1, hdr_h + 1), pal.line);

    let f_title = ui::font(13, 600, ui_face()) as HFONT;
    let f_sub = ui::font(11, 400, ui_face()) as HFONT;
    let f_badge = ui::font(11, 400, ui_face()) as HFONT;
    let f_ico = ui::font(15, 400, icon_face()) as HFONT;
    let f_ico_sm = ui::font(14, 400, icon_face()) as HFONT;
    let old_f = SelectObject(dc, f_ico);
    SetBkMode(dc, TRANSPARENT as i32);

    // Search icon on left of header
    ui::text(dc, "\u{E721}", ui::rc(ui::sc(14), 1, ui::sc(38), hdr_h), pal.accent, DT_CENTER);

    // Subtle "Ctrl+K" keycap badge on right of header
    SelectObject(dc, f_badge);
    let kc_w = ui::label_width(dc, "Ctrl+K") + ui::sc(14);
    let kc_r = ui::rc(cw - ui::sc(14) - kc_w, ui::sc(13), cw - ui::sc(14), hdr_h - ui::sc(13));
    ui::fill(dc, kc_r, mix(hdr_bg, pal.text, if light { 0.08 } else { 0.09 }), ui::sc(5));
    ui::text(dc, "Ctrl+K", kc_r, pal.dim, DT_CENTER);

    // Results area
    let list_top = list_top_px();
    let list_bot = list_bottom_px(ch);
    let view_h = (list_bot - list_top).max(0);
    let rh = row_h_px();
    let pad_x = ui::sc(PAD_X_DIP);

    let (items, sel, hot, scroll) = (
        FILTERED.with_borrow(Clone::clone),
        SELECTED.get(),
        HOT_ROW.get(),
        SCROLL.get(),
    );

    let saved = SaveDC(dc);
    IntersectClipRect(dc, 1, list_top, cw - 1, list_bot);

    if items.is_empty() {
        SelectObject(dc, f_title);
        let msg = t!(
            "Ничего не найдено",
            "No matching folders or commands",
            ar: "لا توجد مجلدات أو أوامر مطابقة",
            ja: "一致するフォルダーやコマンドがありません",
            pt: "Nenhuma pasta ou comando correspondente",
            zh: "未找到匹配的文件夹或命令",
            cs: "Žádné odpovídající složky ani příkazy",
            es: "No hay carpetas ni comandos coincidentes",
            de: "Keine passenden Ordner oder Befehle",
            fr: "Aucun dossier ou commande correspondant",
            tr: "Eşleşen klasör veya komut yok",
            tw: "找不到相符的資料夾或命令",
            ko: "일치하는 폴더나 명령이 없습니다",
            uk: "Немає відповідних тек або команд",
            pl: "Brak pasujących folderów ani poleceń"
        );
        ui::text(dc, msg, ui::rc(pad_x, list_top + ui::sc(24), cw - pad_x, list_top + ui::sc(52)), pal.dim, DT_CENTER);
    } else {
        let total_h = items.len() as i32 * rh + ui::sc(8);
        let has_sb = total_h > view_h;
        let row_r_edge = cw - pad_x - if has_sb { ui::sc(10) } else { 0 };
        let first = (scroll / rh).max(0) as usize;
        let last = (((scroll + view_h) / rh) + 1).max(0) as usize;
        let end = last.min(items.len());

        for idx in first..end {
            let entry = &items[idx];
            let ry = list_top + ui::sc(4) + idx as i32 * rh - scroll;
            if ry + rh <= list_top || ry >= list_bot {
                continue;
            }
            let card = ui::rc(pad_x, ry + ui::sc(2), row_r_edge, ry + rh - ui::sc(2));
            let is_sel = idx == sel;
            let is_hot = hot == Some(idx);

            if is_sel {
                ui::fill(dc, card, mix(bg, pal.accent, if light { 0.18 } else { 0.24 }), ui::sc(7));
                ui::fill(dc, ui::rc(card.left, card.top + ui::sc(8), card.left + ui::sc(3), card.bottom - ui::sc(8)), pal.accent, ui::sc(3));
            } else if is_hot {
                ui::fill(dc, card, mix(bg, pal.text, if light { 0.06 } else { 0.07 }), ui::sc(7));
            }

            // Left icon (or colored star/dot for Favorites)
            let ico_x = card.left + ui::sc(10);
            let ico_r = ui::rc(ico_x, card.top, ico_x + ui::sc(24), card.bottom);
            SelectObject(dc, f_ico_sm);
            let ico_c = match entry.kind {
                items::PaletteKind::Favorite(_, col) => col,
                items::PaletteKind::Tab(_) => pal.accent,
                items::PaletteKind::Command(_) => mix(pal.accent, pal.text, 0.25),
                _ => if is_sel { pal.accent } else { pal.dim },
            };
            ui::text(dc, entry.kind.glyph(), ico_r, ico_c, DT_CENTER);

            // Right-side badge (shortcut if command has one, else category badge)
            SelectObject(dc, f_badge);
            let right_txt = if !entry.shortcut.is_empty() {
                entry.shortcut
            } else {
                entry.kind.badge_label()
            };
            let bw = ui::label_width(dc, right_txt) + ui::sc(12);
            let badge_r = ui::rc(card.right - ui::sc(10) - bw, card.top + ui::sc(10), card.right - ui::sc(10), card.bottom - ui::sc(10));
            let badge_bg = if is_sel {
                mix(bg, pal.accent, if light { 0.26 } else { 0.34 })
            } else {
                mix(bg, pal.text, if light { 0.06 } else { 0.07 })
            };
            ui::fill(dc, badge_r, badge_bg, ui::sc(5));
            ui::text(dc, right_txt, badge_r, if is_sel { pal.text } else { pal.dim }, DT_CENTER);

            // Title + dimmed subtitle (path)
            let text_l = ico_r.right + ui::sc(8);
            let text_r = (badge_r.left - ui::sc(10)).max(text_l + ui::sc(40));
            let mid = (card.top + card.bottom) / 2;
            SelectObject(dc, f_title);
            ui::text(dc, &entry.title, ui::rc(text_l, card.top + ui::sc(3), text_r, mid + ui::sc(2)), pal.text, DT_LEFT);
            SelectObject(dc, f_sub);
            ui::text(dc, &entry.subtitle, ui::rc(text_l, mid, text_r, card.bottom - ui::sc(3)), pal.dim, DT_LEFT | DT_PATH_ELLIPSIS);
        }

        // Sleek vertical scrollbar thumb
        if has_sb {
            let track_h = (view_h - ui::sc(8)).max(1);
            let thumb_h = ((view_h as i64 * track_h as i64) / total_h.max(1) as i64)
                .clamp(ui::sc(24) as i64, track_h as i64) as i32;
            let max_s = (total_h - view_h).max(1);
            let off = ((scroll.clamp(0, max_s) as i64 * (track_h - thumb_h).max(0) as i64) / max_s as i64) as i32;
            let sb = ui::rc(cw - ui::sc(8), list_top + ui::sc(4) + off, cw - ui::sc(4), list_top + ui::sc(4) + off + thumb_h);
            ui::fill(dc, sb, mix(bg, pal.text, 0.24), ui::sc(3));
        }
    }

    RestoreDC(dc, saved);

    // Footer legend
    ui::fill_rect_solid(dc, &ui::rc(1, list_bot, cw - 1, list_bot + 1), pal.line);
    ui::fill_rect_solid(dc, &ui::rc(1, list_bot + 1, cw - 1, ch - 1), hdr_bg);
    SelectObject(dc, f_sub);
    let hint = t!(
        "↑↓ Выбор  ·  Enter Перейти  ·  Ctrl+Enter Новая вкладка  ·  > Команды  ·  Esc Закрыть",
        "↑↓ Select  ·  Enter Open  ·  Ctrl+Enter New tab  ·  > Commands  ·  Esc Close",
        ar: "↑↓ تحديد  ·  Enter فتح  ·  Ctrl+Enter تبويب جديد  ·  > أوامر  ·  Esc إغلاق",
        ja: "↑↓ 選択  ·  Enter 移動 / 実行  ·  Ctrl+Enter 新しいタブ  ·  > コマンド  ·  Esc 閉じる",
        pt: "↑↓ Selecionar  ·  Enter Abrir  ·  Ctrl+Enter Nova aba  ·  > Comandos  ·  Esc Fechar",
        zh: "↑↓ 选择  ·  Enter 打开  ·  Ctrl+Enter 新标签页  ·  > 命令  ·  Esc 关闭",
        cs: "↑↓ Vybrat  ·  Enter Otevřít  ·  Ctrl+Enter Nová karta  ·  > Příkazy  ·  Esc Zavřít",
        es: "↑↓ Seleccionar  ·  Enter Abrir  ·  Ctrl+Enter Nueva pestaña  ·  > Comandos  ·  Esc Cerrar",
        de: "↑↓ Wählen  ·  Enter Öffnen  ·  Ctrl+Enter Neuer Tab  ·  > Befehle  ·  Esc Schließen",
        fr: "↑↓ Choisir  ·  Enter Ouvrir  ·  Ctrl+Enter Nouvel onglet  ·  > Commandes  ·  Esc Fermer",
        tr: "↑↓ Seç  ·  Enter Aç  ·  Ctrl+Enter Yeni sekme  ·  > Komutlar  ·  Esc Kapat",
        tw: "↑↓ 選擇  ·  Enter 開啟  ·  Ctrl+Enter 新分頁  ·  > 命令  ·  Esc 關閉",
        ko: "↑↓ 선택  ·  Enter 열기  ·  Ctrl+Enter 새 탭  ·  > 명령  ·  Esc 닫기",
        uk: "↑↓ Вибір  ·  Enter Відкрити  ·  Ctrl+Enter Нова вкладка  ·  > Команди  ·  Esc Закрити",
        pl: "↑↓ Wybierz  ·  Enter Otwórz  ·  Ctrl+Enter Nowa karta  ·  > Polecenia  ·  Esc Zamknij"
    );
    ui::text(dc, hint, ui::rc(ui::sc(12), list_bot + 1, cw - ui::sc(12), ch - 1), pal.dim, DT_LEFT);

    SelectObject(dc, old_f);
    DeleteObject(f_title as HGDIOBJ);
    DeleteObject(f_sub as HGDIOBJ);
    DeleteObject(f_badge as HGDIOBJ);
    DeleteObject(f_ico as HGDIOBJ);
    DeleteObject(f_ico_sm as HGDIOBJ);

    BitBlt(wdc, 0, 0, cw, ch, dc, 0, 0, SRCCOPY);
    SelectObject(dc, old_bmp);
    DeleteObject(bmp as HGDIOBJ);
    DeleteDC(dc);
    EndPaint(hw, &ps);
}
