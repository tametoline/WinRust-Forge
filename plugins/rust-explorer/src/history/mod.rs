//! rust-explorer: Persistent operation history timeline (zero overhead when closed).
//!
//! - Appends one compact JSONL line to `%APPDATA%\rust-explorer\history.jsonl` whenever a file
//!   operation completes (rename, batch rename, move, copy, delete, permanent delete, create).
//! - Loads and paints ONLY when the user toggles the History icon in the toolbar.
//! - Supports selective (cherry-pick) reverting of any single entry in the timeline without
//!   rolling back newer operations, running off the UI thread so Explorer never freezes.
#![allow(unsafe_op_in_unsafe_fn)]

mod paint;
mod revert;
mod store;
mod wnd;

use crate::*;
use crate::ui::sc;
use std::cell::{Cell, RefCell};
use std::sync::OnceLock;
use windows_sys::Win32::{
    Graphics::Gdi::*,
    System::SystemInformation::GetTickCount64,
    UI::Input::KeyboardAndMouse::SetActiveWindow,
};

pub(crate) use revert::RevertResult;
pub(crate) use wnd::proc;

const POPUP_W_DIP: i32 = 412;
const POPUP_H_DIP: i32 = 520;
const POPUP_MIN_H_DIP: i32 = 260;
const POPUP_MAX_H_DIP: i32 = 1200;
pub(super) const RESIZE_GRIP_DIP: i32 = 10;
const WM_MOUSELEAVE: u32 = 0x02A3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Filter {
    All,
    Rename,
    Move,
    Copy,
    Delete,
    Create,
}

impl Filter {
    pub(super) const ALL: [Filter; 6] = [
        Filter::All,
        Filter::Rename,
        Filter::Move,
        Filter::Copy,
        Filter::Delete,
        Filter::Create,
    ];

    pub(super) fn matches(self, kind: store::OpKind) -> bool {
        match self {
            Filter::All => true,
            Filter::Rename => matches!(kind, store::OpKind::Rename | store::OpKind::BatchRename),
            Filter::Move => kind == store::OpKind::Move,
            Filter::Copy => kind == store::OpKind::Copy,
            Filter::Delete => matches!(kind, store::OpKind::Delete | store::OpKind::PermanentDelete),
            Filter::Create => kind == store::OpKind::Create,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Hit {
    Close,
    Clear,
    DismissBanner,
    Filter(Filter),
    Revert(u64),
    Redo(u64),
    OpenFolder(u64),
}

#[derive(Clone)]
pub(super) struct Banner {
    pub(super) text: String,
    pub(super) is_error: bool,
}

thread_local! {
    static WND: Cell<isize> = const { Cell::new(0) };
    static OWNER: Cell<isize> = const { Cell::new(0) };
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static OPENING: Cell<bool> = const { Cell::new(false) };
    static IN_MODAL: Cell<bool> = const { Cell::new(false) };
    static SUPPRESS_UNTIL: Cell<u64> = const { Cell::new(0) };
    static H_CUR: Cell<i32> = const { Cell::new(-1) };
    static RESIZE_DRAG: Cell<Option<(i32, i32, i32)>> = const { Cell::new(None) }; // (start_screen_y, start_h_px, max_h_px)
    static RESIZE_HOT: Cell<bool> = const { Cell::new(false) };
    static SCROLL: Cell<i32> = const { Cell::new(0) };
    static MAX_SCROLL: Cell<i32> = const { Cell::new(0) };
    static SCROLL_DRAG: Cell<Option<(i32, i32)>> = const { Cell::new(None) }; // (start_y, start_scroll)
    static FILTER: Cell<Filter> = const { Cell::new(Filter::All) };
    static HOT: Cell<Option<Hit>> = const { Cell::new(None) };
    static BUSY_OP: Cell<Option<(u64, bool)>> = const { Cell::new(None) }; // (entry_id, is_redo)
    static BANNER: RefCell<Option<Banner>> = const { RefCell::new(None) };
    static ENTRIES: RefCell<Vec<store::HistoryEntry>> = const { RefCell::new(Vec::new()) };
    static HITS: RefCell<Vec<(RECT, Hit)>> = const { RefCell::new(Vec::new()) };
    static SB_THUMB: Cell<RECT> = const { Cell::new(RECT { left: 0, top: 0, right: 0, bottom: 0 }) };
    static SB_TRACK: Cell<RECT> = const { Cell::new(RECT { left: 0, top: 0, right: 0, bottom: 0 }) };
}

struct FlagGuard(&'static std::thread::LocalKey<Cell<bool>>);
impl FlagGuard {
    fn enter(flag: &'static std::thread::LocalKey<Cell<bool>>) -> Self {
        flag.set(true);
        Self(flag)
    }
}
impl Drop for FlagGuard {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// Registered broadcast message so open History popups in other Explorer windows refresh live.
pub(crate) fn changed_msg() -> u32 {
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(w("WinRustExplorer.HistoryChanged").as_ptr()) })
}

fn broadcast_changed(sender: HWND) {
    let m = changed_msg();
    if m != 0 {
        unsafe { PostMessageW(HWND_BROADCAST, m, sender as usize, 0) };
    }
}

pub(crate) fn enabled() -> bool {
    ENABLED.with(|e| e.get())
}

pub(crate) fn window() -> HWND {
    WND.with(|w| w.get() as HWND)
}

pub(super) fn owner_window() -> HWND {
    OWNER.with(|o| o.get() as HWND)
}

pub(super) fn h_cur() -> i32 {
    let h = H_CUR.get();
    if h >= 0 {
        return h;
    }
    let loaded = fs::read_to_string(store::height_file())
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .unwrap_or(POPUP_H_DIP)
        .clamp(POPUP_MIN_H_DIP, POPUP_MAX_H_DIP);
    H_CUR.set(loaded);
    loaded
}

pub(super) fn save_h() {
    if cfg!(test) {
        return;
    }
    let f = store::height_file();
    if let Some(d) = f.parent() {
        let _ = fs::create_dir_all(d);
    }
    let _ = fs::write(f, h_cur().to_string());
}

pub(super) fn on_bottom_grip(cr: &RECT, y: i32) -> bool {
    cr.bottom > 0 && y >= cr.bottom - sc(RESIZE_GRIP_DIP) && y < cr.bottom
}

pub(super) fn clamp_popup_height(start_h: i32, start_y: i32, cur_y: i32, min_h: i32, max_h: i32) -> i32 {
    let hi = max_h.max(min_h);
    (start_h + (cur_y - start_y)).clamp(min_h, hi)
}

/// Pure flyout placement anchored under `anchor` (falling back above when near bottom), clamped inside `work`.
pub(super) fn popup_rect(anchor: RECT, want_w: i32, want_h: i32, work: RECT, gap: i32, margin: i32, right_nudge: i32) -> RECT {
    let avail_w = (work.right - work.left - 2 * margin).max(200);
    let avail_h = (work.bottom - work.top - 2 * margin).max(200);
    let ww = want_w.min(avail_w);
    let wh = want_h.min(avail_h);
    let min_x = work.left + margin;
    let max_x = (work.right - margin - ww).max(min_x);
    let x = (anchor.right + right_nudge - ww).clamp(min_x, max_x);
    let min_y = work.top + margin;
    let max_y = (work.bottom - margin - wh).max(min_y);
    let y = if anchor.bottom + gap + wh <= work.bottom - margin {
        anchor.bottom + gap
    } else if anchor.top - gap - wh >= min_y {
        anchor.top - gap - wh
    } else {
        (anchor.bottom + gap).clamp(min_y, max_y)
    };
    RECT { left: x, top: y, right: x + ww, bottom: y + wh }
}

unsafe fn compute_popup_rect(main: HWND) -> RECT {
    let mut wr: RECT = std::mem::zeroed();
    GetWindowRect(main, &mut wr);
    let anchor = ui::history_button_rect().unwrap_or(RECT {
        left: wr.right - sc(120),
        top: wr.top + sc(44),
        right: wr.right - sc(84),
        bottom: wr.top + sc(80),
    });
    let mut mi: MONITORINFO = std::mem::zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    let mon = MonitorFromPoint(POINT { x: (anchor.left + anchor.right) / 2, y: anchor.bottom }, MONITOR_DEFAULTTONEAREST);
    let work = if !mon.is_null() && GetMonitorInfoW(mon, &mut mi) != 0 {
        mi.rcWork
    } else {
        RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: GetSystemMetrics(SM_CYSCREEN) }
    };
    popup_rect(anchor, sc(POPUP_W_DIP), sc(h_cur()), work, sc(6), sc(8), sc(48))
}

unsafe fn ensure_popup(parent: HWND) -> HWND {
    let cur = window();
    if !cur.is_null() && IsWindow(cur) != 0 {
        return cur;
    }
    let inst = GetModuleHandleW(ptr::null());
    // Floating WS_POPUP owned by Explorer: never shows in taskbar, floats cleanly above Explorer,
    // zero disk reads at startup and zero layout shift on the file list.
    let h = CreateWindowExW(
        WS_EX_TOOLWINDOW,
        w("RxHistory").as_ptr(),
        ptr::null(),
        WS_POPUP | WS_CLIPCHILDREN,
        0,
        0,
        sc(POPUP_W_DIP),
        sc(POPUP_H_DIP),
        parent,
        0 as _,
        inst,
        ptr::null(),
    );
    if !h.is_null() {
        ui::dark_title(h);
    }
    WND.with(|w| w.set(h as isize));
    h
}

pub(crate) unsafe fn init(parent: HWND) {
    OWNER.set(parent as isize);
    // Do not create or read anything until the user opens History for true zero-startup cost.
}

fn invalidate_chrome() {
    let chrome = ST.with(|c| c.try_borrow().ok().map(|st| st.tab).unwrap_or(ptr::null_mut()));
    if !chrome.is_null() {
        unsafe { InvalidateRect(chrome, ptr::null(), 0) };
    }
}

pub(super) unsafe fn hide_popup(refocus_owner: bool) {
    if !enabled() {
        return;
    }
    ENABLED.set(false);
    HOT.set(None);
    RESIZE_HOT.set(false);
    RESIZE_DRAG.set(None);
    SCROLL_DRAG.set(None);
    let hw = window();
    if !hw.is_null() && IsWindow(hw) != 0 {
        ShowWindow(hw, SW_HIDE);
    }
    invalidate_chrome();
    if refocus_owner {
        let owner = owner_window();
        if !owner.is_null() && IsWindow(owner) != 0 {
            SetActiveWindow(owner);
            let target = if columns::is_visible() {
                columns::window()
            } else {
                ST.with(|c| c.try_borrow().ok().map(|st| st.list).unwrap_or(ptr::null_mut()))
            };
            if !target.is_null() {
                SetFocus(target);
            }
        }
    }
}

pub(super) unsafe fn dismiss_on_deactivate() {
    if !enabled() || OPENING.get() || IN_MODAL.get() || RESIZE_DRAG.get().is_some() || BUSY_OP.get().is_some() {
        return;
    }
    // If the user clicked the History toolbar icon itself to close the popup, suppress the
    // immediately following WM_UI toggle so it stays closed instead of reopening.
    let mut pt: POINT = std::mem::zeroed();
    if GetCursorPos(&mut pt) != 0
        && let Some(btn) = ui::history_button_rect()
        && pt.x >= btn.left
        && pt.x < btn.right
        && pt.y >= btn.top
        && pt.y < btn.bottom
    {
        SUPPRESS_UNTIL.set(GetTickCount64().saturating_add(350));
    }
    hide_popup(false);
}

pub(crate) unsafe fn close() {
    ENABLED.set(false);
    HOT.set(None);
    RESIZE_HOT.set(false);
    RESIZE_DRAG.set(None);
    SCROLL_DRAG.set(None);
    let hw = window();
    WND.set(0);
    OWNER.set(0);
    if !hw.is_null() && IsWindow(hw) != 0 {
        DestroyWindow(hw);
    }
}

pub(crate) unsafe fn toggle(main: HWND) {
    if desk() {
        return;
    }
    OWNER.set(main as isize);
    if enabled() {
        hide_popup(true);
        return;
    }
    let now = GetTickCount64();
    if now <= SUPPRESS_UNTIL.get() {
        SUPPRESS_UNTIL.set(0);
        return;
    }
    SUPPRESS_UNTIL.set(0);
    let hw = ensure_popup(main);
    if hw.is_null() {
        return;
    }
    ENTRIES.set(store::load_from(&store::history_file()));
    SCROLL.set(0);
    HOT.set(None);
    BANNER.set(None);
    let r = compute_popup_rect(main);
    ui::dark_title(hw);
    let _guard = FlagGuard::enter(&OPENING);
    ENABLED.set(true);
    SetWindowPos(
        hw,
        HWND_TOP,
        r.left,
        r.top,
        r.right - r.left,
        r.bottom - r.top,
        SWP_SHOWWINDOW,
    );
    SetForegroundWindow(hw);
    SetActiveWindow(hw);
    SetFocus(hw);
    InvalidateRect(hw, ptr::null(), 0);
    invalidate_chrome();
}

pub(crate) fn restyle() {
    let hw = window();
    if !hw.is_null() && !desk() && unsafe { IsWindow(hw) != 0 } {
        ui::dark_title(hw);
        if enabled() {
            unsafe { InvalidateRect(hw, ptr::null(), 0) };
        }
    }
}

/// Reloads from disk ONLY if this window currently has the History pane open.
pub(crate) fn reload_if_open() {
    if !enabled() || desk() {
        return;
    }
    ENTRIES.set(store::load_from(&store::history_file()));
    let hw = window();
    if !hw.is_null() {
        unsafe { InvalidateRect(hw, ptr::null(), 0) };
    }
}

fn push_and_persist(entry: store::HistoryEntry) {
    if desk() || cfg!(test) {
        return;
    }
    store::append_to(&store::history_file(), &entry);
    if enabled() {
        ENTRIES.with_borrow_mut(|v| {
            v.insert(0, entry);
            if v.len() > store::MAX_ENTRIES {
                v.truncate(store::MAX_ENTRIES);
            }
        });
        let hw = window();
        if !hw.is_null() {
            unsafe { InvalidateRect(hw, ptr::null(), 0) };
        }
    }
    let main = ST.with(|c| {
        c.try_borrow()
            .ok()
            .map(|s| unsafe { GetParent(s.tab) })
            .unwrap_or(ptr::null_mut())
    });
    broadcast_changed(main);
}

/// Records an `UndoAction` into the persistent history timeline (skips desktop icon layouts).
pub(crate) fn record_undo_action(action: &undo::UndoAction) {
    if desk() {
        return;
    }
    let built = match action {
        undo::UndoAction::Rename { from, to } => Some(store::build_entry(
            store::OpKind::Rename,
            store::EntryPayload::Rename { from: from.clone(), to: to.clone() },
        )),
        undo::UndoAction::Renames(pairs) if !pairs.is_empty() => Some(store::build_entry(
            store::OpKind::BatchRename,
            store::EntryPayload::Renames(pairs.clone()),
        )),
        undo::UndoAction::Move(pairs) if !pairs.is_empty() => Some(store::build_entry(
            store::OpKind::Move,
            store::EntryPayload::Move(pairs.clone()),
        )),
        undo::UndoAction::Copy(records) if !records.is_empty() => {
            let items = records
                .iter()
                .map(|r| store::CopyItem {
                    src: r.src_path().to_path_buf(),
                    dst: r.dst_path().to_path_buf(),
                    stamp: r.stamp_pair(),
                })
                .collect();
            Some(store::build_entry(store::OpKind::Copy, store::EntryPayload::Copy(items)))
        }
        undo::UndoAction::Recycle(items) if !items.is_empty() => {
            let rec = items
                .iter()
                .map(|it| store::RecycleItem {
                    info: it.info.clone(),
                    data: it.data.clone(),
                    orig: it.orig.clone(),
                    size: it.size,
                    deleted: it.deleted,
                    dir: it.dir,
                })
                .collect();
            Some(store::build_entry(store::OpKind::Delete, store::EntryPayload::Recycle(rec)))
        }
        undo::UndoAction::Created { path, dir, made } => {
            let mtime_ns = made
                .1
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos());
            Some(store::build_entry(
                store::OpKind::Create,
                store::EntryPayload::Create { path: path.clone(), dir: *dir, size: made.0, mtime_ns },
            ))
        }
        _ => None,
    };
    if let Some(entry) = built {
        push_and_persist(entry);
    }
}

/// Records a permanent delete (`Shift+Delete`) as an informational non-revertible red card.
/// Safe to call from background job threads.
pub(crate) fn record_permanent_delete(paths: &[PathBuf]) {
    if paths.is_empty() || cfg!(test) {
        return;
    }
    let entry = store::build_entry(
        store::OpKind::PermanentDelete,
        store::EntryPayload::PermanentDelete(paths.to_vec()),
    );
    store::append_to(&store::history_file(), &entry);
    broadcast_changed(ptr::null_mut());
}

/// Starts a background selective revert (`is_redo == false`) or redo (`is_redo == true`) for a single entry ID.
pub(super) unsafe fn start_op(main: HWND, id: u64, is_redo: bool) {
    if BUSY_OP.get().is_some() {
        return;
    }
    let entry = ENTRIES.with_borrow(|list| list.iter().find(|e| e.id == id).cloned());
    let Some(entry) = entry else { return };
    if is_redo {
        if !entry.can_redo() {
            return;
        }
    } else if !entry.can_revert() {
        return;
    }
    BUSY_OP.set(Some((id, is_redo)));
    BANNER.set(None);
    let hw = window();
    if !hw.is_null() {
        InvalidateRect(hw, ptr::null(), 0);
    }
    let main_raw = main as isize;
    let res = std::thread::Builder::new()
        .name(if is_redo { "history-redo" } else { "history-revert" }.into())
        .spawn(move || {
            let _com = unsafe { crate::actions::ComGuard::init_sta() };
            let outcome = if is_redo {
                revert::execute_redo(main_raw as HWND, &entry)
            } else {
                revert::execute_revert(main_raw as HWND, &entry)
            };
            let _ = wm::HISTORY_REVERT_DONE.post(main_raw, RevertResult { id, is_redo, outcome });
        });
    if res.is_err() {
        BUSY_OP.set(None);
        BANNER.set(Some(Banner {
            text: t!("Не удалось запустить операцию", "Failed to start operation", ja: "処理を開始できませんでした").into(),
            is_error: true,
        }));
        if !hw.is_null() {
            InvalidateRect(hw, ptr::null(), 0);
        }
    }
}

/// Handles completion of a background selective revert/redo on the main window UI thread (`WM_HISTORY_REVERT_DONE`).
pub(crate) unsafe fn on_revert_done(main: HWND, res: RevertResult) {
    BUSY_OP.set(None);
    match res.outcome {
        Ok(done) => {
            let next_reverted = !res.is_redo;
            let next_ts = next_reverted.then(store::now_unix_secs);
            let updated = store::update_entry_in(
                &store::history_file(),
                res.id,
                next_reverted,
                next_ts,
                done.updated_payload,
            );
            ENTRIES.set(updated);
            BANNER.set(Some(Banner { text: done.message, is_error: false }));
            broadcast_changed(main);
            reload_kept(main);
            dual::refresh_partner(main, true);
        }
        Err(err) => {
            BANNER.set(Some(Banner { text: err, is_error: true }));
        }
    }
    let hw = window();
    if enabled() && !hw.is_null() && IsWindow(hw) != 0 {
        // Re-activate popup so subsequent click-outside always triggers WM_ACTIVATE(WA_INACTIVE).
        let _guard = FlagGuard::enter(&OPENING);
        SetActiveWindow(hw);
        SetFocus(hw);
        InvalidateRect(hw, ptr::null(), 0);
    }
}

pub(super) unsafe fn clear_all(main: HWND) {
    if BUSY_OP.get().is_some() {
        return;
    }
    let ask = t!(
        "Очистить всю историю операций? Файлы на диске не будут затронуты.",
        "Clear all operation history? Files on disk will not be affected.",
        ja: "操作履歴をすべて消去しますか？（ディスク上のファイルには影響しません）",
        zh: "要清空所有操作历史吗？（不会影响磁盘上的文件）"
    );
    let title = t!("История операций", "Operation history", ja: "操作履歴", zh: "操作历史");
    let hw = window();
    let owner = if !hw.is_null() && IsWindow(hw) != 0 { hw } else { main };
    let choice = {
        let _modal = FlagGuard::enter(&IN_MODAL);
        MessageBoxW(owner, w(ask).as_ptr(), w(title).as_ptr(), MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2)
    };
    if choice != IDYES {
        if enabled() && !hw.is_null() && IsWindow(hw) != 0 {
            let _guard = FlagGuard::enter(&OPENING);
            SetActiveWindow(hw);
            SetFocus(hw);
        }
        return;
    }
    store::clear_file(&store::history_file());
    ENTRIES.with_borrow_mut(Vec::clear);
    SCROLL.set(0);
    MAX_SCROLL.set(0);
    BANNER.set(None);
    broadcast_changed(main);
    if enabled() && !hw.is_null() && IsWindow(hw) != 0 {
        let _guard = FlagGuard::enter(&OPENING);
        SetActiveWindow(hw);
        SetFocus(hw);
        InvalidateRect(hw, ptr::null(), 0);
    }
}

pub(super) unsafe fn open_entry_folder(main: HWND, id: u64) {
    let target = ENTRIES.with_borrow(|list| list.iter().find(|e| e.id == id).and_then(|e| e.jump_target()));
    if let Some((dir, item)) = target {
        let _guard = FlagGuard::enter(&OPENING);
        go_then(main, dir, move || {
            if let Some(name) = item {
                select_row(&name);
            }
            if enabled() {
                let hw = window();
                if !hw.is_null() && unsafe { IsWindow(hw) != 0 } {
                    let _g = FlagGuard::enter(&OPENING);
                    unsafe {
                        SetActiveWindow(hw);
                        SetFocus(hw);
                    }
                }
            }
        });
        let hw = window();
        if enabled() && !hw.is_null() && IsWindow(hw) != 0 {
            SetActiveWindow(hw);
            SetFocus(hw);
        }
    }
}

#[cfg(test)]
mod popup_tests {
    use super::*;

    #[test]
    fn popup_rect_anchors_below_button_flips_above_near_bottom_and_clamps_to_work_area() {
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        let anchor = RECT { left: 1600, top: 44, right: 1636, bottom: 80 };
        let r = popup_rect(anchor, 412, 520, work, 6, 8, 48);
        assert_eq!(r.top, 86, "opens right below toolbar button");
        assert_eq!(r.right - r.left, 412);
        assert_eq!(r.bottom - r.top, 520);
        assert!(r.left >= work.left + 8 && r.right <= work.right - 8);

        // Near bottom edge -> flips cleanly above the anchor
        let low_anchor = RECT { left: 1600, top: 960, right: 1636, bottom: 996 };
        let r_up = popup_rect(low_anchor, 412, 520, work, 6, 8, 48);
        assert_eq!(r_up.bottom, 954, "flips above anchor when no room below");
        assert!(r_up.top >= work.top + 8);

        // Near right edge -> clamps cleanly inside work area
        let edge_anchor = RECT { left: 1870, top: 44, right: 1906, bottom: 80 };
        let r_edge = popup_rect(edge_anchor, 412, 520, work, 6, 8, 48);
        assert_eq!(r_edge.right, work.right - 8);

        // Bottom-only vertical resize clamping
        assert_eq!(clamp_popup_height(520, 600, 720, 260, 900), 640);
        assert_eq!(clamp_popup_height(520, 600, 100, 260, 900), 260);
        assert_eq!(clamp_popup_height(520, 600, 1200, 260, 900), 900);
    }
}
