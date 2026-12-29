//! rust-explorer: Instant 0ms in-folder filter bar (incremental text + ◆ Marked / Folders / Images / Video / Audio chips).
//!
//! - Filters the already-loaded `FULL_ROWS` snapshot completely in memory (zero disk I/O).
//! - Persists bar ON/OFF visibility in `%APPDATA%\rust-explorer\filter-bar-enabled` (on by default; toggled in View menu).
//! - Clears automatically when navigating to a different folder or switching tabs, and preserves the full row cache across
//!   same-folder refreshes, view changes, and sorts.
#![allow(unsafe_op_in_unsafe_fn)]

mod bar;

use std::{
    cell::{Cell, RefCell},
    fs,
    path::{Path, PathBuf},
    ptr,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::InvalidateRect,
    UI::{
        Input::KeyboardAndMouse::SetFocus,
        WindowsAndMessaging::{GetClientRect, HWND_BROADCAST, PostMessageW, RegisterWindowMessageW, ShowWindow, SW_HIDE, SW_SHOW},
    },
};

use crate::*;

pub(crate) use bar::proc;

const ENABLED_FILE: &str = "filter-bar-enabled";
pub(crate) const BAR_H_DIP: i32 = 36;

pub(crate) const KIND_FOLDER: u8 = 1 << 0;
pub(crate) const KIND_IMAGE: u8 = 1 << 1;
pub(crate) const KIND_VIDEO: u8 = 1 << 2;
pub(crate) const KIND_AUDIO: u8 = 1 << 3;
pub(crate) const KIND_DOC: u8 = 1 << 4;

fn is_doc_extra(name: &str) -> bool {
    let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) else { return false };
    ["log", "ini", "json", "xml", "yaml", "yml", "toml", "gdoc", "gsheet", "gslides"]
        .iter()
        .any(|&e| ext.eq_ignore_ascii_case(e))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FilterSpec {
    pub(crate) query: String,
    pub(crate) marked_only: bool,
    pub(crate) kinds: u8,
}

impl FilterSpec {
    pub(crate) fn is_active(&self) -> bool {
        !self.query.trim().is_empty() || (self.marked_only && marks::on()) || self.kinds != 0
    }

    pub(crate) fn clear(&mut self) {
        self.query.clear();
        self.marked_only = false;
        self.kinds = 0;
    }

    /// Pure row predicate: space-separated tokens AND-match filename/shown_name; `marked_only` AND-matches blue ◆ marks;
    /// selected `kinds` OR-match Folders (including folder shortcuts), Images, Videos, and Audio.
    pub(crate) fn matches_row(&self, dir: &Path, r: &Row) -> bool {
        if r.hdr {
            return false;
        }
        if self.marked_only && marks::on() && !marks::is_row_marked(Some(dir), &r.name) {
            return false;
        }
        if self.kinds != 0 {
            let mut kind_ok = false;
            if (self.kinds & KIND_FOLDER) != 0
                && (r.dir || actions::is_folder_shortcut_row(Some(dir), &r.name, r.time))
            {
                kind_ok = true;
            }
            if !kind_ok && !r.dir {
                use ui::type_badges::BadgeKind;
                let badge = ui::type_badges::badge_for(&r.name, false, false);
                if ((self.kinds & KIND_IMAGE) != 0 && badge == Some(BadgeKind::Image))
                    || ((self.kinds & KIND_VIDEO) != 0 && badge == Some(BadgeKind::Video))
                    || ((self.kinds & KIND_AUDIO) != 0 && badge == Some(BadgeKind::Audio))
                    || ((self.kinds & KIND_DOC) != 0 && (badge == Some(BadgeKind::Document) || is_doc_extra(&r.name)))
                {
                    kind_ok = true;
                }
            }
            if !kind_ok {
                return false;
            }
        }
        let q = self.query.trim();
        if !q.is_empty() {
            let raw_low = r.name.to_lowercase();
            let shown_low = shown_name(&r.name, r.dir).to_lowercase();
            for tok in q.split_whitespace() {
                let t = tok.to_lowercase();
                if !raw_low.contains(&t) && !shown_low.contains(&t) {
                    return false;
                }
            }
        }
        true
    }
}

static BAR_ENABLED: AtomicBool = AtomicBool::new(true);
#[cfg(not(test))]
static BAR_INIT: OnceLock<()> = OnceLock::new();

thread_local! {
    pub(super) static WND: Cell<isize> = const { Cell::new(0) };
    pub(super) static EDIT: Cell<isize> = const { Cell::new(0) };
    pub(super) static OWNER: Cell<isize> = const { Cell::new(0) };
    pub(super) static SPEC: RefCell<FilterSpec> = RefCell::new(FilterSpec::default());
    pub(super) static FULL_ROWS: RefCell<Option<(PathBuf, Vec<Row>)>> = const { RefCell::new(None) };
    pub(super) static COUNTS: Cell<(usize, usize)> = const { Cell::new((0, 0)) }; // (shown, total)
    pub(super) static SUPPRESS_EN: Cell<bool> = const { Cell::new(false) };
}

#[cfg(not(test))]
fn enabled_file() -> PathBuf {
    PathBuf::from(env::var_os("APPDATA").unwrap_or_default())
        .join("rust-explorer")
        .join(ENABLED_FILE)
}

fn load_enabled_in(path: &Path) -> bool {
    match fs::read_to_string(path) {
        Ok(s) => s.trim() != "0",
        Err(_) => true, // enabled by default
    }
}

fn save_enabled_in(path: &Path, on: bool) {
    if let Some(d) = path.parent() {
        let _ = fs::create_dir_all(d);
    }
    let _ = fs::write(path, if on { "1" } else { "0" });
}

pub(crate) fn changed_msg() -> u32 {
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(w("WinRustFilterBarChanged").as_ptr()) })
}

fn broadcast(from: HWND) {
    let m = changed_msg();
    if m != 0 {
        unsafe { PostMessageW(HWND_BROADCAST, m, from as usize, 0); }
    }
}

/// Whether the user setting for showing the in-folder filter bar is ON.
pub(crate) fn bar_enabled() -> bool {
    #[cfg(not(test))]
    BAR_INIT.get_or_init(|| BAR_ENABLED.store(load_enabled_in(&enabled_file()), Relaxed));
    BAR_ENABLED.load(Relaxed)
}

pub(crate) fn reload_setting() {
    #[cfg(not(test))]
    BAR_ENABLED.store(load_enabled_in(&enabled_file()), Relaxed);
}

pub(crate) fn toggle_label() -> &'static str {
    t!(
        "Панель фильтра папки",
        "In-folder filter bar",
        ja: "フォルダー内フィルター バー",
        zh: "文件夹内筛选栏",
        tw: "資料夾內篩選列",
        ko: "폴더 내 필터 표시줄",
        de: "Ordner-Filterleiste",
        fr: "Barre de filtre du dossier",
        es: "Barra de filtro de carpeta",
        pt: "Barra de filtro da pasta",
        tr: "Klasör içi filtre çubuğu",
        ar: "شريط التصفية داخل المجلد",
        uk: "Панель фільтра теки",
        pl: "Pasek filtra w folderze"
    )
}

/// True when `dir` supports the in-folder filter bar (real folders, ZIPs, portable — not Desktop / This PC / Home / Search).
pub(crate) fn can_filter_dir(dir: &Path) -> bool {
    !desk() && !ui::searching() && !this_pc(dir) && !is_home(dir) && !dir.as_os_str().is_empty()
}

/// True when the filter bar should currently occupy space above the file list.
pub(crate) fn is_visible_now() -> bool {
    if desk() || !bar_enabled() {
        return false;
    }
    let dir = ST.with(|c| c.try_borrow().map_or_else(|_| PathBuf::new(), |st| st.dir.clone()));
    can_filter_dir(&dir)
}

/// Physical pixel height reserved for the filter bar above the file list (0 when hidden).
pub(crate) fn bar_height() -> i32 {
    if is_visible_now() && !window().is_null() {
        ui::sc(BAR_H_DIP)
    } else {
        0
    }
}

pub(crate) fn window() -> HWND {
    WND.get() as HWND
}

pub(crate) fn edit_window() -> HWND {
    EDIT.get() as HWND
}

pub(crate) fn is_edit_focused() -> bool {
    let e = edit_window();
    !e.is_null() && unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetFocus() == e }
}

/// True when any filter text or chip is actively narrowing the current folder.
pub(crate) fn is_active() -> bool {
    SPEC.with_borrow(FilterSpec::is_active)
}

pub(crate) fn marked_only() -> bool {
    SPEC.with_borrow(|s| s.marked_only && marks::on())
}

pub(crate) fn init(main: HWND) {
    if desk() || main.is_null() {
        return;
    }
    OWNER.set(main as isize);
    reload_setting();
    if bar_enabled() {
        unsafe { bar::ensure_window(main); }
    }
}

pub(crate) unsafe fn close() {
    let hw = window();
    WND.set(0);
    EDIT.set(0);
    OWNER.set(0);
    FULL_ROWS.with_borrow_mut(|f| *f = None);
    SPEC.with_borrow_mut(FilterSpec::clear);
    if !hw.is_null() {
        windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(hw);
    }
}

pub(crate) unsafe fn sync_visibility(main: HWND) {
    if desk() || main.is_null() {
        return;
    }
    let show = is_visible_now();
    if show {
        bar::ensure_window(main);
    }
    let hw = window();
    if !hw.is_null() {
        ShowWindow(hw, if show { SW_SHOW } else { SW_HIDE });
        if show {
            InvalidateRect(hw, ptr::null(), 0);
        }
    }
}

pub(crate) fn toggle_bar(main: HWND) {
    let next = !bar_enabled();
    BAR_ENABLED.store(next, Relaxed);
    #[cfg(not(test))]
    save_enabled_in(&enabled_file(), next);
    broadcast(main);
    apply_bar_setting(main, next);
}

pub(crate) fn on_remote_change(main: HWND) {
    reload_setting();
    apply_bar_setting(main, bar_enabled());
}

fn apply_bar_setting(main: HWND, on: bool) {
    if desk() || main.is_null() {
        return;
    }
    if !on && is_active() {
        clear_and_restore(main, false);
    }
    unsafe {
        sync_visibility(main);
        let mut cr: RECT = std::mem::zeroed();
        GetClientRect(main, &mut cr);
        ui::layout_children(cr.right, cr.bottom);
    }
}

/// Ensures the filter bar is enabled & visible, then focuses its search box (triggered by `Ctrl+Shift+F`).
pub(crate) fn focus_or_enable(main: HWND) {
    if desk() || main.is_null() {
        return;
    }
    let dir = cur_dir();
    if !can_filter_dir(&dir) {
        return;
    }
    if !bar_enabled() {
        BAR_ENABLED.store(true, Relaxed);
        #[cfg(not(test))]
        save_enabled_in(&enabled_file(), true);
        broadcast(main);
        unsafe {
            sync_visibility(main);
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(main, &mut cr);
            ui::layout_children(cr.right, cr.bottom);
        }
    } else {
        unsafe { sync_visibility(main); }
    }
    unsafe { bar::focus_edit(); }
}

/// Clears active filter state when switching directories or tabs (without touching disk).
pub(crate) fn on_dir_changed(main: HWND, _new_dir: &Path) {
    let had = SPEC.with_borrow_mut(|s| {
        let was = s.is_active();
        s.clear();
        was
    });
    if had || !bar::edit_is_empty() {
        unsafe { bar::set_edit_text(""); }
    }
    FULL_ROWS.with_borrow_mut(|f| *f = None);
    COUNTS.set((0, 0));
    unsafe { sync_visibility(main); }
}

/// Hides the filter bar and clears active filter state when recursive global Search starts.
pub(crate) fn on_search_started(main: HWND) {
    if desk() || main.is_null() {
        return;
    }
    let prev_h = bar_height();
    let had = SPEC.with_borrow_mut(|s| {
        let was = s.is_active();
        s.clear();
        was
    });
    if had || !bar::edit_is_empty() {
        unsafe { bar::set_edit_text(""); }
    }
    unsafe {
        sync_visibility(main);
        if bar_height() != prev_h {
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(main, &mut cr);
            ui::layout_children(cr.right, cr.bottom);
        }
    }
}

/// Syncs the `◆ Marked` chip when the global blue-diamond-markers setting flips ON/OFF.
pub(crate) fn on_marks_toggled(main: HWND) {
    let had_marked = SPEC.with_borrow_mut(|s| {
        if !marks::on() && s.marked_only {
            s.marked_only = false;
            true
        } else {
            false
        }
    });
    if had_marked || marked_only() {
        reapply(main);
    } else {
        let hw = window();
        if !hw.is_null() {
            unsafe { InvalidateRect(hw, ptr::null(), 0); }
        }
    }
}

/// Updates filter row metadata when a folder loads:
/// - When no filter is active: records the count only (zero `Vec<Row>` / `String` cloning during normal browsing).
/// - When a filter IS active: refreshes the cached unfiltered snapshot so live changes re-filter accurately.
pub(crate) fn note_rows(dir: &Path, rows: &[Row]) {
    if is_active() {
        set_full_rows(dir, rows);
    } else {
        let total = rows.iter().filter(|r| !r.hdr).count();
        FULL_ROWS.with_borrow_mut(|slot| *slot = None);
        COUNTS.set((total, total));
    }
}

/// Stores the complete unfiltered flat rows of `dir` for 0ms in-memory filtering.
pub(crate) fn set_full_rows(dir: &Path, rows: &[Row]) {
    let flat: Vec<Row> = rows.iter().filter(|r| !r.hdr).cloned().collect();
    let total = flat.len();
    FULL_ROWS.with_borrow_mut(|slot| *slot = Some((dir.to_path_buf(), flat)));
    COUNTS.set((total, total));
}

/// Returns the cached unfiltered rows for `dir`, used by `rows_changed_from` to prevent false refresh loops while filtered.
pub(crate) fn with_full_rows<R>(dir: &Path, f: impl FnOnce(&[Row]) -> R) -> Option<R> {
    FULL_ROWS.with_borrow(|slot| {
        let (cached_dir, rows) = slot.as_ref()?;
        (cached_dir == dir).then(|| f(rows))
    })
}

/// Filters `rows` in place according to the current `FilterSpec`, updating the displayed `(shown, total)` counts.
pub(crate) fn apply_in_place(dir: &Path, rows: &mut Vec<Row>) {
    let total = FULL_ROWS.with_borrow(|slot| {
        slot.as_ref()
            .filter(|(d, _)| d == dir)
            .map_or(rows.len(), |(_, v)| v.len())
    });
    let spec = SPEC.with_borrow(Clone::clone);
    if spec.is_active() {
        rows.retain(|r| spec.matches_row(dir, r));
    }
    COUNTS.set((rows.len(), total));
    let hw = window();
    if !hw.is_null() {
        unsafe { InvalidateRect(hw, ptr::null(), 0); }
    }
}

/// Re-applies the current filter to the cached `FULL_ROWS` in 0ms (no disk reads).
/// Lazily snapshots `ST.rows` on first activation so normal unfiltered browsing pays zero clone cost.
pub(crate) fn reapply(main: HWND) {
    if desk() || main.is_null() {
        return;
    }
    let dir = cur_dir();
    if !can_filter_dir(&dir) {
        return;
    }
    let has_cached = FULL_ROWS.with_borrow(|slot| slot.as_ref().is_some_and(|(d, _)| d == &dir));
    if !has_cached {
        let snap: Option<Vec<Row>> = ST.with(|c| {
            let st = c.try_borrow().ok()?;
            if st.dir != dir {
                return None;
            }
            Some(
                st.rows
                    .iter()
                    .chain(st.hidden.iter().flatten())
                    .filter(|r| !r.hdr)
                    .cloned()
                    .collect(),
            )
        });
        let Some(snap) = snap else { return };
        set_full_rows(&dir, &snap);
    }
    let Some(mut rows) = FULL_ROWS.with_borrow(|slot| {
        slot.as_ref().filter(|(d, _)| d == &dir).map(|(_, v)| v.clone())
    }) else {
        return;
    };
    let total = rows.len();
    let spec = SPEC.with_borrow(Clone::clone);
    let active = spec.is_active();
    if active {
        rows.retain(|r| spec.matches_row(&dir, r));
    } else {
        // Filter was cleared: drop the duplicate snapshot so memory is released right away.
        FULL_ROWS.with_borrow_mut(|slot| *slot = None);
    }
    COUNTS.set((rows.len(), total));
    listing::sort_rows_in(
        &mut rows,
        Some(&dir),
        SORT_COL.load(Relaxed),
        SORT_ASC.load(Relaxed),
        listing::group_for_dir(&dir),
    );
    listing::apply_filtered_rows(main, dir, rows);
    let hw = window();
    if !hw.is_null() {
        unsafe { InvalidateRect(hw, ptr::null(), 0); }
    }
}

/// Clears filter text and chips, restores all cached rows in 0ms, and optionally returns focus to the file list.
pub(crate) fn clear_and_restore(main: HWND, focus_list: bool) {
    let was = SPEC.with_borrow_mut(|s| {
        let a = s.is_active();
        s.clear();
        a
    });
    unsafe { bar::set_edit_text(""); }
    if was {
        reapply(main);
    } else {
        let hw = window();
        if !hw.is_null() {
            unsafe { InvalidateRect(hw, ptr::null(), 0); }
        }
    }
    if focus_list {
        unsafe { focus_active_list(); }
    }
}

pub(super) unsafe fn focus_active_list() {
    let target = if columns::is_visible() {
        columns::window()
    } else {
        ST.with(|c| c.try_borrow().map_or(ptr::null_mut(), |st| st.list))
    };
    if !target.is_null() {
        SetFocus(target);
    }
}

pub(crate) unsafe fn restyle() {
    bar::restyle();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enabled_setting_defaults_on_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("rx-filter-en-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let p = dir.join(ENABLED_FILE);
        assert!(load_enabled_in(&p), "enabled by default when file is absent");
        save_enabled_in(&p, false);
        assert!(!load_enabled_in(&p));
        save_enabled_in(&p, true);
        assert!(load_enabled_in(&p));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filter_spec_combines_text_tokens_kinds_and_blue_marks() {
        let _mg = marks::test_scope(true, &[r"C:\Proj\cover_2026.png", r"C:\Proj\Assets"]);
        let dir = Path::new(r"C:\Proj");
        let mk = |name: &str, is_dir: bool| Row {
            display_date: None,
            name: name.into(),
            dir: is_dir,
            size: 100,
            time: 0,
            icon: -1,
            thumb: -2,
            hdr: false,
            grp: -1,
        };
        let rows = [
            mk("Assets", true),
            mk("cover_2026.png", false),
            mk("draft_2026.jpg", false),
            mk("demo.mp4", false),
            mk("bgm_final.mp3", false),
            mk("readme.txt", false),
            mk("spec.pdf", false),
            mk("notes.gdoc", false),
        ];

        // Multi-token text filter
        let s_text = FilterSpec { query: "2026 png".into(), marked_only: false, kinds: 0 };
        let hits: Vec<&str> = rows.iter().filter(|r| s_text.matches_row(dir, r)).map(|r| r.name.as_str()).collect();
        assert_eq!(hits, ["cover_2026.png"]);

        // Blue diamond marked-only filter
        let s_mark = FilterSpec { query: String::new(), marked_only: true, kinds: 0 };
        let hits: Vec<&str> = rows.iter().filter(|r| s_mark.matches_row(dir, r)).map(|r| r.name.as_str()).collect();
        assert_eq!(hits, ["Assets", "cover_2026.png"]);

        // Combined: marked-only AND images
        let s_mark_img = FilterSpec { query: String::new(), marked_only: true, kinds: KIND_IMAGE };
        let hits: Vec<&str> = rows.iter().filter(|r| s_mark_img.matches_row(dir, r)).map(|r| r.name.as_str()).collect();
        assert_eq!(hits, ["cover_2026.png"]);

        // Multi-kind OR filter: Video + Audio
        let s_av = FilterSpec { query: String::new(), marked_only: false, kinds: KIND_VIDEO | KIND_AUDIO };
        let hits: Vec<&str> = rows.iter().filter(|r| s_av.matches_row(dir, r)).map(|r| r.name.as_str()).collect();
        assert_eq!(hits, ["demo.mp4", "bgm_final.mp3"]);

        // Documents filter (txt, pdf, gdoc)
        let s_doc = FilterSpec { query: String::new(), marked_only: false, kinds: KIND_DOC };
        let hits: Vec<&str> = rows.iter().filter(|r| s_doc.matches_row(dir, r)).map(|r| r.name.as_str()).collect();
        assert_eq!(hits, ["readme.txt", "spec.pdf", "notes.gdoc"]);

        // Folders filter
        let s_dir = FilterSpec { query: String::new(), marked_only: false, kinds: KIND_FOLDER };
        let hits: Vec<&str> = rows.iter().filter(|r| s_dir.matches_row(dir, r)).map(|r| r.name.as_str()).collect();
        assert_eq!(hits, ["Assets"]);
    }
}
