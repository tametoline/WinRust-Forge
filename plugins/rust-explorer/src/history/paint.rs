//! Themed Fluent vertical timeline painting for the History side pane.
use super::*;
use super::store::{EntryPayload, HistoryEntry, OpKind};
use crate::ui::{cmd_color, fill, fill_rect_solid, kept_font, mix, pal, rc, sc, text, ui_face};
use winrust_common::{backbuf::BackBuffer, t, tf};

/// Operation accent color matching the exact toolbar command icon colors (`ui::paint::cmd_color`).
pub(super) fn op_color(kind: OpKind, light: bool) -> u32 {
    match kind {
        OpKind::Rename | OpKind::BatchRename => cmd_color(3, light), // Green (Rename icon)
        OpKind::Delete | OpKind::PermanentDelete => cmd_color(4, light), // Red (Delete icon)
        OpKind::Move => cmd_color(0, light), // Coral-Orange (Cut/Move icon)
        OpKind::Copy => cmd_color(1, light), // Sky Blue (Copy icon)
        OpKind::Create => cmd_color(2, light), // Amber Gold (New/Create icon)
    }
}

pub(super) fn op_glyph(kind: OpKind) -> &'static str {
    match kind {
        OpKind::Rename | OpKind::BatchRename => "\u{E8AC}", // Rename
        OpKind::Delete | OpKind::PermanentDelete => "\u{E74D}", // Delete
        OpKind::Move => "\u{E8C6}", // Cut / Move
        OpKind::Copy => "\u{E8C8}", // Copy
        OpKind::Create => "\u{E710}", // New / Add
    }
}

pub(super) fn op_label(kind: OpKind) -> &'static str {
    match kind {
        OpKind::Rename => t!("Переименование", "Rename", ja: "名前変更", zh: "重命名", tw: "重新命名", ko: "이름 바꾸기", de: "Umbenennen", fr: "Renommer", es: "Cambiar nombre", pt: "Renomear"),
        OpKind::BatchRename => t!("Групповое переименование", "Batch rename", ja: "一括名前変更", zh: "批量重命名", tw: "批次重新命名", ko: "일괄 이름 바꾸기"),
        OpKind::Move => t!("Перемещение", "Move", ja: "移動", zh: "移动", tw: "移動", ko: "이동", de: "Verschieben", fr: "Déplacer", es: "Mover", pt: "Mover"),
        OpKind::Copy => t!("Копирование", "Copy", ja: "コピー", zh: "复制", tw: "複製", ko: "복사", de: "Kopieren", fr: "Copier", es: "Copiar", pt: "Copiar"),
        OpKind::Delete => t!("Удаление", "Delete", ja: "削除", zh: "删除", tw: "刪除", ko: "삭제", de: "Löschen", fr: "Supprimer", es: "Eliminar", pt: "Excluir"),
        OpKind::PermanentDelete => t!("Полное удаление", "Permanent delete", ja: "完全削除", zh: "永久删除", tw: "永久刪除", ko: "영구 삭제"),
        OpKind::Create => t!("Создание", "Created", ja: "新規作成", zh: "新建", tw: "新增", ko: "새로 만들기", de: "Erstellt", fr: "Créé", es: "Creado", pt: "Criado"),
    }
}

pub(super) fn filter_label(f: Filter) -> &'static str {
    match f {
        Filter::All => t!("Все", "All", ja: "すべて", zh: "全部", tw: "全部", ko: "전체"),
        Filter::Rename => t!("Имя", "Rename", ja: "名前変更", zh: "重命名", tw: "重新命名", ko: "이름"),
        Filter::Move => t!("Перем.", "Move", ja: "移動", zh: "移动", tw: "移動", ko: "이동"),
        Filter::Copy => t!("Копия", "Copy", ja: "コピー", zh: "复制", tw: "複製", ko: "복사"),
        Filter::Delete => t!("Удал.", "Delete", ja: "削除", zh: "删除", tw: "刪除", ko: "삭제"),
        Filter::Create => t!("Созд.", "Create", ja: "作成", zh: "新建", tw: "新增", ko: "생성"),
    }
}

fn filter_color(f: Filter, light: bool) -> u32 {
    match f {
        Filter::All => pal().accent,
        Filter::Rename => op_color(OpKind::Rename, light),
        Filter::Move => op_color(OpKind::Move, light),
        Filter::Copy => op_color(OpKind::Copy, light),
        Filter::Delete => op_color(OpKind::Delete, light),
        Filter::Create => op_color(OpKind::Create, light),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LocalStamp {
    year: u16,
    month: u16,
    day: u16,
    hour: u16,
    minute: u16,
}

fn unix_to_local(ts_secs: u64) -> LocalStamp {
    use windows_sys::Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        Storage::FileSystem::FileTimeToLocalFileTime,
        System::Time::FileTimeToSystemTime,
    };
    const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    let ft_u64 = ts_secs.saturating_mul(10_000_000).saturating_add(EPOCH_DIFF_100NS);
    let utc = FILETIME {
        dwLowDateTime: (ft_u64 & 0xFFFF_FFFF) as u32,
        dwHighDateTime: (ft_u64 >> 32) as u32,
    };
    let mut local = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe {
        if FileTimeToLocalFileTime(&utc, &mut local) != 0 && FileTimeToSystemTime(&local, &mut st) != 0 {
            return LocalStamp {
                year: st.wYear,
                month: st.wMonth,
                day: st.wDay,
                hour: st.wHour,
                minute: st.wMinute,
            };
        }
    }
    LocalStamp { year: 1970, month: 1, day: 1, hour: 0, minute: 0 }
}

fn date_group_label(stamp: LocalStamp, today: LocalStamp, yesterday: LocalStamp) -> String {
    if (stamp.year, stamp.month, stamp.day) == (today.year, today.month, today.day) {
        t!("Сегодня", "Today", ja: "今日", zh: "今天", tw: "今天", ko: "오늘", de: "Heute", fr: "Aujourd’hui", es: "Hoy", pt: "Hoje").into()
    } else if (stamp.year, stamp.month, stamp.day) == (yesterday.year, yesterday.month, yesterday.day) {
        t!("Вчера", "Yesterday", ja: "昨日", zh: "昨天", tw: "昨天", ko: "어제", de: "Gestern", fr: "Hier", es: "Ayer", pt: "Ontem").into()
    } else if stamp.year == today.year {
        tf!("{:02}/{:02}", "{:02}/{:02}", ja: "{}月{}日", zh: "{}月{}日", tw: "{}月{}日", stamp.month, stamp.day)
    } else {
        format!("{}/{:02}/{:02}", stamp.year, stamp.month, stamp.day)
    }
}

fn time_label(stamp: LocalStamp, ts_secs: u64, now_secs: u64) -> String {
    let diff = now_secs.saturating_sub(ts_secs);
    if diff < 60 {
        t!("только что", "just now", ja: "たった今", zh: "刚刚", tw: "剛剛", ko: "방금").into()
    } else if diff < 3600 {
        let mins = diff / 60;
        tf!("{} мин назад", "{}m ago", ja: "{}分前", zh: "{}分钟前", tw: "{}分鐘前", ko: "{}분 전", mins)
    } else {
        format!("{:02}:{:02}", stamp.hour, stamp.minute)
    }
}

fn name_of(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string_lossy().into_owned())
}

fn compact_dir(p: &Path) -> String {
    let s = p.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    if s.chars().count() <= 38 {
        return s.to_string();
    }
    let parts: Vec<&str> = s.split('\\').filter(|c| !c.is_empty()).collect();
    if parts.len() >= 3 {
        format!(r"{}\…\{}", parts[0], parts[parts.len() - 1])
    } else {
        s.to_string()
    }
}

fn parent_display(p: &Path) -> String {
    p.parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map(compact_dir)
        .unwrap_or_else(|| compact_dir(p))
}

/// Formats `(primary_line, detail_line)` shown inside a timeline card.
pub(super) fn card_lines(e: &HistoryEntry) -> (String, String) {
    match &e.payload {
        EntryPayload::Rename { from, to } => (
            format!("{}  \u{2192}  {}", name_of(from), name_of(to)),
            parent_display(to),
        ),
        EntryPayload::Renames(pairs) => {
            let primary = tf!("Переименовано: {} шт.", "Renamed {} items", ja: "{} 件の名前を変更", zh: "重命名了 {} 项", e.total_count);
            let detail = match pairs.first() {
                Some((f, t)) if e.total_count > 1 => tf!(
                    "{} → {} и ещё {}",
                    "{} → {} + {} more",
                    ja: "{} → {} ほか {} 件",
                    name_of(f),
                    name_of(t),
                    e.total_count - 1
                ),
                Some((f, t)) => format!("{}  \u{2192}  {}", name_of(f), name_of(t)),
                None => String::new(),
            };
            (primary, detail)
        }
        EntryPayload::Move(pairs) => {
            let primary = if e.total_count == 1 {
                pairs.first().map(|(f, _)| name_of(f)).unwrap_or_default()
            } else {
                tf!("Перемещено: {} шт.", "Moved {} items", ja: "{} 件を移動", zh: "移动了 {} 项", e.total_count)
            };
            let detail = pairs
                .first()
                .map(|(f, t)| format!("{}  \u{2192}  {}", parent_display(f), parent_display(t)))
                .unwrap_or_default();
            (primary, detail)
        }
        EntryPayload::Copy(items) => {
            let primary = if e.total_count == 1 {
                items.first().map(|c| name_of(&c.dst)).unwrap_or_default()
            } else {
                tf!("Скопировано: {} шт.", "Copied {} items", ja: "{} 件をコピー", zh: "复制了 {} 项", e.total_count)
            };
            let detail = items
                .first()
                .map(|c| format!("{}  \u{2192}  {}", parent_display(&c.src), parent_display(&c.dst)))
                .unwrap_or_default();
            (primary, detail)
        }
        EntryPayload::Recycle(items) => {
            let primary = if e.total_count == 1 {
                items.first().map(|r| name_of(&r.orig)).unwrap_or_default()
            } else {
                tf!("Удалено в корзину: {} шт.", "Deleted {} items", ja: "{} 件を削除（ごみ箱）", zh: "删除了 {} 项", e.total_count)
            };
            let detail = items.first().map(|r| parent_display(&r.orig)).unwrap_or_default();
            (primary, detail)
        }
        EntryPayload::PermanentDelete(paths) => {
            let primary = if e.total_count == 1 {
                paths.first().map(|p| name_of(p)).unwrap_or_default()
            } else {
                tf!("Удалено навсегда: {} шт.", "Permanently deleted {} items", ja: "{} 件を完全削除", zh: "永久删除了 {} 项", e.total_count)
            };
            let detail = paths.first().map(|p| parent_display(p)).unwrap_or_default();
            (primary, detail)
        }
        EntryPayload::Create { path, dir, .. } => {
            let primary = name_of(path);
            let kind_sub = if *dir {
                t!("Папка", "Folder", ja: "フォルダー", zh: "文件夹")
            } else {
                t!("Файл", "File", ja: "ファイル", zh: "文件")
            };
            let detail = format!("{}  \u{00B7}  {}", kind_sub, parent_display(path));
            (primary, detail)
        }
    }
}

pub(super) unsafe fn paint(h: HWND) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let wdc = BeginPaint(h, &mut ps);
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(h, &mut cr);
    if cr.right <= 0 || cr.bottom <= 0 {
        EndPaint(h, &ps);
        return;
    }
    thread_local!(static FRAME: BackBuffer = const { BackBuffer::new() });
    let dc = FRAME.with(|f| f.get(wdc, cr.right, cr.bottom));
    if dc.is_null() {
        EndPaint(h, &ps);
        return;
    }

    let light = winrust_common::style::style().light();
    let bg = pal().bg;
    let card_surface = if light { winrust_common::style::card() } else { mix(pal().bg, pal().text, 0.035) };
    fill_rect_solid(dc, &cr, bg);
    winrust_common::style::backdrop(dc, cr, sc(100) as f32 / 100.0);
    // Subtle 1px flyout border around all four edges (complements Win11 DWM rounded corners & drop shadow)
    let brd = pal().line;
    fill_rect_solid(dc, &rc(0, 0, cr.right, 1), brd);
    fill_rect_solid(dc, &rc(0, cr.bottom - 1, cr.right, cr.bottom), brd);
    fill_rect_solid(dc, &rc(0, 0, 1, cr.bottom), brd);
    fill_rect_solid(dc, &rc(cr.right - 1, 0, cr.right, cr.bottom), brd);

    SetBkMode(dc, TRANSPARENT as i32);
    let f_title = kept_font(14, 600, ui_face()) as HFONT;
    let f_bold = kept_font(12, 600, ui_face()) as HFONT;
    let f_txt = kept_font(12, 400, ui_face()) as HFONT;
    let f_small = kept_font(11, 400, ui_face()) as HFONT;
    let f_chip = kept_font(11, 600, ui_face()) as HFONT;
    let f_ico = kept_font(14, 400, winrust_common::style::icon_face()) as HFONT;
    let f_ico_sm = kept_font(12, 400, winrust_common::style::icon_face()) as HFONT;
    let of = SelectObject(dc, f_title);

    let hot = HOT.get();
    let cur_filter = FILTER.get();
    let busy_op = BUSY_OP.get();
    let mut hits: Vec<(RECT, Hit)> = Vec::new();

    let (all_count, entries): (usize, Vec<HistoryEntry>) = ENTRIES.with_borrow(|all| {
        let filtered = all.iter().filter(|e| cur_filter.matches(e.kind)).cloned().collect();
        (all.len(), filtered)
    });

    // ---------- Top header ----------
    let hdr_h = sc(44);
    SelectObject(dc, f_ico);
    text(dc, "\u{E81C}", rc(sc(14), sc(10), sc(34), hdr_h - sc(6)), pal().accent, DT_CENTER);
    SelectObject(dc, f_title);
    let title_str = t!("История операций", "Operation history", ja: "操作履歴", zh: "操作历史", tw: "操作歷程", ko: "작업 기록");
    text(dc, title_str, rc(sc(38), sc(10), cr.right - sc(98), hdr_h - sc(6)), pal().text, DT_LEFT);

    // Close button
    let close_r = rc(cr.right - sc(36), sc(8), cr.right - sc(8), sc(36));
    if hot == Some(Hit::Close) {
        fill(dc, close_r, pal().hover, sc(6));
    }
    SelectObject(dc, f_ico_sm);
    text(dc, "\u{E711}", close_r, if hot == Some(Hit::Close) { pal().text } else { pal().dim }, DT_CENTER);
    hits.push((close_r, Hit::Close));

    // Clear button (shown when there are entries)
    if all_count > 0 {
        let clear_r = rc(cr.right - sc(92), sc(10), cr.right - sc(42), sc(34));
        if hot == Some(Hit::Clear) {
            fill(dc, clear_r, mix(pal().bg, cmd_color(4, light), 0.16), sc(6));
        }
        SelectObject(dc, f_small);
        let clr_txt = t!("Очистить", "Clear", ja: "クリア", zh: "清空", tw: "清除", ko: "지우기");
        let clr_ink = if hot == Some(Hit::Clear) { cmd_color(4, light) } else { pal().dim };
        text(dc, clr_txt, clear_r, clr_ink, DT_CENTER);
        hits.push((clear_r, Hit::Clear));
    }

    // ---------- Filter chips row ----------
    let chip_y0 = hdr_h + sc(2);
    let chip_h = sc(24);
    let mut cx = sc(14);
    let chip_gap = sc(5);
    SelectObject(dc, f_chip);
    for f in Filter::ALL {
        let lbl = filter_label(f);
        let mut mr = rc(0, 0, 0, 0);
        DrawTextW(dc, w(lbl).as_ptr(), -1, &mut mr, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX);
        let cw = mr.right + sc(16);
        if cx + cw > cr.right - sc(10) {
            break;
        }
        let r = rc(cx, chip_y0, cx + cw, chip_y0 + chip_h);
        let active = cur_filter == f;
        let is_hot = hot == Some(Hit::Filter(f));
        let col = filter_color(f, light);
        if active {
            fill(dc, r, mix(bg, col, 0.22), sc(12));
            fill(dc, rc(r.left + 1, r.top + 1, r.right - 1, r.bottom - 1), mix(bg, col, 0.16), sc(11));
        } else if is_hot {
            fill(dc, r, pal().hover, sc(12));
        } else {
            fill(dc, r, mix(bg, pal().text, 0.04), sc(12));
        }
        let ink = if active { col } else if is_hot { pal().text } else { pal().dim };
        text(dc, lbl, r, ink, DT_CENTER);
        hits.push((r, Hit::Filter(f)));
        cx += cw + chip_gap;
    }

    let mut body_top = chip_y0 + chip_h + sc(10);
    fill_rect_solid(dc, &rc(1, body_top - sc(1), cr.right - 1, body_top), pal().line);

    // ---------- Optional feedback banner (revert succeeded / conflict message) ----------
    if let Some(b) = BANNER.with_borrow(|b| b.clone()) {
        let bh = sc(38);
        let br = rc(sc(12), body_top + sc(8), cr.right - sc(12), body_top + sc(8) + bh);
        let tone = if b.is_error { cmd_color(4, light) } else { cmd_color(3, light) };
        fill(dc, br, mix(pal().line, tone, 0.55), sc(7));
        fill(dc, rc(br.left + 1, br.top + 1, br.right - 1, br.bottom - 1), mix(bg, tone, 0.13), sc(6));
        SelectObject(dc, f_ico_sm);
        text(dc, if b.is_error { "\u{E783}" } else { "\u{E73E}" }, rc(br.left + sc(6), br.top, br.left + sc(28), br.bottom), tone, DT_CENTER);
        SelectObject(dc, f_small);
        text(dc, &b.text, rc(br.left + sc(30), br.top + sc(2), br.right - sc(28), br.bottom - sc(2)), pal().text, DT_LEFT);
        let dismiss_r = rc(br.right - sc(26), br.top + sc(6), br.right - sc(4), br.bottom - sc(6));
        if hot == Some(Hit::DismissBanner) {
            fill(dc, dismiss_r, pal().hover, sc(4));
        }
        SelectObject(dc, f_ico_sm);
        text(dc, "\u{E711}", dismiss_r, pal().dim, DT_CENTER);
        hits.push((dismiss_r, Hit::DismissBanner));
        body_top = br.bottom + sc(8);
    }

    // ---------- Scrollable Timeline viewport (leaves bottom strip for vertical resize grip) ----------
    let grip_h = sc(RESIZE_GRIP_DIP);
    let view_r = rc(1, body_top, cr.right - 1, (cr.bottom - grip_h).max(body_top + 1));
    let view_h = (view_r.bottom - view_r.top).max(1);
    let saved = SaveDC(dc);
    IntersectClipRect(dc, view_r.left, view_r.top, view_r.right, view_r.bottom);

    if entries.is_empty() {
        MAX_SCROLL.set(0);
        SCROLL.set(0);
        SB_THUMB.set(rc(0, 0, 0, 0));
        SB_TRACK.set(rc(0, 0, 0, 0));
        let mid = view_r.top + view_h / 3;
        let f_big = kept_font(34, 400, winrust_common::style::icon_face()) as HFONT;
        SelectObject(dc, f_big);
        text(dc, "\u{E81C}", rc(0, mid - sc(32), cr.right, mid + sc(10)), mix(bg, pal().dim, 0.55), DT_CENTER);
        SelectObject(dc, f_txt);
        let empty_msg = if all_count == 0 {
            t!("История пока пуста", "No history yet", ja: "履歴はまだありません", zh: "暂无操作历史", tw: "尚無操作歷程", ko: "아직 작업 기록이 없습니다")
        } else {
            t!("Нет записей для этого фильтра", "No matching entries", ja: "この条件に一致する履歴はありません", zh: "没有匹配的记录")
        };
        text(dc, empty_msg, rc(sc(16), mid + sc(16), cr.right - sc(16), mid + sc(38)), pal().dim, DT_CENTER);
        if all_count == 0 {
            SelectObject(dc, f_small);
            let sub_msg = t!(
                "Переименования, перемещения, копирования и удаления появятся здесь",
                "Renames, moves, copies, and deletes will appear here",
                ja: "名前変更・移動・コピー・削除・作成がここに記録されます"
            );
            text(dc, sub_msg, rc(sc(18), mid + sc(42), cr.right - sc(18), mid + sc(64)), mix(bg, pal().dim, 0.72), DT_CENTER);
        }
    } else {
        let now_secs = store::now_unix_secs();
        let today = unix_to_local(now_secs);
        let yesterday = unix_to_local(now_secs.saturating_sub(86_400));

        let spine_x = sc(21);
        let card_l = sc(36);
        let sb_space = sc(14);
        let card_r = (cr.right - sb_space).max(card_l + sc(120));
        let card_h = sc(96);
        let card_gap = sc(9);
        let group_h = sc(26);
        let pad_top = sc(10);
        let pad_bot = sc(18);

        // Precompute total content height so scrolling clamps cleanly.
        let mut total_h = pad_top;
        let mut prev_day: Option<(u16, u16, u16)> = None;
        for e in &entries {
            let st = unix_to_local(e.ts_secs);
            let dk = (st.year, st.month, st.day);
            if prev_day != Some(dk) {
                if prev_day.is_some() {
                    total_h += sc(6);
                }
                total_h += group_h;
                prev_day = Some(dk);
            }
            total_h += card_h + card_gap;
        }
        total_h += pad_bot;

        let max_s = (total_h - view_h).max(0);
        MAX_SCROLL.set(max_s);
        let scroll = SCROLL.get().clamp(0, max_s);
        SCROLL.set(scroll);

        // Vertical timeline rail line behind the dots
        let rail_top = view_r.top + pad_top;
        let rail_bot = (view_r.top + total_h - scroll - pad_bot).min(view_r.bottom);
        if rail_bot > rail_top {
            fill_rect_solid(dc, &rc(spine_x, rail_top, spine_x + sc(2).max(1), rail_bot), mix(bg, pal().line, 0.85));
        }

        let mut y = view_r.top + pad_top - scroll;
        let mut cur_day: Option<(u16, u16, u16)> = None;

        for e in &entries {
            let stamp = unix_to_local(e.ts_secs);
            let dk = (stamp.year, stamp.month, stamp.day);
            if cur_day != Some(dk) {
                if cur_day.is_some() {
                    y += sc(6);
                }
                if y + group_h >= view_r.top && y <= view_r.bottom {
                    let g_lbl = date_group_label(stamp, today, yesterday);
                    SelectObject(dc, f_chip);
                    text(dc, &g_lbl, rc(card_l, y, card_r, y + group_h - sc(4)), pal().dim, DT_LEFT);
                }
                y += group_h;
                cur_day = Some(dk);
            }

            let card = rc(card_l, y, card_r, y + card_h);
            if card.bottom >= view_r.top && card.top <= view_r.bottom {
                let base_col = op_color(e.kind, light);
                let col = if e.reverted { mix(pal().dim, base_col, 0.35) } else { base_col };

                // Timeline node dot aligned with top row of card
                let dot_cx = spine_x + sc(2).max(1) / 2;
                let dot_cy = card.top + sc(18);
                let dot_r = sc(4).max(3);
                let halo_r = dot_r + sc(2).max(1);
                fill(dc, rc(dot_cx - halo_r, dot_cy - halo_r, dot_cx + halo_r, dot_cy + halo_r), bg, halo_r * 2);
                fill(dc, rc(dot_cx - dot_r, dot_cy - dot_r, dot_cx + dot_r, dot_cy + dot_r), col, dot_r * 2);

                // Card border softly tinted with the operation's command-icon color!
                let card_hot = matches!(hot, Some(Hit::Revert(id) | Hit::Redo(id) | Hit::OpenFolder(id)) if id == e.id);
                let border_strength = if e.reverted { if card_hot { 0.44 } else { 0.24 } } else if card_hot { 0.62 } else { 0.44 };
                let border_col = mix(pal().line, base_col, border_strength);
                let fill_strength = if e.reverted { if card_hot { 0.05 } else { 0.02 } } else if card_hot { 0.085 } else { 0.055 };
                let body_col = mix(card_surface, base_col, fill_strength);

                fill(dc, card, border_col, sc(8));
                fill(dc, rc(card.left + 1, card.top + 1, card.right - 1, card.bottom - 1), body_col, sc(7));

                // Left subtle accent bar inside card
                let bar_w = sc(3).max(2);
                fill(
                    dc,
                    rc(card.left + sc(2), card.top + sc(7), card.left + sc(2) + bar_w, card.bottom - sc(7)),
                    mix(body_col, col, if e.reverted { 0.45 } else { 0.85 }),
                    sc(2),
                );

                let inner_l = card.left + sc(12);
                let inner_r = card.right - sc(10);

                // Row 1: Operation glyph + label (+ subtle reverted tag when undone) + right-aligned timestamp
                SelectObject(dc, f_ico_sm);
                text(dc, op_glyph(e.kind), rc(inner_l, card.top + sc(7), inner_l + sc(18), card.top + sc(25)), col, DT_CENTER);
                SelectObject(dc, f_chip);
                let header_label = if e.reverted {
                    let tag = t!("Отменено", "Reverted", ja: "戻済", zh: "已撤销");
                    format!("{}  \u{00B7}  {tag}", op_label(e.kind))
                } else {
                    op_label(e.kind).to_string()
                };
                text(dc, &header_label, rc(inner_l + sc(22), card.top + sc(7), inner_r - sc(64), card.top + sc(25)), col, DT_LEFT);
                SelectObject(dc, f_small);
                let t_str = time_label(stamp, e.ts_secs, now_secs);
                text(dc, &t_str, rc(inner_r - sc(68), card.top + sc(7), inner_r, card.top + sc(25)), pal().dim, DT_RIGHT);

                // Row 2 & 3: Primary change diff + folder path context
                let (line1, line2) = card_lines(e);
                let text_ink = if e.reverted { pal().dim } else { pal().text };
                SelectObject(dc, f_bold);
                text(dc, &line1, rc(inner_l, card.top + sc(28), inner_r, card.top + sc(48)), text_ink, DT_LEFT);
                SelectObject(dc, f_small);
                text(dc, &line2, rc(inner_l, card.top + sc(48), inner_r, card.top + sc(65)), pal().dim, DT_LEFT);

                // Entire card body (clipped to visible viewport) jumps directly to the changed directory.
                // Footer action buttons (Revert/Redo) are pushed after so they take hit priority over the card.
                if e.jump_folder().is_some() {
                    let clip_card = rc(
                        card.left,
                        card.top.max(view_r.top),
                        card.right,
                        card.bottom.min(view_r.bottom),
                    );
                    if clip_card.bottom > clip_card.top {
                        hits.push((clip_card, Hit::OpenFolder(e.id)));
                    }
                }

                // Row 4: Footer cue ("Open folder" left, "Revert" / "Redo" / status right)
                let btn_top = card.bottom - sc(27);
                let btn_bot = card.bottom - sc(6);

                if e.jump_folder().is_some() {
                    let open_lbl = t!("Открыть папку", "Open folder", ja: "フォルダーを開く", zh: "打开文件夹");
                    let is_hot = hot == Some(Hit::OpenFolder(e.id));
                    let cue_ink = if is_hot { col } else { pal().dim };
                    SelectObject(dc, f_ico_sm);
                    text(dc, "\u{E8DA}", rc(inner_l - sc(2), btn_top, inner_l + sc(14), btn_bot), cue_ink, DT_CENTER);
                    SelectObject(dc, f_small);
                    text(dc, open_lbl, rc(inner_l + sc(15), btn_top, inner_r - sc(96), btn_bot), if is_hot { pal().text } else { pal().dim }, DT_LEFT);
                }

                if let Some((bid, is_redo)) = busy_op && bid == e.id {
                    SelectObject(dc, f_small);
                    let busy_lbl = if is_redo {
                        t!("Повтор…", "Redoing…", ja: "やり直し中…", zh: "正在重做…")
                    } else {
                        t!("Откат…", "Reverting…", ja: "戻しています…", zh: "正在撤销…")
                    };
                    text(dc, busy_lbl, rc(inner_r - sc(110), btn_top, inner_r, btn_bot), base_col, DT_RIGHT);
                } else if e.can_redo() {
                    let redo_lbl = t!("Повторить", "Redo", ja: "やり直す", zh: "重做此项", tw: "重做此項", ko: "다시 실행");
                    SelectObject(dc, f_chip);
                    let mut rr = rc(0, 0, 0, 0);
                    DrawTextW(dc, w(redo_lbl).as_ptr(), -1, &mut rr, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX);
                    let bw = (rr.right + sc(26)).max(sc(76));
                    let redo_r = rc((inner_r - bw).max(inner_l + sc(80)), btn_top, inner_r, btn_bot);
                    let is_hot = hot == Some(Hit::Redo(e.id));
                    let redo_tone = pal().accent;
                    let redo_bg = if is_hot { mix(body_col, redo_tone, 0.28) } else { mix(body_col, redo_tone, 0.12) };
                    let redo_brd = if is_hot { redo_tone } else { mix(pal().line, redo_tone, 0.52) };
                    fill(dc, redo_r, redo_brd, sc(5));
                    fill(dc, rc(redo_r.left + 1, redo_r.top + 1, redo_r.right - 1, redo_r.bottom - 1), redo_bg, sc(4));
                    SelectObject(dc, f_ico_sm);
                    text(dc, "\u{E7A6}", rc(redo_r.left + sc(5), redo_r.top, redo_r.left + sc(21), redo_r.bottom), redo_tone, DT_CENTER);
                    SelectObject(dc, f_chip);
                    text(dc, redo_lbl, rc(redo_r.left + sc(18), redo_r.top, redo_r.right - sc(4), redo_r.bottom), if is_hot { pal().text } else { mix(pal().text, redo_tone, 0.22) }, DT_CENTER);
                    if redo_r.bottom > view_r.top && redo_r.top < view_r.bottom {
                        hits.push((redo_r, Hit::Redo(e.id)));
                    }
                } else if e.reverted {
                    SelectObject(dc, f_small);
                    let done_lbl = t!("\u{2713} Отменено", "\u{2713} Reverted", ja: "\u{2713} 元に戻しました", zh: "\u{2713} 已撤销");
                    text(dc, done_lbl, rc(inner_r - sc(120), btn_top, inner_r, btn_bot), mix(pal().dim, cmd_color(3, light), 0.72), DT_RIGHT);
                } else if e.can_revert() {
                    let rev_lbl = t!("Вернуть", "Revert", ja: "元に戻す", zh: "撤销此项", tw: "復原此項", ko: "되돌리기");
                    SelectObject(dc, f_chip);
                    let mut rr = rc(0, 0, 0, 0);
                    DrawTextW(dc, w(rev_lbl).as_ptr(), -1, &mut rr, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX);
                    let bw = (rr.right + sc(26)).max(sc(74));
                    let rev_r = rc((inner_r - bw).max(inner_l + sc(80)), btn_top, inner_r, btn_bot);
                    let is_hot = hot == Some(Hit::Revert(e.id));
                    let rev_bg = if is_hot { mix(body_col, base_col, 0.28) } else { mix(body_col, base_col, 0.14) };
                    let rev_brd = if is_hot { base_col } else { mix(pal().line, base_col, 0.55) };
                    fill(dc, rev_r, rev_brd, sc(5));
                    fill(dc, rc(rev_r.left + 1, rev_r.top + 1, rev_r.right - 1, rev_r.bottom - 1), rev_bg, sc(4));
                    SelectObject(dc, f_ico_sm);
                    text(dc, "\u{E7A7}", rc(rev_r.left + sc(5), rev_r.top, rev_r.left + sc(21), rev_r.bottom), base_col, DT_CENTER);
                    SelectObject(dc, f_chip);
                    text(dc, rev_lbl, rc(rev_r.left + sc(18), rev_r.top, rev_r.right - sc(4), rev_r.bottom), if is_hot { pal().text } else { mix(pal().text, base_col, 0.22) }, DT_CENTER);
                    if rev_r.bottom > view_r.top && rev_r.top < view_r.bottom {
                        hits.push((rev_r, Hit::Revert(e.id)));
                    }
                } else {
                    SelectObject(dc, f_small);
                    let na_lbl = t!("Нельзя вернуть", "Not revertible", ja: "復元不可", zh: "不可撤销");
                    text(dc, na_lbl, rc(inner_r - sc(100), btn_top, inner_r, btn_bot), mix(bg, pal().dim, 0.7), DT_RIGHT);
                }
            }

            y += card_h + card_gap;
        }

        // Crisp slim scrollbar thumb when scrollable
        if max_s > 0 {
            let sb_w = sc(5).max(4);
            let sb_l = cr.right - sb_w - sc(4);
            let track = rc(sb_l, view_r.top + sc(6), sb_l + sb_w, view_r.bottom - sc(6));
            let track_h = (track.bottom - track.top).max(1);
            let thumb_h = ((view_h as f32 / total_h as f32) * track_h as f32).round() as i32;
            let thumb_h = thumb_h.clamp(sc(28), track_h);
            let thumb_top = track.top + ((scroll as f32 / max_s as f32) * (track_h - thumb_h) as f32).round() as i32;
            let thumb = rc(track.left, thumb_top, track.right, thumb_top + thumb_h);
            let thumb_col = if SCROLL_DRAG.get().is_some() { pal().accent } else { mix(bg, pal().dim, 0.55) };
            fill(dc, thumb, thumb_col, sb_w);
            SB_TRACK.set(track);
            SB_THUMB.set(thumb);
        } else {
            SB_TRACK.set(rc(0, 0, 0, 0));
            SB_THUMB.set(rc(0, 0, 0, 0));
        }
    }

    RestoreDC(dc, saved);
    // ---------- Bottom-only vertical resize grip bar ----------
    let grip_active = RESIZE_HOT.get() || RESIZE_DRAG.get().is_some();
    let grip_top = (cr.bottom - grip_h).max(body_top);
    fill_rect_solid(dc, &rc(1, grip_top, cr.right - 1, cr.bottom - 1), bg);
    fill_rect_solid(dc, &rc(1, grip_top, cr.right - 1, grip_top + 1), mix(bg, pal().line, 0.75));
    let pill_w = sc(38);
    let pill_h = sc(3).max(2);
    let pill_x = (cr.right - pill_w) / 2;
    let pill_y = grip_top + (grip_h - pill_h) / 2;
    let pill_col = if grip_active { pal().accent } else { mix(bg, pal().dim, 0.48) };
    fill(dc, rc(pill_x, pill_y, pill_x + pill_w, pill_y + pill_h), pill_col, pill_h);
    HITS.set(hits);
    FRAME.with(|f| f.show(wdc, &cr));
    SelectObject(dc, of);
    EndPaint(h, &ps);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::store::{EntryPayload, build_entry};

    #[test]
    fn card_colors_match_toolbar_command_icon_colors() {
        for light in [false, true] {
            assert_eq!(op_color(OpKind::Move, light), cmd_color(0, light));
            assert_eq!(op_color(OpKind::Copy, light), cmd_color(1, light));
            assert_eq!(op_color(OpKind::Create, light), cmd_color(2, light));
            assert_eq!(op_color(OpKind::Rename, light), cmd_color(3, light));
            assert_eq!(op_color(OpKind::BatchRename, light), cmd_color(3, light));
            assert_eq!(op_color(OpKind::Delete, light), cmd_color(4, light));
            assert_eq!(op_color(OpKind::PermanentDelete, light), cmd_color(4, light));
        }
    }

    #[test]
    fn card_lines_format_rename_and_move_diffs_clearly() {
        let e = build_entry(
            OpKind::Rename,
            EntryPayload::Rename {
                from: PathBuf::from(r"D:\Photos\IMG_001.jpg"),
                to: PathBuf::from(r"D:\Photos\cover.jpg"),
            },
        );
        let (l1, l2) = card_lines(&e);
        assert!(l1.contains("IMG_001.jpg") && l1.contains("cover.jpg") && l1.contains('\u{2192}'));
        assert_eq!(l2, r"D:\Photos");
    }
}
