//! Win32 floating popup (`RxPalette`) and embedded search input for the `Ctrl+K` Quick Jump Command Palette.
#![allow(unsafe_op_in_unsafe_fn)]

use super::*;
use std::cell::Cell;
use windows_sys::Win32::{
    Graphics::Gdi::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::Input::KeyboardAndMouse::*,
};
use winrust_common::style::{mix, ui_face};

const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_IME_STARTCOMPOSITION: u32 = 0x010D;
const WM_IME_ENDCOMPOSITION: u32 = 0x010E;
const EDIT_ID: usize = 801;

thread_local! {
    static EDIT_OLD: Cell<isize> = const { Cell::new(0) };
    static EDIT_BRUSH: Cell<isize> = const { Cell::new(0) };
    static EDIT_FONT: Cell<isize> = const { Cell::new(0) };
    static IME_ACTIVE: Cell<bool> = const { Cell::new(false) };
}

pub(super) unsafe fn ensure_popup(parent: HWND) -> HWND {
    let cur = window();
    if !cur.is_null() && IsWindow(cur) != 0 {
        return cur;
    }
    let inst = GetModuleHandleW(ptr::null());
    let hw = CreateWindowExW(
        WS_EX_TOOLWINDOW,
        w("RxPalette").as_ptr(),
        ptr::null(),
        WS_POPUP | WS_CLIPCHILDREN,
        0,
        0,
        ui::sc(PALETTE_W_DIP),
        ui::sc(PALETTE_MAX_H_DIP),
        parent,
        0 as _,
        inst,
        ptr::null(),
    );
    if hw.is_null() {
        return ptr::null_mut();
    }
    ui::dark_title(hw);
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
        EDIT_OLD.set(old);
        apply_font();
    }
    hw
}

unsafe fn apply_font() {
    let e = edit_window();
    if e.is_null() {
        return;
    }
    let f = ui::font(14, 400, ui_face());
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
    apply_font();
    let hw = window();
    if !hw.is_null() && IsWindow(hw) != 0 {
        ui::dark_title(hw);
        layout_edit(hw);
        if is_open() {
            InvalidateRect(hw, ptr::null(), 0);
        }
    }
}

pub(super) unsafe fn layout_edit(hw: HWND) {
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(hw, &mut cr);
    let e = edit_window();
    if e.is_null() || cr.right <= 0 {
        return;
    }
    let hdr_h = ui::sc(paint::HEADER_H_DIP);
    let eh = ui::sc(22);
    let ey = (hdr_h - eh) / 2;
    let ex = ui::sc(42);
    let er = cr.right - ui::sc(78);
    MoveWindow(e, ex, ey, (er - ex).max(40), eh, 1);
}

fn clamp_scroll(scroll: i32, count: usize, view_h: i32) -> i32 {
    let total_h = count as i32 * paint::row_h_px() + ui::sc(8);
    scroll.clamp(0, (total_h - view_h).max(0))
}

unsafe fn ensure_selected_visible(hw: HWND) {
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(hw, &mut cr);
    let view_h = (paint::list_bottom_px(cr.bottom) - paint::list_top_px()).max(1);
    let rh = paint::row_h_px();
    let count = FILTERED.with_borrow(Vec::len);
    let sel = SELECTED.get().min(count.saturating_sub(1));
    let top = sel as i32 * rh;
    let bot = top + rh + ui::sc(8);
    let mut s = SCROLL.get();
    if bot > s + view_h {
        s = bot - view_h;
    }
    if top < s {
        s = top;
    }
    SCROLL.set(clamp_scroll(s, count, view_h));
}

unsafe fn step_selection(hw: HWND, delta: i32) {
    let count = FILTERED.with_borrow(Vec::len);
    if count == 0 {
        return;
    }
    let cur = SELECTED.get() as i32;
    let next = (cur + delta).rem_euclid(count as i32) as usize;
    SELECTED.set(next);
    ensure_selected_visible(hw);
    InvalidateRect(hw, ptr::null(), 0);
}

unsafe fn row_at_y(hw: HWND, y: i32) -> Option<usize> {
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(hw, &mut cr);
    let top = paint::list_top_px();
    let bot = paint::list_bottom_px(cr.bottom);
    if y < top || y >= bot {
        return None;
    }
    let rel = y - top - ui::sc(4) + SCROLL.get();
    if rel < 0 {
        return None;
    }
    let idx = (rel / paint::row_h_px()) as usize;
    let count = FILTERED.with_borrow(Vec::len);
    (idx < count).then_some(idx)
}

unsafe extern "system" fn edit_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_IME_STARTCOMPOSITION => {
            IME_ACTIVE.set(true);
            InvalidateRect(h, ptr::null(), 1);
        }
        WM_IME_ENDCOMPOSITION | WM_KILLFOCUS => {
            IME_ACTIVE.set(false);
            InvalidateRect(h, ptr::null(), 1);
        }
        WM_MOUSEWHEEL => {
            let parent = GetParent(h);
            if !parent.is_null() {
                return SendMessageW(parent, m, wp, lp);
            }
        }
        WM_KEYDOWN => {
            let parent = GetParent(h);
            let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
            let shift = GetKeyState(VK_SHIFT as i32) < 0;
            match wp as u32 {
                0x41 /* 'A' */ if ctrl => {
                    SendMessageW(h, EM_SETSEL, 0, -1);
                    return 0;
                }
                0x1B /* VK_ESCAPE */ => {
                    hide(true);
                    return 0;
                }
                0x4B /* 'K' */ if ctrl => {
                    hide(true);
                    return 0;
                }
                0x26 /* VK_UP */ => {
                    step_selection(parent, -1);
                    return 0;
                }
                0x28 /* VK_DOWN */ => {
                    step_selection(parent, 1);
                    return 0;
                }
                0x09 /* VK_TAB */ => {
                    step_selection(parent, if shift { -1 } else { 1 });
                    return 0;
                }
                0x21 /* VK_PRIOR */ => {
                    step_selection(parent, -6);
                    return 0;
                }
                0x22 /* VK_NEXT */ => {
                    step_selection(parent, 6);
                    return 0;
                }
                0x0D /* VK_RETURN */ => {
                    execute_selected(ctrl);
                    return 0;
                }
                _ => {}
            }
        }
        WM_CHAR if matches!(wp, 0x01 | 0x09 | 0x0A | 0x0D | 0x1B) => {
            return 0; // suppress beep
        }
        WM_PAINT => {
            let old = EDIT_OLD.get();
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
                        "Перейти к папке, вкладке или команде (> команды)…",
                        "Jump to folder, tab, favorite, or > command…",
                        ar: "الانتقال إلى مجلد أو تبويب أو أمر (> للأوامر)…",
                        ja: "フォルダー・お気に入り・タブを検索（> でコマンド）…",
                        pt: "Ir para pasta, aba, favorito ou > comando…",
                        zh: "跳转到文件夹、收藏、标签页（输入 > 执行命令）…",
                        cs: "Přejít na složku, kartu, oblíbené nebo > příkaz…",
                        es: "Ir a carpeta, pestaña, favorito o > comando…",
                        de: "Zu Ordner, Tab, Favorit oder > Befehl springen…",
                        fr: "Aller au dossier, onglet, favori ou > commande…",
                        tr: "Klasöre, sekmeye, favoriye veya > komuta git…",
                        tw: "跳至資料夾、我的最愛、分頁（> 執行命令）…",
                        ko: "폴더, 즐겨찾기, 탭으로 이동(> 명령)…",
                        uk: "Перейти до теки, вкладки або команди (> команди)…",
                        pl: "Przejdź do folderu, karty, ulubionych lub > polecenia…"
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
    let old = EDIT_OLD.get();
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

pub(crate) unsafe extern "system" fn proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_ERASEBKGND => 1,
        WM_SIZE => {
            layout_edit(h);
            InvalidateRect(h, ptr::null(), 0);
            0
        }
        WM_PAINT => {
            paint::paint(h);
            0
        }
        WM_CTLCOLOREDIT => {
            let dc = wp as HDC;
            let light = winrust_common::style::style().light();
            let bg = if light { ui::pal().bg } else { mix(ui::pal().bg, 0, 0.04) };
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
                let query = if !e.is_null() {
                    let len = GetWindowTextLengthW(e) as usize;
                    let mut buf = vec![0u16; len + 1];
                    GetWindowTextW(e, buf.as_mut_ptr(), buf.len() as i32);
                    String::from_utf16_lossy(&buf[..len])
                } else {
                    String::new()
                };
                update_query(&query);
                InvalidateRect(h, ptr::null(), 0);
                return 0;
            }
            0
        }
        WM_ACTIVATE => {
            if (wp & 0xFFFF) == WA_INACTIVE as usize && !OPENING.get() {
                hide(false);
            }
            0
        }
        WM_MOUSEMOVE => {
            let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
            let next = row_at_y(h, y);
            if HOT_ROW.replace(next) != next {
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
            if HOT_ROW.replace(None).is_some() {
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        WM_SETCURSOR => {
            if HOT_ROW.get().is_some() {
                SetCursor(LoadCursorW(ptr::null_mut(), IDC_HAND));
                return 1;
            }
            DefWindowProcW(h, m, wp, lp)
        }
        WM_LBUTTONDOWN => {
            let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
            if let Some(idx) = row_at_y(h, y) {
                SELECTED.set(idx);
                let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
                execute_selected(ctrl);
            }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp >> 16) & 0xFFFF) as i16 as i32;
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(h, &mut cr);
            let view_h = (paint::list_bottom_px(cr.bottom) - paint::list_top_px()).max(1);
            let count = FILTERED.with_borrow(Vec::len);
            let step = paint::row_h_px() * 2;
            let next = clamp_scroll(SCROLL.get() - (delta * step) / 120, count, view_h);
            if SCROLL.replace(next) != next {
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}
