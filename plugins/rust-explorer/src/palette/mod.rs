//! rust-explorer: `Ctrl+K` Quick Jump Command Palette (VS Code / Raycast-style floating launcher).
//!
//! - Zero startup cost: no HWND is created and no folder history is collected until `Ctrl+K` is pressed.
//! - Searches open tabs, Favorites (with real color dots), Quick Access pins, frequently visited folders
//!   (ranked by `folders.txt` decayed visit frequency), current subfolders, and built-in Explorer commands.
//! - Supports `Enter` (open / run), `Ctrl+Enter` (open folder in new tab), `>` prefix (commands only),
//!   `Esc` / click-outside auto-dismiss.
#![allow(unsafe_op_in_unsafe_fn)]

mod items;
mod paint;
mod wnd;

use std::{
    cell::{Cell, RefCell},
    ptr,
};

use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::{GetMonitorInfoW, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow},
    UI::{
        Input::KeyboardAndMouse::{SetActiveWindow, SetFocus},
        WindowsAndMessaging::{
            DestroyWindow, GetSystemMetrics, GetWindowRect, HWND_TOP, IsWindow, SM_CXSCREEN, SM_CYSCREEN,
            SW_HIDE, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowPos, SetWindowTextW, ShowWindow,
        },
    },
};

use crate::*;
use items::{CmdId, PaletteEntry, PaletteKind};

pub(crate) use wnd::proc;

pub(super) const PALETTE_W_DIP: i32 = 560;
pub(super) const PALETTE_MAX_H_DIP: i32 = 440;

thread_local! {
    pub(super) static WND: Cell<isize> = const { Cell::new(0) };
    pub(super) static EDIT: Cell<isize> = const { Cell::new(0) };
    pub(super) static OWNER: Cell<isize> = const { Cell::new(0) };
    pub(super) static OPEN: Cell<bool> = const { Cell::new(false) };
    pub(super) static OPENING: Cell<bool> = const { Cell::new(false) };
    pub(super) static SUPPRESS_EN: Cell<bool> = const { Cell::new(false) };
    pub(super) static ALL_ITEMS: RefCell<Vec<PaletteEntry>> = const { RefCell::new(Vec::new()) };
    pub(super) static FILTERED: RefCell<Vec<PaletteEntry>> = const { RefCell::new(Vec::new()) };
    pub(super) static SELECTED: Cell<usize> = const { Cell::new(0) };
    pub(super) static HOT_ROW: Cell<Option<usize>> = const { Cell::new(None) };
    pub(super) static SCROLL: Cell<i32> = const { Cell::new(0) };
}

pub(crate) fn is_open() -> bool {
    OPEN.get()
}

pub(crate) fn window() -> HWND {
    WND.get() as HWND
}

pub(super) fn edit_window() -> HWND {
    EDIT.get() as HWND
}

pub(crate) fn owns_hwnd(h: HWND) -> bool {
    !h.is_null() && (h == window() || h == edit_window())
}

pub(crate) unsafe fn close() {
    OPEN.set(false);
    let hw = window();
    WND.set(0);
    EDIT.set(0);
    OWNER.set(0);
    ALL_ITEMS.with_borrow_mut(Vec::clear);
    FILTERED.with_borrow_mut(Vec::clear);
    if !hw.is_null() && IsWindow(hw) != 0 {
        DestroyWindow(hw);
    }
}

pub(crate) unsafe fn restyle() {
    wnd::restyle();
}

pub(super) fn update_query(query: &str) {
    let next = ALL_ITEMS.with_borrow(|all| items::filter_entries(all, query));
    FILTERED.set(next);
    SELECTED.set(0);
    HOT_ROW.set(None);
    SCROLL.set(0);
}

pub(super) unsafe fn hide(refocus_owner: bool) {
    if !is_open() {
        return;
    }
    OPEN.set(false);
    HOT_ROW.set(None);
    let hw = window();
    if !hw.is_null() && IsWindow(hw) != 0 {
        ShowWindow(hw, SW_HIDE);
    }
    if refocus_owner {
        let owner = OWNER.get() as HWND;
        if !owner.is_null() && IsWindow(owner) != 0 {
            SetActiveWindow(owner);
            let target = if columns::is_visible() {
                columns::window()
            } else {
                ST.with(|c| c.try_borrow().map_or(ptr::null_mut(), |st| st.list))
            };
            if !target.is_null() {
                SetFocus(target);
            }
        }
    }
}

/// Pure placement centered horizontally near the upper portion of `owner_rect`, clamped inside `work`.
pub(super) fn palette_rect(owner_rect: RECT, want_w: i32, want_h: i32, work: RECT, margin: i32) -> RECT {
    let avail_w = (work.right - work.left - 2 * margin).max(280);
    let avail_h = (work.bottom - work.top - 2 * margin).max(200);
    let ww = want_w.min(avail_w);
    let wh = want_h.min(avail_h);
    let cx = (owner_rect.left + owner_rect.right) / 2;
    let min_x = work.left + margin;
    let max_x = (work.right - margin - ww).max(min_x);
    let x = (cx - ww / 2).clamp(min_x, max_x);
    let min_y = work.top + margin;
    let max_y = (work.bottom - margin - wh).max(min_y);
    let y = (owner_rect.top + ((owner_rect.bottom - owner_rect.top) / 7).clamp(48, 120)).clamp(min_y, max_y);
    RECT { left: x, top: y, right: x + ww, bottom: y + wh }
}

unsafe fn compute_rect(main: HWND) -> RECT {
    let mut wr: RECT = std::mem::zeroed();
    GetWindowRect(main, &mut wr);
    let mut mi: MONITORINFO = std::mem::zeroed();
    mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    let mon = MonitorFromWindow(main, MONITOR_DEFAULTTONEAREST);
    let work = if !mon.is_null() && GetMonitorInfoW(mon, &mut mi) != 0 {
        mi.rcWork
    } else {
        RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: GetSystemMetrics(SM_CYSCREEN) }
    };
    palette_rect(wr, ui::sc(PALETTE_W_DIP), ui::sc(PALETTE_MAX_H_DIP), work, ui::sc(12))
}

pub(crate) unsafe fn toggle(main: HWND) {
    if desk() || main.is_null() {
        return;
    }
    if is_open() {
        hide(true);
        return;
    }
    OWNER.set(main as isize);
    let hw = wnd::ensure_popup(main);
    if hw.is_null() {
        return;
    }
    let all = items::collect_all();
    let initial = items::filter_entries(&all, "");
    ALL_ITEMS.set(all);
    FILTERED.set(initial);
    SELECTED.set(0);
    HOT_ROW.set(None);
    SCROLL.set(0);

    let e = edit_window();
    if !e.is_null() {
        SUPPRESS_EN.set(true);
        SetWindowTextW(e, w("").as_ptr());
        SUPPRESS_EN.set(false);
    }

    let r = compute_rect(main);
    ui::dark_title(hw);
    OPENING.set(true);
    OPEN.set(true);
    SetWindowPos(
        hw,
        HWND_TOP,
        r.left,
        r.top,
        r.right - r.left,
        r.bottom - r.top,
        SWP_SHOWWINDOW,
    );
    wnd::layout_edit(hw);
    SetForegroundWindow(hw);
    SetActiveWindow(hw);
    if !e.is_null() {
        SetFocus(e);
    }
    OPENING.set(false);
    InvalidateRect(hw, ptr::null(), 0);
}

pub(super) unsafe fn execute_selected(new_tab: bool) {
    let picked = FILTERED.with_borrow(|list| list.get(SELECTED.get()).cloned());
    let main = OWNER.get() as HWND;
    hide(true);
    let Some(entry) = picked else { return };
    if main.is_null() || IsWindow(main) == 0 {
        return;
    }
    match entry.kind {
        PaletteKind::Tab(idx) => {
            tab_select(main, idx);
        }
        PaletteKind::Favorite(p, _)
        | PaletteKind::QuickAccess(p)
        | PaletteKind::Subfolder(p)
        | PaletteKind::Frequent(p) => {
            if is_bin(&p) {
                if let Ok(exe) = std::env::current_exe() {
                    let _ = std::process::Command::new(exe).arg("--bin").spawn();
                }
            } else if new_tab {
                tab_open_front(main, p, || {});
            } else if this_pc(&p) || is_home(&p) {
                load(main, p);
            } else {
                go(main, p);
            }
        }
        PaletteKind::Command(cmd) => match cmd {
            CmdId::NewTab => tab_new(main),
            CmdId::ToggleFilterBar => filter::toggle_bar(main),
            CmdId::OpenHistory => history::toggle(main),
            CmdId::ToggleMarks => marks::toggle_enabled(main),
            CmdId::ToggleHidden => {
                toggle_show_hidden();
                reload_kept(main);
            }
            CmdId::ViewDetails => set_thumbs(main, false),
            CmdId::ViewColumns => set_columns(main),
            CmdId::ViewLargeIcons => set_thumb_size(main, 96),
            CmdId::ViewMediumIcons => set_thumb_size(main, 48),
            CmdId::ViewExtraLargeIcons => set_thumb_size(main, 256),
            CmdId::ToggleDetailsPane => details::toggle(main),
            CmdId::UnsplitDual => dual::unsplit(main),
            CmdId::OpenTerminal => {
                let d = cur_dir();
                if d.is_absolute() && !this_pc(&d) && !sh::is_portable(&d) {
                    open_term(main, &d);
                }
            }
            CmdId::NewFolder => {
                let d = cur_dir();
                if !no_folder(&d) && !in_zip() {
                    create_entry(main, &d, true);
                }
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_rect_centers_horizontally_and_clamps_to_work_area() {
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        let owner = RECT { left: 200, top: 100, right: 1400, bottom: 900 };
        let r = palette_rect(owner, 560, 440, work, 12);
        assert_eq!(r.right - r.left, 560);
        assert_eq!(r.bottom - r.top, 440);
        assert_eq!((r.left + r.right) / 2, 800, "centered horizontally over owner");
        assert!(r.top > owner.top && r.bottom <= work.bottom - 12);

        // Off-edge owner clamps cleanly inside work area
        let edge = RECT { left: 1600, top: 800, right: 2200, bottom: 1200 };
        let r2 = palette_rect(edge, 560, 440, work, 12);
        assert!(r2.left >= work.left + 12 && r2.right <= work.right - 12);
        assert!(r2.top >= work.top + 12 && r2.bottom <= work.bottom - 12);
    }
}
