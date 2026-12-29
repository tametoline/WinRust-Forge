//! rust-explorer: macOS Finder-style Column View (Miller Columns, `Ctrl+Shift+7`).
//!
//! Displays the folder hierarchy as horizontally scrollable side-by-side columns:
//! - Ancestor folders lead into the active column with a subtle trail highlight and `>` chevrons.
//! - Single-clicking a folder immediately previews its contents in the column to the right;
//!   clicking inside that column, double-clicking, or pressing `→` enters it (`←` steps back left).
//! - Single-clicking a file displays a rightmost Preview Column with thumbnail/icon and metadata.
//! - Per-column vertical scroll, Shift+Wheel / HWheel horizontal scroll, draggable column dividers,
//!   Ctrl/Shift multi-select, inline F2 rename, OLE drag-and-drop, and full Explorer shortcuts (`Space`
//!   Quick Look, `Ctrl+C/X/V/Z/Y/A`, `Delete`, right-click menus, color labels, Google Drive badges).
#![allow(unsafe_op_in_unsafe_fn)]

mod paint;
mod wnd;

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    ptr,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering as AOrd},
        mpsc,
    },
};

use crate::*;

pub(crate) const COL_DEFAULT_W_DIP: i32 = 220;
pub(crate) const COL_MIN_W_DIP: i32 = 130;
pub(crate) const COL_MAX_W_DIP: i32 = 520;
pub(crate) const COL_HDR_H_DIP: i32 = 26;
pub(crate) const PREVIEW_DEFAULT_W_DIP: i32 = 270;
pub(crate) const PREVIEW_MIN_W_DIP: i32 = 200;
pub(crate) const PREVIEW_MAX_W_DIP: i32 = 460;
pub(crate) const HSCROLL_H_DIP: i32 = 12;
pub(crate) const VSCROLL_W_DIP: i32 = 8;
pub(crate) const DIVIDER_GRIP_DIP: i32 = 6;

const DIR_CACHE_MAX: usize = 64;

pub(super) const WM_COL_DIR: u32 = WM_APP + 61;
pub(super) const WM_COL_PREVIEW: u32 = WM_APP + 62;
pub(super) const WM_COL_ICON: u32 = WM_APP + 63;

#[derive(Clone)]
pub(super) struct Column {
    pub(super) dir: PathBuf,
    pub(super) rows: Vec<Row>,
    pub(super) sort: (usize, bool),
    pub(super) selected: Vec<usize>,
    pub(super) anchor: Option<usize>,
    pub(super) focus_row: Option<usize>,
    pub(super) trail_name: Option<String>,
    pub(super) scroll_y: i32,
    pub(super) width_dip: i32,
    pub(super) loading: bool,
    pub(super) error: Option<String>,
}

impl Column {
    pub(super) fn new(dir: PathBuf, width_dip: i32, sort: (usize, bool), loading: bool) -> Self {
        Self {
            dir,
            rows: Vec::new(),
            sort,
            selected: Vec::new(),
            anchor: None,
            focus_row: None,
            trail_name: None,
            scroll_y: 0,
            width_dip,
            loading,
            error: None,
        }
    }

    pub(super) fn primary_row(&self) -> Option<usize> {
        self.focus_row
            .filter(|&i| i < self.rows.len() && self.selected.contains(&i))
            .or_else(|| self.selected.first().copied().filter(|&i| i < self.rows.len()))
    }

    pub(super) fn selected_paths(&self) -> Vec<PathBuf> {
        self.selected
            .iter()
            .filter_map(|&i| self.rows.get(i))
            .filter(|r| !r.hdr && !is_special_row(&r.name))
            .map(|r| crate::exact::row_path(&self.dir, &r.name))
            .collect()
    }
}

pub(super) struct PreviewState {
    pub(super) path: PathBuf,
    pub(super) name: String,
    pub(super) size: u64,
    pub(super) time: u64,
    pub(super) type_text: String,
    pub(super) bmp: isize,
    pub(super) dims: Option<(u32, u32)>,
    pub(super) loading: bool,
}

impl Drop for PreviewState {
    fn drop(&mut self) {
        if self.bmp != 0 {
            unsafe { windows_sys::Win32::Graphics::Gdi::DeleteObject(self.bmp as _) };
            self.bmp = 0;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DragKind {
    /// Dragging a column's right-edge divider: `(col_index, start_client_x, start_width_dip)`.
    Divider(usize, i32, i32),
    /// Dragging the preview column's right-edge divider: `(start_client_x, start_width_dip)`.
    PreviewDivider(i32, i32),
    /// Dragging the bottom horizontal scrollbar thumb: `(start_client_x, start_scroll_x)`.
    HScroll(i32, i32),
    /// Dragging a column's vertical scrollbar thumb: `(col_index, start_client_y, start_scroll_y)`.
    VScroll(usize, i32, i32),
    /// Potential OLE drag-out from a column row; `activate_on_up` defers window activation until mouse-up when started inactive.
    RowDrag {
        ci: usize,
        ri: usize,
        start_x: i32,
        start_y: i32,
        activate_on_up: bool,
        toggle_ctrl_on_up: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum DropLit {
    Row(usize, usize),
    Col(usize),
}

pub(super) struct ColState {
    pub(super) hwnd: HWND,
    pub(super) main: HWND,
    pub(super) visible: bool,
    pub(super) last_tab: Option<usize>,
    pub(super) cols: Vec<Column>,
    pub(super) active_col: usize,
    pub(super) preview: Option<PreviewState>,
    pub(super) preview_w_dip: i32,
    pub(super) scroll_x: i32,
    pub(super) hover: Option<(usize, usize)>,
    pub(super) hover_mark: Option<(usize, usize)>,
    pub(super) hover_sort: Option<usize>,
    pub(super) hover_divider: Option<usize>,
    pub(super) hover_preview_divider: bool,
    pub(super) drag: Option<DragKind>,
    pub(super) drop_lit: Option<DropLit>,
    pub(super) dir_cache: HashMap<String, ((usize, bool), Vec<Row>)>,
    pub(super) saved_widths: HashMap<String, i32>,
    pub(super) type_buf: String,
    pub(super) type_at: Option<std::time::Instant>,
    pub(super) rename_edit: HWND,
    pub(super) rename_target: Option<(usize, usize, PathBuf, String, bool)>,
}

impl Default for ColState {
    fn default() -> Self {
        Self {
            hwnd: ptr::null_mut(),
            main: ptr::null_mut(),
            visible: false,
            last_tab: None,
            cols: Vec::new(),
            active_col: 0,
            preview: None,
            preview_w_dip: PREVIEW_DEFAULT_W_DIP,
            scroll_x: 0,
            hover: None,
            hover_mark: None,
            hover_sort: None,
            hover_divider: None,
            hover_preview_divider: false,
            drag: None,
            drop_lit: None,
            dir_cache: HashMap::new(),
            saved_widths: HashMap::new(),
            type_buf: String::new(),
            type_at: None,
            rename_edit: ptr::null_mut(),
            rename_target: None,
        }
    }
}

thread_local! {
    pub(super) static CS: RefCell<ColState> = RefCell::new(ColState::default());
    pub(super) static EXT_ICONS: RefCell<HashMap<String, i32>> = RefCell::new(HashMap::new());
    pub(super) static PATH_ICONS: RefCell<HashMap<String, i32>> = RefCell::new(HashMap::new());
    pub(super) static PATH_ICONS_ASKED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    pub(super) static RENAME_OLD_PROC: Cell<isize> = const { Cell::new(0) };
}

pub(super) static DIR_GEN: AtomicU64 = AtomicU64::new(1);
pub(super) static PREVIEW_GEN: AtomicU64 = AtomicU64::new(1);

pub(super) struct DirAnswer {
    pub(super) dir: PathBuf,
    pub(super) sort: (usize, bool),
    pub(super) rows: Result<Vec<Row>, String>,
}

pub(super) struct PreviewAnswer {
    pub(super) epoch: u64,
    pub(super) path: PathBuf,
    pub(super) bmp: isize,
    pub(super) dims: Option<(u32, u32)>,
}

pub(super) struct IconAnswer {
    pub(super) key: String,
    pub(super) icon: i32,
}

static DIR_INBOX: OnceLock<Mutex<Vec<DirAnswer>>> = OnceLock::new();
static PREVIEW_DONE: OnceLock<Mutex<Option<PreviewAnswer>>> = OnceLock::new();
static ICON_INBOX: OnceLock<Mutex<Vec<IconAnswer>>> = OnceLock::new();
static DIR_TX: OnceLock<mpsc::Sender<(u64, isize, PathBuf, (usize, bool))>> = OnceLock::new();
static PREVIEW_TX: OnceLock<mpsc::Sender<(u64, isize, PathBuf, i32)>> = OnceLock::new();
static ICON_TX: OnceLock<mpsc::Sender<(isize, String, PathBuf)>> = OnceLock::new();

pub(super) fn dir_inbox() -> &'static Mutex<Vec<DirAnswer>> {
    DIR_INBOX.get_or_init(|| Mutex::new(Vec::new()))
}

pub(super) fn preview_done() -> &'static Mutex<Option<PreviewAnswer>> {
    PREVIEW_DONE.get_or_init(|| Mutex::new(None))
}

pub(super) fn icon_inbox() -> &'static Mutex<Vec<IconAnswer>> {
    ICON_INBOX.get_or_init(|| Mutex::new(Vec::new()))
}

pub(super) fn norm_key(p: &Path) -> String {
    p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase()
}

/// Builds the chain from `anchor` down to `target` (inclusive) when `target` is `anchor` or inside `anchor`.
/// Returns `None` if `target` is outside `anchor`.
pub(crate) fn relative_chain(anchor: &Path, target: &Path) -> Option<Vec<PathBuf>> {
    let rel = target.strip_prefix(anchor).ok()?;
    let mut chain = vec![anchor.to_path_buf()];
    let mut cur = anchor.to_path_buf();
    for comp in rel.components() {
        cur.push(comp.as_os_str());
        chain.push(cur.clone());
    }
    Some(chain)
}

/// Computes the child entry name inside `parent` that leads directly to `child`.
pub(crate) fn child_name_of(parent: &Path, child: &Path) -> Option<String> {
    let rel = child.strip_prefix(parent).ok()?;
    let first = rel.components().next()?;
    Some(first.as_os_str().to_string_lossy().into_owned())
}

/// Row height in physical pixels for column entries (follows Explorer's compact/comfortable setting).
pub(super) fn row_h_px() -> i32 {
    ui::sc(if compact::on() { 26 } else { 32 })
}

/// Per-column mini-header height in physical pixels.
pub(super) fn hdr_h_px() -> i32 {
    ui::sc(COL_HDR_H_DIP)
}

/// Compact sort badge label rendered at the right of each column mini-header (e.g. `"名前 ↑"`, `"更新 ↓"`).
pub(super) fn sort_chip_label((col, asc): (usize, bool)) -> String {
    let name = match col {
        1 => t!(
            "Дата", "Date",
            ja: "更新", zh: "日期", ko: "날짜",
            de: "Datum", fr: "Date", es: "Fecha", pt: "Data",
            tw: "日期", tr: "Tarih", ar: "التاريخ", uk: "Дата", pl: "Data"
        ),
        2 => t!(
            "Тип", "Type",
            ja: "種類", zh: "类型", ko: "유형",
            de: "Typ", fr: "Type", es: "Tipo", pt: "Tipo",
            tw: "類型", tr: "Tür", ar: "النوع", uk: "Тип", pl: "Typ"
        ),
        3 => t!(
            "Размер", "Size",
            ja: "サイズ", zh: "大小", ko: "크기",
            de: "Größe", fr: "Taille", es: "Tamaño", pt: "Tamanho",
            tw: "大小", tr: "Boyut", ar: "الحجم", uk: "Розмір", pl: "Rozmiar"
        ),
        4 if marks::on() => marks::sort_chip_name(),
        _ => t!(
            "Имя", "Name",
            ja: "名前", zh: "名称", ko: "이름",
            de: "Name", fr: "Nom", es: "Nombre", pt: "Nome",
            tw: "名稱", tr: "Ad", ar: "الاسم", uk: "Ім'я", pl: "Nazwa"
        ),
    };
    let arrow = if asc { '↑' } else { '↓' };
    format!("{name} {arrow}")
}

/// Horizontal pixel width of column `c` (scaled by current window DPI).
pub(super) fn col_w_px(col: &Column) -> i32 {
    ui::sc(col.width_dip.clamp(COL_MIN_W_DIP, COL_MAX_W_DIP))
}

/// Horizontal pixel width of the preview column (scaled by current window DPI).
pub(super) fn preview_w_px(st: &ColState) -> i32 {
    if st.preview.is_some() {
        ui::sc(st.preview_w_dip.clamp(PREVIEW_MIN_W_DIP, PREVIEW_MAX_W_DIP))
    } else {
        0
    }
}

/// Total horizontal width of all columns plus optional preview column (physical px).
pub(super) fn total_content_w(st: &ColState) -> i32 {
    st.cols.iter().map(col_w_px).sum::<i32>() + preview_w_px(st)
}

/// Starting X coordinate (before `scroll_x`) of column `idx`.
pub(super) fn col_left_unscrolled(st: &ColState, idx: usize) -> i32 {
    st.cols.iter().take(idx).map(col_w_px).sum()
}

/// Clamps `scroll_x` to `[0, max(0, total - view_w)]`.
pub(super) fn clamp_scroll_x(scroll: i32, total_w: i32, view_w: i32) -> i32 {
    scroll.clamp(0, (total_w - view_w).max(0))
}

/// Clamps a column's vertical scroll offset to `[0, max(0, content_h - view_h)]`.
pub(super) fn clamp_scroll_y(scroll: i32, row_count: usize, row_h: i32, view_h: i32) -> i32 {
    let content_h = row_count as i32 * row_h + ui::sc(8);
    scroll.clamp(0, (content_h - view_h).max(0))
}

/// Adjusts `scroll_x` so the span `[span_l, span_r]` (unscrolled px) is visible inside `view_w`.
pub(super) fn ensure_x_visible(scroll_x: i32, span_l: i32, span_r: i32, total_w: i32, view_w: i32) -> i32 {
    if view_w <= 0 {
        return 0;
    }
    let mut s = scroll_x;
    if span_r > s + view_w {
        s = span_r - view_w;
    }
    if span_l < s {
        s = span_l;
    }
    clamp_scroll_x(s, total_w, view_w)
}

/// Adjusts `scroll_y` so `row` is visible inside `view_h`.
pub(super) fn ensure_row_visible(scroll_y: i32, row: usize, row_count: usize, row_h: i32, view_h: i32) -> i32 {
    if view_h <= 0 || row_h <= 0 {
        return 0;
    }
    let top = row as i32 * row_h;
    let bot = top + row_h;
    let mut s = scroll_y;
    if bot > s + view_h {
        s = bot - view_h;
    }
    if top < s {
        s = top;
    }
    clamp_scroll_y(s, row_count, row_h, view_h)
}

/// True when Column View is currently active and showing in the browser window.
pub(crate) fn is_visible() -> bool {
    CS.with(|c| c.try_borrow().is_ok_and(|s| s.visible && !s.hwnd.is_null()))
}

/// Returns the Column View child HWND (or null if not created yet).
pub(crate) fn window() -> HWND {
    CS.with(|c| c.try_borrow().map_or(ptr::null_mut(), |s| s.hwnd))
}

/// Returns the Column View HWND as `isize` (0 when absent) for OLE drop matching.
pub(crate) fn window_isize() -> isize {
    window() as isize
}

/// True when `h` is the Column View window itself (not the inline rename edit box).
pub(crate) fn is_hwnd(h: HWND) -> bool {
    !h.is_null() && CS.with(|c| c.try_borrow().is_ok_and(|s| s.visible && s.hwnd == h))
}

/// Whether `dir` can be rendered in Column View (real folders, ZIPs, portable devices — not This PC / Home / Network / Search / Desktop).
pub(crate) fn eligible(dir: &Path) -> bool {
    !desk() && !ui::searching() && !dir.as_os_str().is_empty() && !no_folder(dir) && unc_server(dir).is_none()
}

/// True when `dir` is already an open column, an ancestor of the leftmost column, or a descendant of it
/// (e.g. Backspace / Up button / address-bar breadcrumb inside the current Column View session).
pub(crate) fn is_related_to_open(dir: &Path) -> bool {
    let cur_tab = ST.with(|c| c.try_borrow().ok().map(|st| st.active));
    CS.with(|c| {
        let Ok(s) = c.try_borrow() else { return false };
        if !s.visible || s.cols.is_empty() || s.last_tab != cur_tab {
            return false;
        }
        let target = norm_key(dir);
        if s.cols.iter().any(|col| norm_key(&col.dir) == target) {
            return true;
        }
        let root = &s.cols[0].dir;
        relative_chain(dir, root).is_some() || relative_chain(root, dir).is_some()
    })
}

/// Shows or hides the Column View child window (hiding clears active columns/drag/rename overlays).
pub(crate) unsafe fn set_visible(main: HWND, show: bool) {
    if show {
        wnd::ensure_window(main);
    }
    let hwnd = CS.with_borrow_mut(|s| {
        if !show {
            s.cols.clear();
            s.active_col = 0;
            s.preview = None;
            s.scroll_x = 0;
            s.last_tab = None;
            s.drag = None;
            s.drop_lit = None;
            s.hover = None;
            s.hover_mark = None;
            s.hover_sort = None;
            if !s.rename_edit.is_null() {
                let edit = s.rename_edit;
                s.rename_edit = ptr::null_mut();
                s.rename_target = None;
                unsafe { DestroyWindow(edit); }
            }
        }
        s.visible = show && !s.hwnd.is_null();
        s.hwnd
    });
    if !hwnd.is_null() {
        unsafe { ShowWindow(hwnd, if show { SW_SHOW } else { SW_HIDE }); }
    }
}

/// Returns `(hwnd, active_col_dir, selected_paths)` when Column View is active.
pub(crate) fn selected() -> Option<(HWND, PathBuf, Vec<PathBuf>)> {
    CS.with(|c| {
        let s = c.try_borrow().ok()?;
        if !s.visible || s.hwnd.is_null() {
            return None;
        }
        let col = s.cols.get(s.active_col)?;
        Some((s.hwnd, col.dir.clone(), col.selected_paths()))
    })
}

/// Selects all rows in the active column (`Ctrl+A`).
pub(crate) fn select_all() {
    let hwnd = CS.with_borrow_mut(|s| {
        if !s.visible {
            return ptr::null_mut();
        }
        if let Some(col) = s.cols.get_mut(s.active_col) {
            col.selected = (0..col.rows.len()).filter(|&i| !col.rows[i].hdr).collect();
            col.focus_row = col.selected.first().copied();
            col.anchor = col.focus_row;
            if col.selected.len() != 1 {
                s.preview = None;
            }
        }
        s.hwnd
    });
    if !hwnd.is_null() {
        unsafe { InvalidateRect(hwnd, ptr::null(), 0); }
        let main = CS.with_borrow(|s| s.main);
        if !main.is_null() {
            details::refresh();
            unsafe { ui::status_dirty(main); }
        }
    }
}

/// Selects the given full paths in the active column (e.g. after F5 refresh, paste, new folder, or rename).
pub(crate) fn select_paths(paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    let wanted: HashSet<String> = paths.iter().map(|p| norm_key(p)).collect();
    let (hwnd, main, preview_req) = CS.with_borrow_mut(|s| {
        if !s.visible {
            return (ptr::null_mut(), ptr::null_mut(), None);
        }
        let view_h = wnd::rows_view_h(s.hwnd);
        let rh = row_h_px();
        let active = s.active_col;
        let mut preview_req = None;
        if let Some(col) = s.cols.get_mut(active) {
            let hits: Vec<usize> = col
                .rows
                .iter()
                .enumerate()
                .filter(|(_, r)| !r.hdr && wanted.contains(&norm_key(&crate::exact::row_path(&col.dir, &r.name))))
                .map(|(i, _)| i)
                .collect();
            if !hits.is_empty() {
                col.selected = hits;
                col.focus_row = col.selected.first().copied();
                col.anchor = col.focus_row;
                if let Some(first) = col.focus_row {
                    col.scroll_y = ensure_row_visible(col.scroll_y, first, col.rows.len(), rh, view_h);
                }
                if col.selected.len() == 1 {
                    let row_i = col.selected[0];
                    if let Some(r) = col.rows.get(row_i) {
                        if !r.dir {
                            preview_req = Some((crate::exact::row_path(&col.dir, &r.name), r.name.clone(), r.size, r.time));
                        }
                    }
                } else {
                    s.preview = None;
                }
            }
        }
        (s.hwnd, s.main, preview_req)
    });
    if let Some((path, name, size, time)) = preview_req {
        wnd::request_preview(path, name, size, time);
    }
    if !hwnd.is_null() {
        unsafe { InvalidateRect(hwnd, ptr::null(), 0); }
    }
    if !main.is_null() {
        details::refresh();
        unsafe { ui::status_dirty(main); }
    }
}

/// Synchronizes Column View with `dir` and its freshly loaded `rows` (called from `listing::load_rows`).
/// Mirrors macOS Finder's Column View anchoring:
/// - Opening a folder starts with `dir` itself as the leftmost column (not the drive root).
/// - Drilling down appends columns to the right.
/// - Stepping up above the leftmost column (`Backspace` / `↑` / breadcrumb) prepends parent column(s) on the left
///   while keeping the child column you came from visible to its right.
pub(crate) fn sync_to_dir(main: HWND, dir: &Path, rows: &[Row]) {
    unsafe { set_visible(main, true); }
    let clean_rows: Vec<Row> = rows.iter().filter(|r| !r.hdr).cloned().collect();
    let active_order = (SORT_COL.load(Relaxed), SORT_ASC.load(Relaxed));
    let cur_tab = ST.with(|c| c.try_borrow().ok().map(|st| st.active));

    let (hwnd, to_load) = CS.with_borrow_mut(|s| {
        s.main = main;
        if s.last_tab != cur_tab {
            s.cols.clear();
            s.active_col = 0;
            s.preview = None;
            s.scroll_x = 0;
            s.last_tab = cur_tab;
        }
        // Cache the fresh unfiltered rows for `dir`
        if !filter::is_active() {
            if s.dir_cache.len() >= DIR_CACHE_MAX {
                s.dir_cache.clear();
            }
            s.dir_cache.insert(norm_key(dir), (active_order, clean_rows.clone()));
        }

        let target_norm = norm_key(dir);
        let existing_idx = s.cols.iter().position(|c| norm_key(&c.dir) == target_norm);
        let mut to_load: Vec<(PathBuf, (usize, bool))> = Vec::new();

        if let Some(idx) = existing_idx {
            // 1. `dir` is already one of our open columns (F5 refresh, Backspace to parent col, breadcrumb)
            let prev_sel_names: HashSet<String> = s.cols[idx]
                .selected
                .iter()
                .filter_map(|&i| s.cols[idx].rows.get(i))
                .map(|r| r.name.to_lowercase())
                .collect();
            let prev_trail = s.cols[idx].trail_name.clone();
            let col = &mut s.cols[idx];
            col.rows = clean_rows;
            col.sort = active_order;
            col.loading = false;
            col.error = None;
            col.selected = col
                .rows
                .iter()
                .enumerate()
                .filter(|(_, r)| prev_sel_names.contains(&r.name.to_lowercase()))
                .map(|(i, _)| i)
                .collect();
            col.focus_row = col.selected.first().copied();
            col.anchor = col.focus_row;
            let keep_child = col.selected.len() == 1
                && col.rows.get(col.selected[0]).is_some_and(|r| r.dir)
                && prev_trail.as_deref().is_some_and(|t| {
                    col.rows
                        .get(col.selected[0])
                        .is_some_and(|r| r.name.eq_ignore_ascii_case(t))
                });
            if !keep_child {
                col.trail_name = None;
                s.cols.truncate(idx + 1);
            }
            s.active_col = idx;
            for k in 0..idx {
                let child_dir = s.cols[k + 1].dir.clone();
                let parent_dir = s.cols[k].dir.clone();
                s.cols[k].trail_name = child_name_of(&parent_dir, &child_dir);
                if let Some(ref tn) = s.cols[k].trail_name {
                    if let Some(pos) = s.cols[k].rows.iter().position(|r| r.name.eq_ignore_ascii_case(tn)) {
                        s.cols[k].selected = vec![pos];
                        s.cols[k].focus_row = Some(pos);
                    }
                }
            }
            if s.cols[idx].selected.len() != 1
                || s.cols[idx]
                    .rows
                    .get(s.cols[idx].selected[0])
                    .is_some_and(|r| r.dir)
            {
                s.preview = None;
            }
        } else if let Some(prefix_chain) = s.cols.first().and_then(|c| relative_chain(dir, &c.dir)) {
            // 2. Stepped UP above the leftmost column (`Backspace` / `↑` / higher breadcrumb):
            //    prepend parent column(s) on the left and keep the old leftmost column beside it.
            let old_first = s.cols.remove(0);
            s.cols.clear();
            let mut prefix_cols: Vec<Column> = Vec::with_capacity(prefix_chain.len());
            for (k, cdir) in prefix_chain.iter().enumerate() {
                let key = norm_key(cdir);
                let width = s.saved_widths.get(&key).copied().unwrap_or(COL_DEFAULT_W_DIP);
                let trail = prefix_chain.get(k + 1).and_then(|next| child_name_of(cdir, next));
                if k == 0 {
                    let mut col = Column::new(cdir.clone(), width, active_order, false);
                    col.rows = clean_rows.clone();
                    col.trail_name = trail.clone();
                    if let Some(ref tn) = trail {
                        if let Some(pos) = col.rows.iter().position(|r| r.name.eq_ignore_ascii_case(tn)) {
                            col.selected = vec![pos];
                            col.focus_row = Some(pos);
                            col.anchor = Some(pos);
                        }
                    }
                    prefix_cols.push(col);
                } else if k + 1 == prefix_chain.len() {
                    let mut col = old_first.clone();
                    col.selected.clear();
                    col.focus_row = None;
                    col.anchor = None;
                    col.trail_name = None;
                    prefix_cols.push(col);
                } else {
                    let want_sort = folders::for_dir(cdir).0;
                    if let Some((cached_sort, mut cached_rows)) = s.dir_cache.get(&key).cloned() {
                        if cached_sort != want_sort {
                            listing::sort_rows_in(&mut cached_rows, Some(cdir), want_sort.0, want_sort.1, None);
                            s.dir_cache.insert(key.clone(), (want_sort, cached_rows.clone()));
                        }
                        let mut col = Column::new(cdir.clone(), width, want_sort, false);
                        col.rows = cached_rows;
                        col.trail_name = trail.clone();
                        if let Some(ref tn) = trail {
                            if let Some(pos) = col.rows.iter().position(|r| r.name.eq_ignore_ascii_case(tn)) {
                                col.selected = vec![pos];
                                col.focus_row = Some(pos);
                                col.anchor = Some(pos);
                            }
                        }
                        prefix_cols.push(col);
                    } else {
                        let mut col = Column::new(cdir.clone(), width, want_sort, true);
                        col.trail_name = trail;
                        prefix_cols.push(col);
                        to_load.push((cdir.clone(), want_sort));
                    }
                }
            }
            s.cols = prefix_cols;
            s.active_col = 0;
            s.preview = None;
        } else if let Some(rel_chain) = s.cols.first().and_then(|c| relative_chain(&c.dir, dir)) {
            // 3. Navigated deeper beneath our existing anchor column: extend rightward from anchor without pulling in drive root.
            let old_cols = std::mem::take(&mut s.cols);
            let mut old_by_key: HashMap<String, Column> =
                old_cols.into_iter().map(|c| (norm_key(&c.dir), c)).collect();
            let last_i = rel_chain.len().saturating_sub(1);

            for (k, cdir) in rel_chain.iter().enumerate() {
                let key = norm_key(cdir);
                let width = s.saved_widths.get(&key).copied().unwrap_or(COL_DEFAULT_W_DIP);
                let trail = rel_chain.get(k + 1).and_then(|next| child_name_of(cdir, next));

                if k == last_i {
                    let mut col = old_by_key
                        .remove(&key)
                        .unwrap_or_else(|| Column::new(cdir.clone(), width, active_order, false));
                    col.dir = cdir.clone();
                    col.rows = clean_rows.clone();
                    col.sort = active_order;
                    col.loading = false;
                    col.error = None;
                    col.selected.clear();
                    col.focus_row = None;
                    col.anchor = None;
                    col.trail_name = None;
                    s.cols.push(col);
                } else {
                    let want_sort = folders::for_dir(cdir).0;
                    if let Some(mut col) = old_by_key.remove(&key) {
                        if col.sort != want_sort {
                            col.sort = want_sort;
                            listing::sort_rows_in(&mut col.rows, Some(cdir), want_sort.0, want_sort.1, None);
                            s.dir_cache.insert(key.clone(), (want_sort, col.rows.clone()));
                        }
                        col.trail_name = trail.clone();
                        if let Some(ref tn) = trail {
                            if let Some(pos) = col.rows.iter().position(|r| r.name.eq_ignore_ascii_case(tn)) {
                                col.selected = vec![pos];
                                col.focus_row = Some(pos);
                                col.anchor = Some(pos);
                            }
                        }
                        s.cols.push(col);
                    } else if let Some((cached_sort, mut cached_rows)) = s.dir_cache.get(&key).cloned() {
                        if cached_sort != want_sort {
                            listing::sort_rows_in(&mut cached_rows, Some(cdir), want_sort.0, want_sort.1, None);
                            s.dir_cache.insert(key.clone(), (want_sort, cached_rows.clone()));
                        }
                        let mut col = Column::new(cdir.clone(), width, want_sort, false);
                        col.rows = cached_rows;
                        col.trail_name = trail.clone();
                        if let Some(ref tn) = trail {
                            if let Some(pos) = col.rows.iter().position(|r| r.name.eq_ignore_ascii_case(tn)) {
                                col.selected = vec![pos];
                                col.focus_row = Some(pos);
                                col.anchor = Some(pos);
                            }
                        }
                        s.cols.push(col);
                    } else {
                        let mut col = Column::new(cdir.clone(), width, want_sort, true);
                        col.trail_name = trail;
                        s.cols.push(col);
                        to_load.push((cdir.clone(), want_sort));
                    }
                }
            }
            s.active_col = last_i;
            s.preview = None;
        } else {
            // 4. Fresh folder (entering Column View or jumping via sidebar/favorites/address bar):
            //    start directly at `dir` as the leftmost column (Finder style).
            let width = s.saved_widths.get(&target_norm).copied().unwrap_or(COL_DEFAULT_W_DIP);
            let mut col = Column::new(dir.to_path_buf(), width, active_order, false);
            col.rows = clean_rows;
            s.cols = vec![col];
            s.active_col = 0;
            s.preview = None;
            s.scroll_x = 0;
        }

        // Scroll horizontally so the active column (and child/preview) is visible
        let view_w = wnd::client_width(s.hwnd);
        let view_h = wnd::rows_view_h(s.hwnd);
        let rh = row_h_px();
        for col in &mut s.cols {
            if let Some(focus) = col.focus_row {
                col.scroll_y = ensure_row_visible(col.scroll_y, focus, col.rows.len(), rh, view_h);
            } else {
                col.scroll_y = clamp_scroll_y(col.scroll_y, col.rows.len(), rh, view_h);
            }
        }
        let span_l = col_left_unscrolled(s, s.active_col);
        let span_r = total_content_w(s);
        let total = span_r;
        s.scroll_x = ensure_x_visible(s.scroll_x, span_l, span_r, total, view_w);
        (s.hwnd, to_load)
    });

    // Queue any uncached intermediate columns right-to-left
    if !to_load.is_empty() && !hwnd.is_null() {
        let epoch = DIR_GEN.fetch_add(1, AOrd::Relaxed) + 1;
        for (cdir, order) in to_load.into_iter().rev() {
            wnd::enqueue_dir_load(epoch, hwnd as isize, cdir, order);
        }
    }
    if !hwnd.is_null() {
        unsafe { InvalidateRect(hwnd, ptr::null(), 0); }
    }
}

/// Selects a row by name in the active column (e.g. after Backspace/Up or New Folder/File),
/// also opening its preview or child column if it's a single entry.
pub(crate) fn select_name(name: &str) {
    let found = CS.with_borrow(|s| {
        if !s.visible {
            return None;
        }
        let ci = s.active_col;
        let pos = s.cols.get(ci)?.rows.iter().position(|r| r.name.eq_ignore_ascii_case(name))?;
        Some((ci, pos))
    });
    if let Some((ci, pos)) = found {
        wnd::select_item(ci, pos, false, false);
    }
}

/// Requests a cheap repaint of Column View (e.g. after clipboard cut, Google Drive overlay, or color label update).
pub(crate) fn repaint() {
    let hwnd = window();
    if !hwnd.is_null() && is_visible() {
        unsafe { InvalidateRect(hwnd, ptr::null(), 0); }
    }
}

/// Refreshes the Preview Column when the global "Always show icons, never thumbnails" toggle flips.
pub(crate) fn on_icons_only_changed() {
    let req = CS.with_borrow_mut(|s| {
        if !s.visible {
            return None;
        }
        let p = s.preview.take()?;
        Some((p.path.clone(), p.name.clone(), p.size, p.time))
    });
    if let Some((path, name, size, time)) = req {
        wnd::request_preview(path, name, size, time);
    }
    repaint();
}

/// Screen coordinates under the active column's primary selected row for `Shift+F10` / `VK_APPS` menus.
pub(crate) fn context_menu_pos() -> POINT {
    wnd::context_menu_pos()
}

/// Re-sorts column `ci` in place, saves its per-folder sort order, and syncs `ST` if `ci` is active.
pub(crate) fn sort_column_at(main: HWND, ci: usize, col_idx: usize, asc: bool) {
    let info = CS.with_borrow_mut(|s| {
        if !s.visible || ci >= s.cols.len() {
            return None;
        }
        let is_active = ci == s.active_col;
        let view_h = wnd::rows_view_h(s.hwnd);
        let rh = row_h_px();
        let col = &mut s.cols[ci];
        let sel_names: HashSet<String> = col
            .selected
            .iter()
            .filter_map(|&i| col.rows.get(i))
            .map(|r| r.name.clone())
            .collect();
        let focus_name = col.focus_row.and_then(|i| col.rows.get(i)).map(|r| r.name.clone());
        let trail = col.trail_name.clone();
        col.sort = (col_idx, asc);
        let cdir = col.dir.clone();
        listing::sort_rows_in(&mut col.rows, Some(&cdir), col_idx, asc, None);
        col.selected = col
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| sel_names.contains(&r.name))
            .map(|(i, _)| i)
            .collect();
        col.focus_row = focus_name
            .and_then(|n| col.rows.iter().position(|r| r.name == n))
            .or_else(|| {
                trail
                    .as_deref()
                    .and_then(|t| col.rows.iter().position(|r| r.name.eq_ignore_ascii_case(t)))
            })
            .or_else(|| col.selected.first().copied());
        col.anchor = col.focus_row;
        if let Some(f) = col.focus_row {
            col.scroll_y = ensure_row_visible(col.scroll_y, f, col.rows.len(), rh, view_h);
        } else {
            col.scroll_y = clamp_scroll_y(col.scroll_y, col.rows.len(), rh, view_h);
        }
        let dir = col.dir.clone();
        let rows = col.rows.clone();
        s.dir_cache.insert(norm_key(&dir), ((col_idx, asc), rows.clone()));
        Some((s.hwnd, dir, rows, is_active))
    });
    let Some((hwnd, dir, rows, is_active)) = info else { return };
    folders::remember_sort_order(main, &dir, (col_idx, asc));
    if is_active {
        SORT_COL.store(col_idx, Relaxed);
        SORT_ASC.store(asc, Relaxed);
        ST.with_borrow_mut(|st| {
            if st.dir == dir {
                st.rows = rows;
            }
        });
        if col_idx == 3 && !desk() {
            listing::calc_dir_folder_sizes(main, true, None);
        }
        if !main.is_null() {
            unsafe { ui::status_dirty(main); }
        }
    }
    if !hwnd.is_null() {
        unsafe { InvalidateRect(hwnd, ptr::null(), 0); }
    }
}

/// Re-sorts the active column when the toolbar Sort button or Sort menu is used.
pub(crate) fn sort_active_column(main: HWND, col_idx: usize, asc: bool) {
    let active = CS.with_borrow(|s| s.visible.then_some(s.active_col));
    if let Some(ci) = active {
        sort_column_at(main, ci, col_idx, asc);
    }
}

/// Re-sorts the active column in place when `listing::sort_column` is invoked.
pub(crate) fn resort_active(col_idx: usize, asc: bool) {
    let info = CS.with_borrow(|s| s.visible.then_some((s.main, s.active_col)));
    if let Some((main, ci)) = info {
        sort_column_at(main, ci, col_idx, asc);
    }
}

/// Syncs folder sizes calculated in `ST.rows` back into the active column and re-sorts by Size.
pub(crate) fn resort_active_from_st() {
    let (dir, st_rows, col_idx, asc) = ST.with_borrow(|st| {
        (st.dir.clone(), st.rows.clone(), SORT_COL.load(Relaxed), SORT_ASC.load(Relaxed))
    });
    let hwnd = CS.with_borrow_mut(|s| {
        if !s.visible {
            return ptr::null_mut();
        }
        let active = s.active_col;
        let Some(col) = s.cols.get_mut(active) else { return ptr::null_mut() };
        if col.dir != dir {
            return ptr::null_mut();
        }
        let sizes: HashMap<String, u64> = st_rows
            .iter()
            .filter(|r| !r.hdr && r.size != SIZE_UNKNOWN)
            .map(|r| (r.name.clone(), r.size))
            .collect();
        for r in &mut col.rows {
            if let Some(&sz) = sizes.get(&r.name) {
                r.size = sz;
            }
        }
        let sel_names: HashSet<String> = col
            .selected
            .iter()
            .filter_map(|&i| col.rows.get(i))
            .map(|r| r.name.clone())
            .collect();
        let focus_name = col.focus_row.and_then(|i| col.rows.get(i)).map(|r| r.name.clone());
        col.sort = (col_idx, asc);
        let cdir = col.dir.clone();
        listing::sort_rows_in(&mut col.rows, Some(&cdir), col_idx, asc, None);
        col.selected = col
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| sel_names.contains(&r.name))
            .map(|(i, _)| i)
            .collect();
        col.focus_row = focus_name
            .and_then(|n| col.rows.iter().position(|r| r.name == n))
            .or_else(|| col.selected.first().copied());
        col.anchor = col.focus_row;
        s.dir_cache.insert(norm_key(&col.dir), (col.sort, col.rows.clone()));
        s.hwnd
    });
    if !hwnd.is_null() {
        unsafe { InvalidateRect(hwnd, ptr::null(), 0); }
    }
}

/// Repaints Column View after theme, DPI, compact, zebra, or color-label changes.
pub(crate) fn restyle() {
    EXT_ICONS.with_borrow_mut(HashMap::clear);
    PATH_ICONS.with_borrow_mut(HashMap::clear);
    PATH_ICONS_ASKED.with_borrow_mut(HashSet::clear);
    let hwnd = window();
    if !hwnd.is_null() && is_visible() {
        unsafe { InvalidateRect(hwnd, ptr::null(), 0); }
    }
}

/// Starts inline rename (`F2`) on the active column's primary selected row.
pub(crate) fn begin_inline_rename(main: HWND) {
    wnd::begin_inline_rename(main);
}

/// Starts inline rename using the Column View's stored parent HWND (for `rename_new`).
pub(crate) fn begin_inline_rename_current() {
    let main = CS.with_borrow(|s| s.main);
    if !main.is_null() {
        wnd::begin_inline_rename(main);
    }
}

/// Resolves OLE drop target at client point `pt` inside Column View, lighting the target row or column.
pub(crate) fn drop_target_at(pt: POINT, dragged: &[PathBuf]) -> Option<crate::sh::DropAt> {
    wnd::drop_target_at(pt, dragged)
}

/// Clears any OLE drop target highlight inside Column View.
pub(crate) fn clear_drop_lit() {
    let hwnd = CS.with_borrow_mut(|s| {
        if s.drop_lit.take().is_some() { s.hwnd } else { ptr::null_mut() }
    });
    if !hwnd.is_null() {
        unsafe { InvalidateRect(hwnd, ptr::null(), 0); }
    }
}

/// Handles `Ctrl+Wheel` / `Wheel` / `HWheel` forwarded from the main message loop when the pointer is over Column View.
pub(crate) fn handle_wheel(msg: &MSG) -> bool {
    wnd::handle_wheel(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_chain_anchors_at_start_folder_without_drive_root() {
        let chain = relative_chain(Path::new(r"G:\マイドライブ\作曲"), Path::new(r"G:\マイドライブ\作曲\鵺の陰陽師\M41"));
        assert_eq!(
            chain,
            Some(vec![
                PathBuf::from(r"G:\マイドライブ\作曲"),
                PathBuf::from(r"G:\マイドライブ\作曲\鵺の陰陽師"),
                PathBuf::from(r"G:\マイドライブ\作曲\鵺の陰陽師\M41"),
            ])
        );
        assert_eq!(
            relative_chain(Path::new(r"G:\マイドライブ\作曲"), Path::new(r"G:\マイドライブ\作曲")),
            Some(vec![PathBuf::from(r"G:\マイドライブ\作曲")])
        );
        assert_eq!(
            relative_chain(Path::new(r"G:\マイドライブ\作曲"), Path::new(r"C:\Users\Downloads")),
            None
        );
        assert_eq!(
            child_name_of(Path::new(r"F:\Projects"), Path::new(r"F:\Projects\WinRust")).as_deref(),
            Some("WinRust")
        );
        assert_eq!(
            child_name_of(Path::new(r"F:\"), Path::new(r"F:\Projects")).as_deref(),
            Some("Projects")
        );
    }

    #[test]
    fn scroll_clamping_and_ensure_visible_stay_in_bounds() {
        assert_eq!(clamp_scroll_x(-50, 900, 600), 0);
        assert_eq!(clamp_scroll_x(500, 900, 600), 300);
        assert_eq!(clamp_scroll_x(50, 400, 600), 0);
        // Active column at [660, 880] in a 600px viewport scrolls right to show it
        assert_eq!(ensure_x_visible(0, 660, 880, 1100, 600), 280);
        // Stepping back left to [220, 440] when scrolled at 400 scrolls left to 220
        assert_eq!(ensure_x_visible(400, 220, 440, 1100, 600), 220);
        // Row visibility vertical clamping
        assert_eq!(ensure_row_visible(0, 15, 30, 26, 260), 156);
        assert_eq!(ensure_row_visible(200, 2, 30, 26, 260), 52);
    }

    #[test]
    fn eligibility_excludes_virtual_roots_and_includes_real_folders() {
        assert!(!eligible(Path::new(THIS_PC)));
        assert!(!eligible(Path::new(HOME)));
        assert!(!eligible(Path::new(NETWORK)));
        assert!(!eligible(Path::new("")));
        assert!(eligible(Path::new(r"C:\")));
        assert!(eligible(Path::new(r"F:\Projects\WinRust")));
    }

    #[test]
    fn sort_chip_label_formats_every_column_and_direction() {
        for c in 0..=4 {
            let up = sort_chip_label((c, true));
            let dn = sort_chip_label((c, false));
            assert!(up.ends_with('↑'), "asc chip should end with up arrow: {up}");
            assert!(dn.ends_with('↓'), "desc chip should end with down arrow: {dn}");
            assert_ne!(up, dn);
        }
    }
}
