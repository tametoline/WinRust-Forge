//! Win32 child window (`RxFilterBar`) and embedded borderless `EDIT` control for the instant in-folder filter bar.
#![allow(unsafe_op_in_unsafe_fn)]

use super::*;
use std::cell::Cell;
use windows_sys::Win32::{
    Graphics::Gdi::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::Input::KeyboardAndMouse::*,
};
use winrust_common::style::{icon_face, mix, rgb, ui_face};

const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_IME_STARTCOMPOSITION: u32 = 0x010D;
const WM_IME_ENDCOMPOSITION: u32 = 0x010E;
const EDIT_ID: usize = 701;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    ChipMark,
    ChipFolder,
    ChipImage,
    ChipVideo,
    ChipAudio,
    ChipDoc,
    ClearEdit,
    ClearAll,
}

thread_local! {
    static EDIT_OLD_PROC: Cell<isize> = const { Cell::new(0) };
    static EDIT_BRUSH: Cell<isize> = const { Cell::new(0) };
    static EDIT_FONT: Cell<isize> = const { Cell::new(0) };
    static HOT: Cell<Option<Hit>> = const { Cell::new(None) };
    static HITS: RefCell<Vec<(RECT, Hit)>> = const { RefCell::new(Vec::new()) };
    static PILL_RECT: Cell<RECT> = const { Cell::new(RECT { left: 0, top: 0, right: 0, bottom: 0 }) };
    static EDIT_FOCUSED: Cell<bool> = const { Cell::new(false) };
    static IME_ACTIVE: Cell<bool> = const { Cell::new(false) };
}

pub(super) unsafe fn ensure_window(main: HWND) -> HWND {
    let cur = window();
    if !cur.is_null() && IsWindow(cur) != 0 {
        return cur;
    }
    let inst = GetModuleHandleW(ptr::null());
    let hw = CreateWindowExW(
        0,
        w("RxFilterBar").as_ptr(),
        ptr::null(),
        WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
        0,
        0,
        0,
        0,
        main,
        0 as _,
        inst,
        ptr::null(),
    );
    if hw.is_null() {
        return ptr::null_mut();
    }
    WND.set(hw as isize);
    let edit = CreateWindowExW(
        0,
        w("EDIT").as_ptr(),
        ptr::null(),
        WS_CHILD | WS_VISIBLE | ES_AUTOHSCROLL as u32,
        0,
        0,
        0,
        0,
        hw,
        EDIT_ID as _,
        inst,
        ptr::null(),
    );
    if !edit.is_null() {
        EDIT.set(edit as isize);
        let old = SetWindowLongPtrW(edit, GWLP_WNDPROC, edit_proc as *const () as isize);
        EDIT_OLD_PROC.set(old);
        apply_edit_font();
    }
    hw
}

unsafe fn apply_edit_font() {
    let e = edit_window();
    if e.is_null() {
        return;
    }
    let f = ui::font(13, 400, ui_face());
    SendMessageW(e, WM_SETFONT, f as usize, 1);
    let old = EDIT_FONT.replace(f);
    if old != 0 {
        DeleteObject(old as HGDIOBJ);
    }
}

pub(super) unsafe fn restyle() {
    let old_b = EDIT_BRUSH.replace(0);
    if old_b != 0 {
        DeleteObject(old_b as HGDIOBJ);
    }
    apply_edit_font();
    let hw = window();
    if !hw.is_null() {
        layout_edit(hw);
        InvalidateRect(hw, ptr::null(), 0);
    }
}

pub(super) fn edit_is_empty() -> bool {
    let e = edit_window();
    if e.is_null() {
        return true;
    }
    unsafe { GetWindowTextLengthW(e) == 0 }
}

pub(super) unsafe fn set_edit_text(s: &str) {
    let e = edit_window();
    if e.is_null() {
        return;
    }
    SUPPRESS_EN.set(true);
    SetWindowTextW(e, w(s).as_ptr());
    SUPPRESS_EN.set(false);
}

pub(super) unsafe fn focus_edit() {
    let e = edit_window();
    if !e.is_null() {
        SetFocus(e);
        SendMessageW(e, EM_SETSEL, 0, -1);
    }
}

fn pill_width(cw: i32) -> i32 {
    let max_w = ui::sc(250);
    let min_w = ui::sc(120);
    ((cw * 32) / 100).clamp(min_w, max_w).min((cw - ui::sc(24)).max(min_w))
}

unsafe fn layout_edit(hw: HWND) {
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(hw, &mut cr);
    let (cw, ch) = (cr.right, cr.bottom);
    if cw <= 0 || ch <= 0 {
        return;
    }
    let pw = pill_width(cw);
    let py = ui::sc(4);
    let pill = ui::rc(ui::sc(10), py, ui::sc(10) + pw, (ch - py).max(py + ui::sc(20)));
    PILL_RECT.set(pill);
    let e = edit_window();
    if !e.is_null() {
        let has_txt = !edit_is_empty();
        let ex = pill.left + ui::sc(26);
        let er = pill.right - ui::sc(if has_txt { 24 } else { 8 });
        let eh = ui::sc(18);
        let ey = (pill.top + pill.bottom - eh) / 2;
        MoveWindow(e, ex, ey, (er - ex).max(16), eh, 1);
    }
}

unsafe extern "system" fn edit_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_IME_STARTCOMPOSITION => {
            IME_ACTIVE.set(true);
            InvalidateRect(h, ptr::null(), 1);
        }
        WM_IME_ENDCOMPOSITION => {
            IME_ACTIVE.set(false);
            InvalidateRect(h, ptr::null(), 1);
        }
        WM_SETFOCUS => {
            EDIT_FOCUSED.set(true);
            let p = GetParent(h);
            if !p.is_null() { InvalidateRect(p, ptr::null(), 0); }
        }
        WM_KILLFOCUS => {
            EDIT_FOCUSED.set(false);
            IME_ACTIVE.set(false);
            let p = GetParent(h);
            if !p.is_null() { InvalidateRect(p, ptr::null(), 0); }
        }
        WM_KEYDOWN => {
            let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
            match wp as u32 {
                0x41 /* 'A' */ if ctrl => {
                    SendMessageW(h, EM_SETSEL, 0, -1);
                    return 0;
                }
                0x1B /* VK_ESCAPE */ => {
                    let main = OWNER.get() as HWND;
                    clear_and_restore(main, true);
                    return 0;
                }
                0x0D /* VK_RETURN */ | 0x28 /* VK_DOWN */ => {
                    focus_active_list();
                    return 0;
                }
                _ => {}
            }
        }
        WM_CHAR if matches!(wp, 0x01 | 0x0D | 0x1B) => {
            // Suppress system beep for Ctrl+A / Esc / Enter in single-line edit
            return 0;
        }
        WM_PAINT => {
            let old = EDIT_OLD_PROC.get();
            let res = if old != 0 {
                CallWindowProcW(
                    Some(std::mem::transmute::<isize, unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>(old)),
                    h,
                    m,
                    wp,
                    lp,
                )
            } else {
                DefWindowProcW(h, m, wp, lp)
            };
            if GetWindowTextLengthW(h) == 0 && !IME_ACTIVE.get() {
                let dc = GetDC(h);
                if !dc.is_null() {
                    let mut rc: RECT = std::mem::zeroed();
                    GetClientRect(h, &mut rc);
                    let f = EDIT_FONT.get() as HFONT;
                    let old_f = if !f.is_null() { SelectObject(dc, f as HGDIOBJ) } else { ptr::null_mut() };
                    SetBkMode(dc, TRANSPARENT as i32);
                    let ph = t!(
                        "Фильтр папки… (Ctrl+Shift+F)",
                        "Filter folder… (Ctrl+Shift+F)",
                        ar: "تصفية المجلد… (Ctrl+Shift+F)",
                        ja: "フォルダー内を絞り込み… (Ctrl+Shift+F)",
                        pt: "Filtrar pasta… (Ctrl+Shift+F)",
                        zh: "筛选当前文件夹… (Ctrl+Shift+F)",
                        cs: "Filtrovat složku… (Ctrl+Shift+F)",
                        es: "Filtrar carpeta… (Ctrl+Shift+F)",
                        de: "Ordner filtern… (Ctrl+Shift+F)",
                        fr: "Filtrer le dossier… (Ctrl+Shift+F)",
                        tr: "Klasörü filtrele… (Ctrl+Shift+F)",
                        tw: "篩選資料夾… (Ctrl+Shift+F)",
                        ko: "폴더 내 필터… (Ctrl+Shift+F)",
                        uk: "Фільтр теки… (Ctrl+Shift+F)",
                        pl: "Filtruj folder… (Ctrl+Shift+F)"
                    );
                    ui::text(dc, ph, ui::rc(rc.left + 1, rc.top, rc.right, rc.bottom), ui::pal().dim, DT_LEFT);
                    if !old_f.is_null() { SelectObject(dc, old_f); }
                    ReleaseDC(h, dc);
                }
            }
            return res;
        }
        _ => {}
    }
    let old = EDIT_OLD_PROC.get();
    if old != 0 {
        CallWindowProcW(
            Some(std::mem::transmute::<isize, unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>(old)),
            h,
            m,
            wp,
            lp,
        )
    } else {
        DefWindowProcW(h, m, wp, lp)
    }
}

fn hit_at(pt: POINT) -> Option<Hit> {
    HITS.with_borrow(|list| {
        list.iter()
            .rev()
            .find(|(r, _)| pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom)
            .map(|(_, h)| *h)
    })
}

unsafe fn paint(hw: HWND) {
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
    let bg = pal.bg;
    ui::fill_rect_solid(dc, &cr, bg);
    winrust_common::style::backdrop(dc, cr, ui::sc(100) as f32 / 100.0);
    // Crisp 1px bottom hairline separating filter bar from file list / column headers
    ui::fill_rect_solid(dc, &ui::rc(0, ch - 1, cw, ch), pal.line);

    let f_ui = ui::font(12, 400, ui_face()) as HFONT;
    let f_bold = ui::font(12, 600, ui_face()) as HFONT;
    let f_ico = ui::font(12, 400, icon_face()) as HFONT;
    let old_f = SelectObject(dc, f_ui);
    SetBkMode(dc, TRANSPARENT as i32);

    let spec = SPEC.with_borrow(Clone::clone);
    let hot = HOT.get();
    let focused = EDIT_FOCUSED.get();
    let mut hits: Vec<(RECT, Hit)> = Vec::with_capacity(8);

    // 1. Search / Filter input pill
    let pw = pill_width(cw);
    let py = ui::sc(4);
    let pill = ui::rc(ui::sc(10), py, ui::sc(10) + pw, (ch - py).max(py + ui::sc(20)));
    PILL_RECT.set(pill);
    let border_c = if focused { pal.accent } else if !spec.query.trim().is_empty() { mix(pal.line, pal.accent, 0.55) } else { pal.line };
    ui::fill(dc, pill, border_c, ui::sc(12));
    ui::fill(dc, ui::rc(pill.left + 1, pill.top + 1, pill.right - 1, pill.bottom - 1), ui::pill(), ui::sc(11));

    // Filter icon inside left of pill
    SelectObject(dc, f_ico);
    let icon_c = if focused || !spec.query.trim().is_empty() { pal.accent } else { pal.dim };
    ui::text(dc, "\u{E71C}", ui::rc(pill.left + ui::sc(7), pill.top, pill.left + ui::sc(24), pill.bottom), icon_c, DT_CENTER);

    // Placeholder text when Edit is empty (note: painted on parent behind/next to Edit; we also keep Edit transparent/matching pill)
    // Inline clear '×' inside pill right when query is non-empty
    if !spec.query.is_empty() {
        let clr_r = ui::rc(pill.right - ui::sc(22), pill.top + ui::sc(3), pill.right - ui::sc(4), pill.bottom - ui::sc(3));
        if hot == Some(Hit::ClearEdit) {
            ui::fill(dc, clr_r, mix(ui::pill(), pal.text, 0.12), ui::sc(6));
        }
        SelectObject(dc, f_ico);
        ui::text(dc, "\u{E711}", clr_r, if hot == Some(Hit::ClearEdit) { pal.text } else { pal.dim }, DT_CENTER);
        hits.push((clr_r, Hit::ClearEdit));
    }

    // 2. Right-side active match count + Reset button (compute reserved right edge first)
    let mut right_limit = cw - ui::sc(10);
    if spec.is_active() {
        let clr_all_w = ui::sc(24);
        let clr_all = ui::rc(right_limit - clr_all_w, py + ui::sc(1), right_limit, ch - py - ui::sc(1));
        if hot == Some(Hit::ClearAll) {
            ui::fill(dc, clr_all, mix(bg, pal.text, 0.12), ui::sc(6));
        }
        SelectObject(dc, f_ico);
        ui::text(dc, "\u{E711}", clr_all, if hot == Some(Hit::ClearAll) { pal.text } else { pal.dim }, DT_CENTER);
        hits.push((clr_all, Hit::ClearAll));
        right_limit = clr_all.left - ui::sc(4);

        let (shown, total) = COUNTS.get();
        let count_s = format!("{shown} / {total}");
        SelectObject(dc, f_ui);
        let cw_txt = ui::label_width(dc, &count_s) + ui::sc(12);
        let cnt_r = ui::rc(right_limit - cw_txt, py + ui::sc(2), right_limit, ch - py - ui::sc(2));
        if cnt_r.left > pill.right + ui::sc(16) {
            ui::fill(dc, cnt_r, mix(bg, pal.text, if light { 0.06 } else { 0.07 }), ui::sc(10));
            ui::text(dc, &count_s, cnt_r, pal.dim, DT_CENTER);
            right_limit = cnt_r.left - ui::sc(8);
        }
    }

    // 3. Toggleable filter chips with per-category icon & active colors:
    //    [◆ マーク] [フォルダー] [画像] [動画] [音声] [書類]
    let blue_mark = if light { rgb(0, 112, 224) } else { rgb(56, 160, 255) };
    let col_folder = if light { rgb(196, 132, 0) } else { rgb(245, 198, 72) };
    let col_image = if light { rgb(16, 138, 78) } else { rgb(66, 214, 138) };
    let col_video = if light { rgb(124, 77, 255) } else { rgb(180, 136, 255) };
    let col_audio = if light { rgb(214, 51, 92) } else { rgb(255, 112, 148) };
    let col_doc = if light { rgb(0, 122, 184) } else { rgb(76, 201, 240) };

    let mut chips: Vec<(Hit, bool, bool, u32, &'static str, &'static str)> = Vec::with_capacity(6);
    if marks::on() {
        chips.push((
            Hit::ChipMark,
            spec.marked_only,
            true,
            blue_mark,
            "",
            t!("Метка", "Marked", ar: "معلّم", ja: "マーク", pt: "Marcado", zh: "标记", cs: "Označené", es: "Marcado", de: "Markiert", fr: "Marqué", tr: "İşaretli", tw: "標記", ko: "마크", uk: "Мітка", pl: "Oznaczone"),
        ));
    }
    chips.push((
        Hit::ChipFolder,
        (spec.kinds & KIND_FOLDER) != 0,
        false,
        col_folder,
        "\u{E8B7}",
        t!("Папки", "Folders", ar: "المجلدات", ja: "フォルダー", pt: "Pastas", zh: "文件夹", cs: "Složky", es: "Carpetas", de: "Ordner", fr: "Dossiers", tr: "Klasörler", tw: "資料夾", ko: "폴더", uk: "Теки", pl: "Foldery"),
    ));
    chips.push((
        Hit::ChipImage,
        (spec.kinds & KIND_IMAGE) != 0,
        false,
        col_image,
        "\u{EB9F}",
        t!("Изображения", "Images", ar: "الصور", ja: "画像", pt: "Imagens", zh: "图片", cs: "Obrázky", es: "Imágenes", de: "Bilder", fr: "Images", tr: "Görüntüler", tw: "圖片", ko: "이미지", uk: "Зображення", pl: "Obrazy"),
    ));
    chips.push((
        Hit::ChipVideo,
        (spec.kinds & KIND_VIDEO) != 0,
        false,
        col_video,
        "\u{E714}",
        t!("Видео", "Video", ar: "فيديو", ja: "動画", pt: "Vídeo", zh: "视频", cs: "Video", es: "Vídeo", de: "Video", fr: "Vidéo", tr: "Video", tw: "影片", ko: "비디오", uk: "Відео", pl: "Wideo"),
    ));
    chips.push((
        Hit::ChipAudio,
        (spec.kinds & KIND_AUDIO) != 0,
        false,
        col_audio,
        "\u{E8D6}",
        t!("Аудио", "Audio", ar: "صوت", ja: "音声", pt: "Áudio", zh: "音频", cs: "Zvuk", es: "Audio", de: "Audio", fr: "Audio", tr: "Ses", tw: "音訊", ko: "오디오", uk: "Аудіо", pl: "Dźwięk"),
    ));
    chips.push((
        Hit::ChipDoc,
        (spec.kinds & KIND_DOC) != 0,
        false,
        col_doc,
        "\u{E8A5}",
        t!("Документы", "Docs", ar: "مستندات", ja: "書類", pt: "Docs", zh: "文档", cs: "Dokumenty", es: "Docs", de: "Dokumente", fr: "Docs", tr: "Belgeler", tw: "文件", ko: "문서", uk: "Документи", pl: "Dokumenty"),
    ));

    let mut cx = pill.right + ui::sc(10);
    let chip_top = py + ui::sc(1);
    let chip_bot = (ch - py - ui::sc(1)).max(chip_top + ui::sc(18));

    for (hit_id, active, is_diamond, accent_c, glyph, lbl) in chips {
        SelectObject(dc, if active { f_bold } else { f_ui });
        let txt_w = ui::label_width(dc, lbl);
        let icon_w = if is_diamond { ui::sc(14) } else { ui::sc(15) };
        let chip_w = ui::sc(14) + icon_w + txt_w;
        if cx + chip_w > right_limit {
            break;
        }
        let r = ui::rc(cx, chip_top, cx + chip_w, chip_bot);
        let is_hot = hot == Some(hit_id);
        let chip_bg = if active {
            let bdr = mix(bg, accent_c, if light { 0.85 } else { 0.78 });
            let fill_c = mix(bg, accent_c, if light { 0.16 } else { 0.24 });
            let inner = ui::rc(r.left + 1, r.top + 1, r.right - 1, r.bottom - 1);
            ui::fill(dc, r, bdr, ui::sc(12));
            ui::fill(dc, inner, fill_c, ui::sc(11));
            fill_c
        } else if is_hot {
            let fill_c = mix(bg, pal.text, if light { 0.08 } else { 0.09 });
            ui::fill(dc, r, fill_c, ui::sc(12));
            fill_c
        } else {
            let idle_bdr = mix(bg, pal.line, 0.85);
            let fill_c = mix(bg, pal.text, 0.025);
            ui::fill(dc, r, idle_bdr, ui::sc(12));
            ui::fill(dc, ui::rc(r.left + 1, r.top + 1, r.right - 1, r.bottom - 1), fill_c, ui::sc(11));
            fill_c
        };

        let mid_y = (r.top + r.bottom) as f32 * 0.5;
        if is_diamond {
            let dcx = (r.left + ui::sc(12)) as f32;
            let rad = (ui::sc(100) as f32 / 100.0) * 4.2;
            marks::draw_diamond(dc, dcx, mid_y, rad, true, is_hot || active, chip_bg);
        } else {
            SelectObject(dc, f_ico);
            // Idle: icon carries its signature color; Pressed: both chip highlight & vivid icon match that color.
            let gc = if active {
                accent_c
            } else if is_hot {
                mix(accent_c, pal.text, if light { 0.0 } else { 0.12 })
            } else {
                mix(accent_c, pal.dim, if light { 0.12 } else { 0.16 })
            };
            ui::text(dc, glyph, ui::rc(r.left + ui::sc(6), r.top, r.left + ui::sc(21), r.bottom), gc, DT_CENTER);
        }

        SelectObject(dc, if active { f_bold } else { f_ui });
        let tc = if active { pal.text } else if is_hot { pal.text } else { mix(pal.dim, pal.text, 0.45) };
        ui::text(dc, lbl, ui::rc(r.left + ui::sc(6) + icon_w, r.top, r.right - ui::sc(6), r.bottom), tc, DT_LEFT);

        hits.push((r, hit_id));
        cx = r.right + ui::sc(6);
    }

    HITS.set(hits);

    SelectObject(dc, old_f);
    DeleteObject(f_ui as HGDIOBJ);
    DeleteObject(f_bold as HGDIOBJ);
    DeleteObject(f_ico as HGDIOBJ);

    BitBlt(wdc, 0, 0, cw, ch, dc, 0, 0, SRCCOPY);
    SelectObject(dc, old_bmp);
    DeleteObject(bmp as HGDIOBJ);
    DeleteDC(dc);
    EndPaint(hw, &ps);
}

pub(crate) unsafe extern "system" fn proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_ERASEBKGND => 1,
        WM_SIZE => {
            layout_edit(h);
            InvalidateRect(h, ptr::null(), 0);
            0
        }
        WM_PAINT => {
            paint(h);
            0
        }
        WM_CTLCOLOREDIT => {
            let dc = wp as HDC;
            let bg = ui::pill();
            SetTextColor(dc, ui::pal().text);
            SetBkColor(dc, bg);
            if EDIT_BRUSH.get() == 0 {
                EDIT_BRUSH.set(CreateSolidBrush(bg) as isize);
            }
            EDIT_BRUSH.get()
        }
        WM_COMMAND => {
            let id = wp & 0xFFFF;
            let code = ((wp >> 16) & 0xFFFF) as u32;
            if id == EDIT_ID && code == EN_CHANGE && !SUPPRESS_EN.get() {
                let e = edit_window();
                let text = if !e.is_null() {
                    let len = GetWindowTextLengthW(e) as usize;
                    let mut buf = vec![0u16; len + 1];
                    GetWindowTextW(e, buf.as_mut_ptr(), buf.len() as i32);
                    String::from_utf16_lossy(&buf[..len])
                } else {
                    String::new()
                };
                SPEC.with_borrow_mut(|s| s.query = text);
                layout_edit(h);
                let main = OWNER.get() as HWND;
                reapply(main);
                InvalidateRect(h, ptr::null(), 0);
                return 0;
            }
            0
        }
        WM_MOUSEMOVE => {
            let pt = POINT { x: (lp & 0xFFFF) as i16 as i32, y: ((lp >> 16) & 0xFFFF) as i16 as i32 };
            let next = hit_at(pt);
            if HOT.replace(next) != next {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: h,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut tme);
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        WM_MOUSELEAVE => {
            if HOT.replace(None).is_some() {
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        WM_SETCURSOR => {
            if HOT.get().is_some() {
                SetCursor(LoadCursorW(ptr::null_mut(), IDC_HAND));
                return 1;
            }
            DefWindowProcW(h, m, wp, lp)
        }
        WM_LBUTTONDOWN => {
            let pt = POINT { x: (lp & 0xFFFF) as i16 as i32, y: ((lp >> 16) & 0xFFFF) as i16 as i32 };
            let main = OWNER.get() as HWND;
            if let Some(hit) = hit_at(pt) {
                match hit {
                    Hit::ChipMark => SPEC.with_borrow_mut(|s| s.marked_only = !s.marked_only),
                    Hit::ChipFolder => SPEC.with_borrow_mut(|s| s.kinds ^= KIND_FOLDER),
                    Hit::ChipImage => SPEC.with_borrow_mut(|s| s.kinds ^= KIND_IMAGE),
                    Hit::ChipVideo => SPEC.with_borrow_mut(|s| s.kinds ^= KIND_VIDEO),
                    Hit::ChipAudio => SPEC.with_borrow_mut(|s| s.kinds ^= KIND_AUDIO),
                    Hit::ChipDoc => SPEC.with_borrow_mut(|s| s.kinds ^= KIND_DOC),
                    Hit::ClearEdit => {
                        SPEC.with_borrow_mut(|s| s.query.clear());
                        set_edit_text("");
                        layout_edit(h);
                    }
                    Hit::ClearAll => {
                        clear_and_restore(main, false);
                        return 0;
                    }
                }
                reapply(main);
                InvalidateRect(h, ptr::null(), 0);
                return 0;
            }
            let pr = PILL_RECT.get();
            if pt.x >= pr.left && pt.x < pr.right && pt.y >= pr.top && pt.y < pr.bottom {
                focus_edit();
            }
            0
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}
