//! Dual-pane mode for Rust Explorer:
//! - Dragging a tab onto the center body of another tab fuses them into a joined split tab
//!   and displays both folders side-by-side with a draggable vertical splitter and pane headers.
//! - Double-clicking either half of a joined split tab separates them back into independent tabs.
//! - Focusing or clicking the inactive pane performs an O(1) swap of `ST` ↔ `PartnerPane` with zero
//!   disk reload, while painting/drop-target queries on the inactive pane use an RAII temporary swap.
#![allow(unsafe_op_in_unsafe_fn)]

use crate::*;
use std::{
    cell::RefCell,
    collections::BTreeSet,
    path::PathBuf,
    ptr,
    time::SystemTime,
};
use windows_sys::Win32::{
    Graphics::Gdi::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::Input::KeyboardAndMouse::*,
};

const SPLIT_BAR_CLASS: &str = "RxSplitBar";
const PANE_HDR_CLASS: &str = "RxPaneHdr";
const WM_MOUSELEAVE: u32 = 0x02A3;

pub(crate) const SPLIT_MIN_RATIO: i32 = 200;
pub(crate) const SPLIT_MAX_RATIO: i32 = 800;
pub(crate) const SPLIT_DEFAULT_RATIO: i32 = 500;
pub(crate) const SPLIT_BAR_W: i32 = 6;
pub(crate) const PANE_HDR_H: i32 = 28;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SplitPair {
    pub(crate) left: usize,
    pub(crate) right: usize,
    pub(crate) ratio: i32,
}

impl SplitPair {
    pub(crate) fn contains(self, idx: usize) -> bool {
        idx == self.left || idx == self.right
    }

    pub(crate) fn other(self, idx: usize) -> Option<usize> {
        if idx == self.left {
            Some(self.right)
        } else if idx == self.right {
            Some(self.left)
        } else {
            None
        }
    }

    pub(crate) fn side_of(self, idx: usize) -> Option<Side> {
        if idx == self.left {
            Some(Side::Left)
        } else if idx == self.right {
            Some(Side::Right)
        } else {
            None
        }
    }
}

pub(crate) struct PartnerPane {
    pub(crate) tab_idx: usize,
    pub(crate) list: HWND,
    pub(crate) main_list: HWND,
    pub(crate) glist: HWND,
    pub(crate) grouped_icons: bool,
    pub(crate) groups: Vec<String>,
    pub(crate) collapsed: BTreeSet<String>,
    pub(crate) hidden: Vec<Vec<Row>>,
    pub(crate) dir: PathBuf,
    pub(crate) rows: Vec<Row>,
    pub(crate) labels: Vec<String>,
    pub(crate) thumbs: bool,
    pub(crate) himl: isize,
    pub(crate) ghiml: isize,
    pub(crate) hist: Hist,
    pub(crate) sort_col: usize,
    pub(crate) sort_asc: bool,
    pub(crate) seen_change: Option<SystemTime>,
    pub(crate) searching: Option<String>,
    pub(crate) loaded: bool,
}

impl PartnerPane {
    fn empty(main_list: HWND, glist: HWND, himl: isize, ghiml: isize) -> Self {
        Self {
            tab_idx: 0,
            list: main_list,
            main_list,
            glist,
            grouped_icons: false,
            groups: Vec::new(),
            collapsed: BTreeSet::new(),
            hidden: Vec::new(),
            dir: PathBuf::new(),
            rows: Vec::new(),
            labels: Vec::new(),
            thumbs: false,
            himl,
            ghiml,
            hist: Hist::default(),
            sort_col: 0,
            sort_asc: true,
            seen_change: None,
            searching: None,
            loaded: false,
        }
    }
}

struct DualState {
    pair: Option<SplitPair>,
    partner: Option<PartnerPane>,
    splitter: HWND,
    hdr_left: HWND,
    hdr_right: HWND,
    split_drag: Option<(i32, i32, i32)>, // (start_screen_x, start_ratio, avail_w)
    hover_split: bool,
    hover_hdr: Option<Side>,
    temp_swapped: bool,
}

impl Default for DualState {
    fn default() -> Self {
        Self {
            pair: None,
            partner: None,
            splitter: ptr::null_mut(),
            hdr_left: ptr::null_mut(),
            hdr_right: ptr::null_mut(),
            split_drag: None,
            hover_split: false,
            hover_hdr: None,
            temp_swapped: false,
        }
    }
}

thread_local! {
    static DUAL: RefCell<DualState> = RefCell::new(DualState::default());
}

/// Encodes `(from, target, side)` into a `WM_UI` `LPARAM` for `WM_UI` action 32.
pub(crate) fn encode_split(from: usize, target: usize, side: Side) -> isize {
    let s = usize::from(side == Side::Right);
    ((from & 0x7FFF) | ((target & 0x7FFF) << 15) | (s << 30)) as isize
}

/// Decodes `(from, target, side)` from `WM_UI` action 32's `LPARAM`.
pub(crate) fn decode_split(lp: isize) -> (usize, usize, Side) {
    let v = lp as usize;
    let from = v & 0x7FFF;
    let target = (v >> 15) & 0x7FFF;
    let side = if (v >> 30) & 1 != 0 { Side::Right } else { Side::Left };
    (from, target, side)
}

/// Computes `(move_to, left_idx, right_idx)` when dragging tab `from` onto `target` on `side`.
pub(crate) fn compute_split_reorder(from: usize, target: usize, side: Side) -> (usize, usize, usize) {
    let target_after = if from < target { target - 1 } else { target };
    match side {
        Side::Left => (target_after, target_after, target_after + 1),
        Side::Right => (target_after + 1, target_after, target_after + 1),
    }
}

pub(crate) fn clamp_ratio(r: i32) -> i32 {
    r.clamp(SPLIT_MIN_RATIO, SPLIT_MAX_RATIO)
}

/// Computes `(left_w, right_w)` inside `total_w` minus `sep_w`, keeping each pane at least `min_pane`.
pub(crate) fn pane_widths(total_w: i32, sep_w: i32, ratio: i32, min_pane: i32) -> (i32, i32) {
    let avail = (total_w - sep_w).max(0);
    if avail <= 0 {
        return (0, 0);
    }
    let min_w = min_pane.min(avail / 2);
    let max_w = (avail - min_w).max(min_w);
    let left_w = (((avail as i64) * (clamp_ratio(ratio) as i64)) / 1000) as i32;
    let left_w = left_w.clamp(min_w, max_w);
    (left_w, (avail - left_w).max(0))
}

/// Registers the splitter bar and pane header window classes once.
pub(crate) unsafe fn register_classes(inst: HINSTANCE) {
    RegisterClassW(&WNDCLASSW {
        style: CS_DBLCLKS,
        lpfnWndProc: Some(split_bar_proc),
        hInstance: inst,
        hCursor: LoadCursorW(ptr::null_mut(), IDC_SIZEWE),
        lpszClassName: w(SPLIT_BAR_CLASS).as_ptr(),
        ..std::mem::zeroed()
    });
    RegisterClassW(&WNDCLASSW {
        lpfnWndProc: Some(pane_hdr_proc),
        hInstance: inst,
        hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
        lpszClassName: w(PANE_HDR_CLASS).as_ptr(),
        ..std::mem::zeroed()
    });
}

/// Current split pair, if any.
pub(crate) fn split_pair() -> Option<SplitPair> {
    DUAL.with(|c| c.try_borrow().ok().and_then(|d| d.pair))
}

/// Whether tab index `i` is part of the joined split pair.
pub(crate) fn is_in_pair(i: usize) -> bool {
    split_pair().is_some_and(|p| p.contains(i))
}

/// True when dual-pane is currently visible on screen (active tab belongs to the split pair and partner exists).
pub(crate) fn is_visible() -> bool {
    if desk() {
        return false;
    }
    let active = ST.with(|c| c.try_borrow().map_or(usize::MAX, |s| s.active));
    DUAL.with(|c| {
        c.try_borrow().ok().is_some_and(|d| {
            d.pair.is_some_and(|p| p.contains(active))
                && d.partner.as_ref().is_some_and(|pt| !pt.main_list.is_null())
        })
    })
}

/// True while dragging the vertical dual-pane splitter bar.
pub(crate) fn dragging_splitter() -> bool {
    DUAL.with(|c| c.try_borrow().is_ok_and(|d| d.split_drag.is_some()))
}

/// True when `hwnd` is one of the partner pane's `SysListView32` controls.
pub(crate) fn is_partner_list(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }
    DUAL.with(|c| {
        c.try_borrow().ok().is_some_and(|d| {
            d.partner
                .as_ref()
                .is_some_and(|p| p.main_list == hwnd || p.glist == hwnd)
        })
    })
}

/// Returns the partner's `(main_list, glist, active_list)` when dual-pane is visible.
pub(crate) fn partner_lists() -> Option<(HWND, HWND, HWND)> {
    if !is_visible() {
        return None;
    }
    DUAL.with(|c| {
        c.try_borrow()
            .ok()
            .and_then(|d| d.partner.as_ref().map(|p| (p.main_list, p.glist, p.list)))
    })
}

/// Returns `(hdr_left, hdr_right, splitter)` handles.
pub(crate) fn chrome_widgets() -> (HWND, HWND, HWND) {
    DUAL.with(|c| {
        c.try_borrow()
            .map_or((ptr::null_mut(), ptr::null_mut(), ptr::null_mut()), |d| {
                (d.hdr_left, d.hdr_right, d.splitter)
            })
    })
}

/// Returns which side (`Left` or `Right`) currently holds `ST` (the active pane), or `None` if not visible.
pub(crate) fn active_side() -> Option<Side> {
    if !is_visible() {
        return None;
    }
    let active = ST.with(|c| c.try_borrow().map_or(usize::MAX, |s| s.active));
    split_pair()?.side_of(active)
}

/// Returns the tab index currently shown in the inactive partner pane when dual-pane is visible.
pub(crate) fn partner_tab() -> Option<usize> {
    if !is_visible() {
        return None;
    }
    DUAL.with(|c| {
        c.try_borrow()
            .ok()
            .and_then(|d| d.partner.as_ref().map(|p| p.tab_idx))
    })
}

/// Returns the `(list_hwnd, is_partner)` of whichever pane contains screen point `(sx, sy)` (including margins & headers).
pub(crate) unsafe fn pane_at_screen_pt(sx: i32, sy: i32) -> Option<(HWND, bool)> {
    let active_list = ST.with(|c| c.try_borrow().map_or(ptr::null_mut(), |s| s.list));
    if !is_visible() {
        let lp = (((sy & 0xFFFF) as isize) << 16) | ((sx & 0xFFFF) as isize);
        return crate::ui::over_list_area(active_list, lp).then_some((active_list, false));
    }
    let (_, _, partner_list) = partner_lists()?;
    let (hdr_l, hdr_r, _) = chrome_widgets();
    let act_side = active_side().unwrap_or(Side::Left);
    let (left_list, right_list, left_is_partner) = match act_side {
        Side::Left => (active_list, partner_list, false),
        Side::Right => (partner_list, active_list, true),
    };
    let check_pane = |list: HWND, hdr: HWND, margin_left: i32| -> bool {
        if list.is_null() {
            return false;
        }
        let mut r: RECT = std::mem::zeroed();
        if GetWindowRect(list, &mut r) == 0 {
            return false;
        }
        let mut top = r.top;
        if !hdr.is_null() {
            let mut hr: RECT = std::mem::zeroed();
            if GetWindowRect(hdr, &mut hr) != 0 {
                top = top.min(hr.top);
            }
        }
        sx >= r.left - margin_left && sx < r.right && sy >= top && sy < r.bottom
    };
    if check_pane(left_list, hdr_l, ui::list_margin()) {
        return Some((left_list, left_is_partner));
    }
    if check_pane(right_list, hdr_r, ui::sc(SPLIT_BAR_W)) {
        return Some((right_list, !left_is_partner));
    }
    None
}

/// Returns the folder path of a `RxPaneHdr` handle (`hdr_left` or `hdr_right`), if `hwnd` is one of them.
pub(crate) fn header_drop_dir(hwnd: HWND) -> Option<PathBuf> {
    if hwnd.is_null() || !is_visible() {
        return None;
    }
    let (hl, hr, _) = chrome_widgets();
    let side = if hwnd == hl {
        Side::Left
    } else if hwnd == hr {
        Side::Right
    } else {
        return None;
    };
    let act = active_side()?;
    let dir = if side == act {
        ST.with(|c| c.try_borrow().ok().map(|s| s.dir.clone()))
    } else {
        DUAL.with(|c| {
            c.try_borrow()
                .ok()
                .and_then(|d| d.partner.as_ref().map(|p| p.dir.clone()))
        })
    }?;
    (!no_folder(&dir) && zipx::split_zip(&dir).is_none()).then_some(dir)
}

/// Core O(1) swap of every per-pane field between `ST` (and associated per-view globals) and `PARTNER`.
fn swap_st_and_partner() -> bool {
    DUAL.with(|dc| {
        let Ok(mut d) = dc.try_borrow_mut() else { return false };
        let Some(p) = d.partner.as_mut() else { return false };
        ST.with(|sc| {
            let Ok(mut st) = sc.try_borrow_mut() else { return false };
            std::mem::swap(&mut st.active, &mut p.tab_idx);
            std::mem::swap(&mut st.list, &mut p.list);
            std::mem::swap(&mut st.main_list, &mut p.main_list);
            std::mem::swap(&mut st.glist, &mut p.glist);
            std::mem::swap(&mut st.grouped_icons, &mut p.grouped_icons);
            std::mem::swap(&mut st.groups, &mut p.groups);
            std::mem::swap(&mut st.collapsed, &mut p.collapsed);
            std::mem::swap(&mut st.hidden, &mut p.hidden);
            std::mem::swap(&mut st.dir, &mut p.dir);
            std::mem::swap(&mut st.rows, &mut p.rows);
            std::mem::swap(&mut st.labels, &mut p.labels);
            std::mem::swap(&mut st.thumbs, &mut p.thumbs);
            std::mem::swap(&mut st.himl, &mut p.himl);
            std::mem::swap(&mut st.ghiml, &mut p.ghiml);
            std::mem::swap(&mut st.hist, &mut p.hist);
            let old_col = SORT_COL.swap(p.sort_col, Relaxed);
            p.sort_col = old_col;
            let old_asc = SORT_ASC.swap(p.sort_asc, Relaxed);
            p.sort_asc = old_asc;
            let old_thumbs = THUMBS.swap(st.thumbs, Relaxed);
            let _ = old_thumbs;
            let old_seen = SEEN_CHANGE.replace(p.seen_change);
            p.seen_change = old_seen;
            ui::SEARCHING.with_borrow_mut(|s| std::mem::swap(s, &mut p.searching));
            true
        })
    })
}

/// RAII guard that temporarily swaps `PARTNER` into `ST` if `hwnd` belongs to `PARTNER`,
/// restoring `ST` unconditionally on drop (even on early return).
struct TempSwapGuard(bool);
impl Drop for TempSwapGuard {
    fn drop(&mut self) {
        if self.0 {
            let _ = swap_st_and_partner();
            DUAL.with(|c| {
                if let Ok(mut d) = c.try_borrow_mut() {
                    d.temp_swapped = false;
                }
            });
        }
    }
}

/// Executes `f` with the pane owning `hwnd` installed in `ST`.
/// If `hwnd` is already the active pane (or dual-pane is off), runs `f` directly with zero overhead.
pub(crate) fn with_pane_in_st<R>(hwnd: HWND, f: impl FnOnce() -> R) -> R {
    let need_swap = is_partner_list(hwnd)
        && DUAL.with(|c| c.try_borrow().is_ok_and(|d| !d.temp_swapped));
    if !need_swap {
        return f();
    }
    let swapped = if swap_st_and_partner() {
        DUAL.with(|c| {
            if let Ok(mut d) = c.try_borrow_mut() {
                d.temp_swapped = true;
            }
        });
        true
    } else {
        false
    };
    let _guard = TempSwapGuard(swapped);
    f()
}

/// Permanently switches active focus to the partner pane (`O(1)` swap, zero reload).
pub(crate) unsafe fn activate_partner(h: HWND) -> bool {
    if !is_visible() {
        return false;
    }
    let already_swapped = DUAL.with(|c| c.try_borrow().is_ok_and(|d| d.temp_swapped));
    if already_swapped {
        return false;
    }
    let old_list = ST.with_borrow(|st| st.list);
    if !swap_st_and_partner() {
        return false;
    }
    sync_chrome_to_active(h, old_list);
    true
}

/// Switches focus between Left and Right panes (`F6` shortcut).
pub(crate) unsafe fn toggle_active_pane(h: HWND) -> bool {
    if !activate_partner(h) {
        return false;
    }
    let list = ST.with_borrow(|st| st.list);
    if !list.is_null() {
        SetFocus(list);
    }
    true
}

/// Updates shared window chrome (title, address bar, tabs, sidebar, details, status bar, headers) after a pane swap.
unsafe fn sync_chrome_to_active(h: HWND, prev_list: HWND) {
    let (dir, list, tab, edit) = ST.with_borrow(|st| (st.dir.clone(), st.list, st.tab, st.edit));
    if !h.is_null() {
        SetWindowTextW(h, w(&address_text(&dir)).as_ptr());
    }
    if !edit.is_null() {
        SetWindowTextW(edit, w(&address_text(&dir)).as_ptr());
    }
    if !tab.is_null() {
        ui::place_edit(tab);
        ui::reveal_active_tab();
        InvalidateRect(tab, ptr::null(), 0);
    }
    ui::nav_follow();
    ui::nav_dirty();
    details::refresh();
    if !h.is_null() {
        ui::status_dirty(h);
    }
    invalidate_headers();
    if !prev_list.is_null() {
        InvalidateRect(prev_list, ptr::null(), 0);
    }
    if !list.is_null() {
        InvalidateRect(list, ptr::null(), 0);
    }
    if quicklook::is_open() {
        let (_, _, paths) = selected();
        if paths.len() == 1 {
            quicklook::sync_selection(h, paths[0].clone());
        }
    }
}

/// Repaints both pane header bars (called when navigating or renaming a folder in either pane).
pub(crate) unsafe fn invalidate_headers() {
    let (hl, hr, sp) = chrome_widgets();
    for wnd in [hl, hr, sp] {
        if !wnd.is_null() && IsWindowVisible(wnd) != 0 {
            InvalidateRect(wnd, ptr::null(), 0);
        }
    }
}

/// Lazily creates the partner `SysListView32` pair, vertical splitter bar, and both pane header bars.
unsafe fn ensure_widgets(h: HWND) -> bool {
    let exists = DUAL.with_borrow(|d| d.partner.is_some() && !d.splitter.is_null());
    if exists {
        return true;
    }
    if h.is_null() || desk() {
        return false;
    }
    let inst = GetModuleHandleW(ptr::null());
    let edit = ST.with_borrow(|st| st.edit);

    let main_list = CreateWindowExW(
        0,
        w("SysListView32").as_ptr(),
        ptr::null(),
        WS_CHILD | LVS_REPORT | LVS_OWNERDATA | LVS_EDITLABELS | LVS_SHOWSELALWAYS | LVS_SHAREIMAGELISTS,
        0, 0, 0, 0,
        h,
        ptr::null_mut(),
        inst,
        ptr::null(),
    );
    if main_list.is_null() {
        return false;
    }
    put(main_list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as isize);
    let mut fi: SHFILEINFOW = std::mem::zeroed();
    let il = SHGetFileInfoW(w("C:\\").as_ptr(), 0, &mut fi, size_of::<SHFILEINFOW>() as u32, SHGFI_SYSICONINDEX | SHGFI_SMALLICON);
    put(main_list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, il as isize);
    let himl = listing::pictures::create_imagelist(thumb(), thumb());
    put(main_list, LVM_SETIMAGELIST, LVSIL_NORMAL as usize, himl);
    col(main_list, 0, t!("Имя", "Name", ar: "الاسم", ja: "名前", pt: "Nome", zh: "名称", es: "Nombre", fr: "Nom", tr: "Ad", tw: "名稱", ko: "이름", uk: "Ім'я", de: "Name", pl: "Nazwa"), ui::sc(260));
    col(main_list, 1, t!("Дата изменения", "Date modified", ar: "تاريخ التعديل", ja: "更新日時", pt: "Data de modificação", zh: "修改日期", es: "Fecha de modificación", de: "Änderungsdatum", fr: "Date de modification", tr: "Değiştirilme tarihi", tw: "修改日期", uk: "Дата змінення", pl: "Data modyfikacji"), ui::sc(140));
    col(main_list, 2, t!("Тип", "Type", ar: "النوع", ja: "種類", pt: "Tipo", zh: "类型", es: "Tipo", de: "Typ", tr: "Tür", tw: "類型", ko: "유형", uk: "Тип", pl: "Typ"), ui::sc(120));
    col(main_list, 3, t!("Размер", "Size", ar: "الحجم", ja: "サイズ", pt: "Tamanho", zh: "大小", es: "Tamaño", de: "Größe", fr: "Taille", tr: "Boyut", tw: "大小", ko: "크기", uk: "Розмір", pl: "Rozmiar"), ui::sc(88));
    ui::style_browser_list(main_list, edit);
    if single_click() {
        put(main_list, LVM_SETEXTENDEDLISTVIEWSTYLE, LVS_EX_ONECLICKACTIVATE as usize, LVS_EX_ONECLICKACTIVATE as isize);
    }
    preview::attach(main_list);
    let _ = sh::register_drop(main_list as _, h as isize);

    let glist = CreateWindowExW(
        0,
        w("SysListView32").as_ptr(),
        ptr::null(),
        WS_CHILD | LVS_ICON | LVS_EDITLABELS | LVS_SHOWSELALWAYS | LVS_SHAREIMAGELISTS,
        0, 0, 0, 0,
        h,
        ptr::null_mut(),
        inst,
        ptr::null(),
    );
    let ghiml = if !glist.is_null() {
        put(glist, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as isize);
        let gl = listing::pictures::create_imagelist(thumb(), thumb() + ui::sc(GROUP_HEAD_PAD));
        put(glist, LVM_SETIMAGELIST, LVSIL_NORMAL as usize, gl);
        put(glist, LVM_SETIMAGELIST, LVSIL_SMALL as usize, ui::small_icons());
        ui::style_browser_list(glist, edit);
        if single_click() {
            put(glist, LVM_SETEXTENDEDLISTVIEWSTYLE, LVS_EX_ONECLICKACTIVATE as usize, LVS_EX_ONECLICKACTIVATE as isize);
        }
        preview::attach(glist);
        let _ = sh::register_drop(glist as _, h as isize);
        gl
    } else {
        0
    };

    let splitter = CreateWindowExW(
        0,
        w(SPLIT_BAR_CLASS).as_ptr(),
        ptr::null(),
        WS_CHILD | WS_CLIPSIBLINGS,
        0, 0, 0, 0,
        h,
        ptr::null_mut(),
        inst,
        ptr::null(),
    );
    let hdr_left = CreateWindowExW(
        0,
        w(PANE_HDR_CLASS).as_ptr(),
        ptr::null(),
        WS_CHILD | WS_CLIPSIBLINGS,
        0, 0, 0, 0,
        h,
        ptr::null_mut(),
        inst,
        ptr::null(),
    );
    let hdr_right = CreateWindowExW(
        0,
        w(PANE_HDR_CLASS).as_ptr(),
        ptr::null(),
        WS_CHILD | WS_CLIPSIBLINGS,
        0, 0, 0, 0,
        h,
        ptr::null_mut(),
        inst,
        ptr::null(),
    );
    if !hdr_left.is_null() {
        SetWindowLongPtrW(hdr_left, GWLP_USERDATA, 0);
        let _ = sh::register_drop(hdr_left as _, h as isize);
    }
    if !hdr_right.is_null() {
        SetWindowLongPtrW(hdr_right, GWLP_USERDATA, 1);
        let _ = sh::register_drop(hdr_right as _, h as isize);
    }

    DUAL.with_borrow_mut(|d| {
        d.partner = Some(PartnerPane::empty(main_list, glist, himl, ghiml));
        d.splitter = splitter;
        d.hdr_left = hdr_left;
        d.hdr_right = hdr_right;
    });
    true
}

unsafe fn hide_partner_widgets() {
    DUAL.with_borrow(|d| {
        if let Some(p) = d.partner.as_ref() {
            if !p.main_list.is_null() { ShowWindow(p.main_list, SW_HIDE); }
            if !p.glist.is_null() { ShowWindow(p.glist, SW_HIDE); }
        }
        for wnd in [d.splitter, d.hdr_left, d.hdr_right] {
            if !wnd.is_null() { ShowWindow(wnd, SW_HIDE); }
        }
    });
}

unsafe fn show_partner_widgets() {
    DUAL.with_borrow(|d| {
        if let Some(p) = d.partner.as_ref() {
            if p.grouped_icons {
                if !p.main_list.is_null() { ShowWindow(p.main_list, SW_HIDE); }
                if !p.glist.is_null() { ShowWindow(p.glist, SW_SHOW); }
            } else {
                if !p.glist.is_null() { ShowWindow(p.glist, SW_HIDE); }
                if !p.main_list.is_null() { ShowWindow(p.main_list, SW_SHOW); }
            }
        }
        for wnd in [d.splitter, d.hdr_left, d.hdr_right] {
            if !wnd.is_null() { ShowWindow(wnd, SW_SHOW); }
        }
    });
}

unsafe fn relayout_main(h: HWND) {
    if h.is_null() {
        return;
    }
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(h, &mut cr);
    ui::layout_children(cr.right, cr.bottom);
}

/// Loads `partner_tab_idx`'s directory into `PARTNER` by swapping temporarily into `ST` and calling `listing::load`.
unsafe fn populate_partner(h: HWND, partner_tab_idx: usize) {
    let dir = ST.with_borrow(|st| st.tabs.get(partner_tab_idx).map(|t| t.dir.clone()));
    let Some(dir) = dir else { return };
    DUAL.with_borrow_mut(|d| {
        if let Some(p) = d.partner.as_mut() {
            p.tab_idx = partner_tab_idx;
            p.loaded = false;
        }
    });
    let active_before = ST.with_borrow(|st| st.list);
    if !swap_st_and_partner() {
        return;
    }
    // Load the partner folder using the full existing pipeline (view mode, sort, columns, groups, icons).
    listing::load(h, dir);
    // Reset any in-flight icon marks so the other pane never has stranded ICON_ASKED slots.
    DUAL.with_borrow_mut(|d| {
        if let Some(p) = d.partner.as_mut() {
            for r in p.rows.iter_mut().chain(p.hidden.iter_mut().flatten()) {
                if r.icon == rowicons::ICON_ASKED {
                    r.icon = -1;
                }
            }
        }
    });
    let _ = swap_st_and_partner();
    DUAL.with_borrow_mut(|d| {
        if let Some(p) = d.partner.as_mut() {
            p.loaded = true;
        }
    });
    show_partner_widgets();
    sync_chrome_to_active(h, active_before);
    relayout_main(h);
}

/// Joins tab `from` and tab `target` into a dual-pane split pair (`side` determines whether `from` becomes Left or Right).
pub(crate) unsafe fn split_tabs(h: HWND, from: usize, target: usize, side: Side) {
    if desk() || from == target {
        return;
    }
    let (len, same_pin) = ST.with_borrow(|st| {
        let same = st.tabs.get(from).zip(st.tabs.get(target)).is_some_and(|(a, b)| a.pinned == b.pinned);
        (st.tabs.len(), same)
    });
    if from >= len || target >= len || len < 2 || !same_pin {
        return;
    }

    // Special case: dragging one half of the already-joined split pair onto the other half swaps Left <-> Right.
    if let Some(pair) = split_pair() && pair.contains(from) && pair.contains(target) {
        let want_swap = (from == pair.left && side == Side::Right) || (from == pair.right && side == Side::Left);
        if want_swap {
            ST.with_borrow_mut(|st| {
                st.tabs.swap(pair.left, pair.right);
                if st.active == pair.left {
                    st.active = pair.right;
                } else if st.active == pair.right {
                    st.active = pair.left;
                }
            });
            DUAL.with_borrow_mut(|d| {
                if let Some(p) = d.partner.as_mut() {
                    if p.tab_idx == pair.left {
                        p.tab_idx = pair.right;
                    } else if p.tab_idx == pair.right {
                        p.tab_idx = pair.left;
                    }
                }
            });
            let swapped_pinned = ST.with_borrow(|st| st.tabs.get(pair.left).is_some_and(|t| t.pinned));
            if swapped_pinned {
                navigate::pinned_tabs::mark_touched_and_save();
            }
            let tab = ST.with_borrow(|st| st.tab);
            if !tab.is_null() {
                InvalidateRect(tab, ptr::null(), 0);
            }
            relayout_main(h);
            invalidate_headers();
        }
        return;
    }

    // If another split pair existed, cleanly unsplit it first.
    if split_pair().is_some() {
        unsplit(h);
    }

    if !ensure_widgets(h) {
        return;
    }

    let (move_to, left, right) = compute_split_reorder(from, target, side);
    if move_to != from {
        let moved_pinned = ST.with_borrow_mut(|st| {
            let moved = st.tabs.remove(from);
            let pinned = moved.pinned;
            st.tabs.insert(move_to, moved);
            st.active = navigate::moved_active(st.active, from, move_to);
            pinned
        });
        ui::on_tab_moved(from, move_to);
        if moved_pinned {
            navigate::pinned_tabs::mark_touched_and_save();
        }
    }

    DUAL.with_borrow_mut(|d| {
        d.pair = Some(SplitPair {
            left,
            right,
            ratio: SPLIT_DEFAULT_RATIO,
        });
    });

    let active = ST.with_borrow(|st| st.active);
    let other_idx = if active == left {
        right
    } else if active == right {
        left
    } else {
        // Neither tab was active: load `left` into ST first, then `right` into partner.
        let left_dir = ST.with_borrow(|st| st.tabs[left].dir.clone());
        ST.with_borrow_mut(|st| st.active = left);
        listing::load(h, left_dir);
        right
    };

    populate_partner(h, other_idx);
    let list = ST.with_borrow(|st| st.list);
    if !list.is_null() {
        SetFocus(list);
    }
}

/// Separates the current dual-pane split pair back into two normal independent tabs.
/// If `focus_tab` is `Some(idx)` and `idx` was the inactive partner half, activates `idx` before unsplitting.
pub(crate) unsafe fn unsplit_to(h: HWND, focus_tab: Option<usize>) {
    let Some(pair) = split_pair() else { return };
    if let Some(idx) = focus_tab && partner_tab() == Some(idx) && pair.contains(idx) {
        let _ = activate_partner(h);
    }
    hide_partner_widgets();
    DUAL.with_borrow_mut(|d| {
        d.pair = None;
        d.split_drag = None;
        if let Some(p) = d.partner.as_mut() {
            p.loaded = false;
        }
    });
    let tab = ST.with_borrow(|st| st.tab);
    if !tab.is_null() {
        InvalidateRect(tab, ptr::null(), 0);
    }
    relayout_main(h);
    let list = ST.with_borrow(|st| st.list);
    if !list.is_null() {
        SetFocus(list);
    }
}

/// Unsplits the current pair while keeping whichever pane is currently focused.
pub(crate) unsafe fn unsplit(h: HWND) {
    unsplit_to(h, None);
}

/// Called from `tab_select(h, i)` before running `go_tab`.
/// Returns `true` if `i` was handled in O(1) (the user clicked the partner half of the active split tab).
pub(crate) unsafe fn before_tab_select(h: HWND, i: usize) -> bool {
    let Some(pair) = split_pair() else { return false };
    if is_visible() && partner_tab() == Some(i) {
        let ok = activate_partner(h);
        if ok {
            let list = ST.with_borrow(|st| st.list);
            if !list.is_null() {
                SetFocus(list);
            }
        }
        return ok;
    }
    if !pair.contains(i) {
        // Switching away from the split pair to a 3rd standalone tab: hide partner widgets until returning.
        hide_partner_widgets();
        DUAL.with_borrow_mut(|d| {
            if let Some(p) = d.partner.as_mut() {
                p.loaded = false;
            }
        });
    }
    false
}

/// Called right after `tab_select` / `go_tab` finishes activating tab `i`.
/// If `i` belongs to a remembered split pair whose partner isn't currently shown, restores dual-pane automatically.
pub(crate) unsafe fn after_tab_selected(h: HWND, i: usize) {
    let Some(pair) = split_pair() else { return };
    if let Some(other) = pair.other(i) {
        let already_loaded = DUAL.with_borrow(|d| {
            d.partner
                .as_ref()
                .is_some_and(|p| p.loaded && p.tab_idx == other)
        });
        if !already_loaded && ensure_widgets(h) {
            populate_partner(h, other);
        }
    } else {
        hide_partner_widgets();
        relayout_main(h);
    }
}

/// Called when a new tab is opened and activated (leaves dual-pane view visible state, keeping pair remembered).
pub(crate) unsafe fn on_new_tab_activated(h: HWND) {
    if split_pair().is_some() {
        hide_partner_widgets();
        DUAL.with_borrow_mut(|d| {
            if let Some(p) = d.partner.as_mut() {
                p.loaded = false;
            }
        });
        relayout_main(h);
    }
}

/// Updates split pair indices when a tab is inserted at `at`.
pub(crate) unsafe fn on_tab_inserted(h: HWND, at: usize) {
    let mut need_unsplit = false;
    DUAL.with_borrow_mut(|d| {
        if let Some(pair) = d.pair.as_mut() {
            if at <= pair.left {
                pair.left += 1;
                pair.right += 1;
                if let Some(p) = d.partner.as_mut() && p.tab_idx >= at {
                    p.tab_idx += 1;
                }
            } else if at == pair.right {
                // Inserted directly into the seam between the pair: cleanly separate.
                need_unsplit = true;
            }
        }
    });
    if need_unsplit {
        unsplit(h);
    }
}

/// Updates split pair indices BEFORE tab `i` is removed (unsplit if `i` belongs to the pair).
pub(crate) unsafe fn before_tab_removed(h: HWND, i: usize) {
    let Some(pair) = split_pair() else { return };
    if pair.contains(i) {
        unsplit(h);
    } else if i < pair.left {
        DUAL.with_borrow_mut(|d| {
            if let Some(pair) = d.pair.as_mut() {
                pair.left -= 1;
                pair.right -= 1;
            }
            if let Some(p) = d.partner.as_mut() && p.tab_idx > i {
                p.tab_idx -= 1;
            }
        });
    }
}

/// Updates split pair indices BEFORE tab `from` is moved to `to` (unsplit if either half is moved away).
pub(crate) unsafe fn on_tab_moved(h: HWND, from: usize, to: usize) {
    let Some(pair) = split_pair() else { return };
    if pair.contains(from) {
        unsplit(h);
        return;
    }
    let new_l = navigate::moved_active(pair.left, from, to);
    let new_r = navigate::moved_active(pair.right, from, to);
    if new_r == new_l + 1 {
        DUAL.with_borrow_mut(|d| {
            if let Some(pair) = d.pair.as_mut() {
                pair.left = new_l;
                pair.right = new_r;
            }
            if let Some(p) = d.partner.as_mut() {
                p.tab_idx = navigate::moved_active(p.tab_idx, from, to);
            }
        });
    } else {
        // Another tab was dropped directly between the split halves: separate cleanly.
        unsplit(h);
    }
}

/// Refreshes the inactive partner pane's rows in-place (called after file operations complete or periodic poll).
pub(crate) unsafe fn refresh_partner(h: HWND, force: bool) {
    if !is_visible() {
        return;
    }
    let info = DUAL.with(|c| {
        c.try_borrow().ok().and_then(|d| {
            let p = d.partner.as_ref()?;
            if !p.loaded || p.dir.as_os_str().is_empty() {
                return None;
            }
            Some((p.dir.clone(), p.seen_change, p.sort_col, p.sort_asc, p.list, p.grouped_icons))
        })
    });
    let Some((dir, prev_seen, sort_col, sort_asc, plist, grouped)) = info else { return };
    if no_folder(&dir) || sh::is_portable(&dir) || zipx::split_zip(&dir).is_some() {
        return;
    }
    let now_seen = changed_at(&dir);
    if !force && now_seen == prev_seen {
        return;
    }
    if listing::in_use(plist) {
        return;
    }
    let Some(mut fresh) = listing::rows_of_dir(&dir, (sort_col, sort_asc)) else { return };
    let by = if is_home(&dir) || this_pc(&dir) { None } else { listing::group_for_dir(&dir) };
    let groups = if is_home(&dir) {
        home::group_titles()
    } else if this_pc(&dir) {
        ui::this_pc_group_titles()
    } else {
        listing::group_titles(&fresh, by)
    };
    let collapsed = DUAL.with_borrow(|d| {
        d.partner
            .as_ref()
            .map(|p| p.collapsed.clone())
            .unwrap_or_default()
    });
    let hidden = if grouped {
        vec![]
    } else {
        listing::insert_headers(&mut fresh, &groups, &collapsed)
    };
    let n = fresh.len();
    DUAL.with_borrow_mut(|d| {
        if let Some(p) = d.partner.as_mut() && p.dir == dir {
            p.rows = fresh;
            p.labels.clear();
            p.groups = groups;
            p.hidden = hidden;
            p.seen_change = now_seen;
        }
    });
    with_pane_in_st(plist, || {
        if grouped {
            listing::fill_icon_groups_at(plist, None);
        } else {
            put(plist, LVM_SETITEMCOUNT, n, 2); // LVSICF_NOSCROLL
        }
        InvalidateRect(plist, ptr::null(), 0);
    });
    let _ = h;
}

/// Applies a resolved background disk icon to the partner pane if its directory matches.
pub(crate) unsafe fn place_partner_icon(dir: &Path, i: usize, name: &str, is_dir: bool, icon: i32) {
    if !is_visible() {
        return;
    }
    let redraw = DUAL.with_borrow_mut(|d| {
        let p = d.partner.as_mut()?;
        if p.dir != dir {
            return None;
        }
        let matches = |r: &Row| !r.hdr && r.dir == is_dir && r.name == name;
        let at = if p.rows.get(i).is_some_and(matches) {
            Some(i)
        } else {
            p.rows.iter().position(matches)
        };
        let row = match at {
            Some(idx) => &mut p.rows[idx],
            None => p.hidden.iter_mut().flatten().find(|r| matches(r))?,
        };
        if row.icon < 0 {
            row.icon = icon;
        }
        at.map(|idx| (p.list, idx))
    });
    if let Some((plist, idx)) = redraw && !plist.is_null() {
        put(plist, LVM_REDRAWITEMS, idx, idx as isize);
    }
}

/// Repaints the partner list when shared extension icons or Google Drive overlays finish resolving.
pub(crate) unsafe fn invalidate_partner_list() {
    if let Some((_, _, plist)) = partner_lists() && !plist.is_null() {
        InvalidateRect(plist, ptr::null(), 0);
    }
}

/// Restyles partner lists & widgets on theme or DPI change.
pub(crate) unsafe fn restyle_partner(edit: HWND) {
    let lists = DUAL.with_borrow(|d| {
        d.partner.as_ref().map(|p| (p.main_list, p.glist, p.thumbs, p.grouped_icons))
    });
    if let Some((ml, gl, thumbs, grouped)) = lists {
        if !ml.is_null() {
            with_pane_in_st(ml, || {
                ui::style_browser_list(ml, edit);
                ui::measure_columns(ml, false);
                if thumbs && !grouped {
                    InvalidateRect(ml, ptr::null(), 1);
                }
            });
        }
        if !gl.is_null() {
            with_pane_in_st(gl, || {
                ui::style_browser_list(gl, edit);
                if grouped {
                    InvalidateRect(gl, ptr::null(), 0);
                }
            });
        }
    }
    invalidate_headers();
}

/// Releases partner image lists on window destroy.
pub(crate) unsafe fn cleanup() {
    DUAL.with_borrow_mut(|d| {
        d.pair = None;
        d.split_drag = None;
        if let Some(p) = d.partner.take() {
            if p.himl != 0 { ImageList_Destroy(p.himl as _); }
            if p.ghiml != 0 { ImageList_Destroy(p.ghiml as _); }
        }
        d.splitter = ptr::null_mut();
        d.hdr_left = ptr::null_mut();
        d.hdr_right = ptr::null_mut();
    });
}

// ---------- Splitter bar & Pane header window procedures ----------

unsafe extern "system" fn split_bar_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(h, &mut ps);
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(h, &mut cr);
            let pal = ui::pal();
            let active = DUAL.with(|c| c.try_borrow().is_ok_and(|d| d.hover_split || d.split_drag.is_some()));
            ui::fill_rect_solid(dc, &cr, pal.bg);
            let cx = cr.right / 2;
            let line_col = if active { pal.accent } else { pal.line };
            ui::fill_rect_solid(dc, &RECT { left: cx, top: 0, right: (cx + 1).min(cr.right), bottom: cr.bottom }, line_col);
            let grip_h = ui::sc(36).min(cr.bottom / 3);
            if grip_h > 4 {
                let gy = (cr.bottom - grip_h) / 2;
                let gw = ui::sc(3).max(2);
                let gx = (cr.right - gw) / 2;
                let grip_col = if active { pal.accent } else { winrust_common::style::mix(pal.line, pal.dim, 0.5) };
                ui::fill(dc, RECT { left: gx, top: gy, right: gx + gw, bottom: gy + grip_h }, grip_col, gw);
            }
            EndPaint(h, &ps);
            0
        }
        WM_MOUSEMOVE => {
            let drag = DUAL.with(|c| c.try_borrow().ok().and_then(|d| d.split_drag));
            if let Some((start_sx, start_ratio, avail_w)) = drag {
                let mut sp: POINT = std::mem::zeroed();
                GetCursorPos(&mut sp);
                let delta = ((sp.x - start_sx) as i64 * 1000) / avail_w.max(1) as i64;
                let next = clamp_ratio(start_ratio + delta as i32);
                let changed = DUAL.with_borrow_mut(|d| {
                    if let Some(p) = d.pair.as_mut() && p.ratio != next {
                        p.ratio = next;
                        true
                    } else {
                        false
                    }
                });
                if changed {
                    let parent = GetParent(h);
                    let mut pr: RECT = std::mem::zeroed();
                    GetClientRect(parent, &mut pr);
                    ui::layout_nav_and_list(pr.right, pr.bottom);
                }
                return 0;
            }
            let was = DUAL.with_borrow_mut(|d| std::mem::replace(&mut d.hover_split, true));
            if !was {
                let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
                TrackMouseEvent(&mut tme);
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        WM_MOUSELEAVE => {
            DUAL.with_borrow_mut(|d| d.hover_split = false);
            InvalidateRect(h, ptr::null(), 0);
            0
        }
        WM_LBUTTONDOWN => {
            let mut sp: POINT = std::mem::zeroed();
            GetCursorPos(&mut sp);
            let parent = GetParent(h);
            let (l_rect, r_rect) = {
                let (hl, hr, _) = chrome_widgets();
                let (mut rl, mut rr): (RECT, RECT) = (std::mem::zeroed(), std::mem::zeroed());
                if !hl.is_null() { GetWindowRect(hl, &mut rl); }
                if !hr.is_null() { GetWindowRect(hr, &mut rr); }
                (rl, rr)
            };
            let avail_w = ((l_rect.right - l_rect.left) + (r_rect.right - r_rect.left)).max(200);
            let ratio = split_pair().map_or(SPLIT_DEFAULT_RATIO, |p| p.ratio);
            DUAL.with_borrow_mut(|d| d.split_drag = Some((sp.x, ratio, avail_w)));
            SetCapture(h);
            InvalidateRect(h, ptr::null(), 0);
            let _ = parent;
            0
        }
        WM_LBUTTONUP | WM_CAPTURECHANGED => {
            if DUAL.with_borrow_mut(|d| d.split_drag.take()).is_some() {
                if GetCapture() == h { ReleaseCapture(); }
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        WM_LBUTTONDBLCLK => {
            let changed = DUAL.with_borrow_mut(|d| {
                if let Some(p) = d.pair.as_mut() && p.ratio != SPLIT_DEFAULT_RATIO {
                    p.ratio = SPLIT_DEFAULT_RATIO;
                    true
                } else {
                    false
                }
            });
            if changed {
                let parent = GetParent(h);
                let mut pr: RECT = std::mem::zeroed();
                GetClientRect(parent, &mut pr);
                ui::layout_nav_and_list(pr.right, pr.bottom);
            }
            0
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}

unsafe extern "system" fn pane_hdr_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let side = if GetWindowLongPtrW(h, GWLP_USERDATA) == 0 { Side::Left } else { Side::Right };
    match m {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(h, &mut ps);
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(h, &mut cr);
            let pal = ui::pal();
            let is_active = active_side() == Some(side);
            let is_hover = DUAL.with(|c| c.try_borrow().is_ok_and(|d| d.hover_hdr == Some(side)));
            let bg = if is_active {
                winrust_common::style::mix(pal.bg, pal.accent, 0.10)
            } else if is_hover {
                winrust_common::style::mix(pal.bg, pal.text, 0.06)
            } else {
                winrust_common::style::mix(pal.bg, pal.text, 0.025)
            };
            ui::fill_rect_solid(dc, &cr, bg);
            // Active pane accent indicator along the top edge
            if is_active {
                let bar_h = ui::sc(2).max(2);
                ui::fill_rect_solid(dc, &RECT { left: 0, top: 0, right: cr.right, bottom: bar_h }, pal.accent);
            }
            ui::fill_rect_solid(dc, &RECT { left: 0, top: cr.bottom - 1, right: cr.right, bottom: cr.bottom }, pal.line);

            let dir = if is_active {
                ST.with(|c| c.try_borrow().ok().map(|s| s.dir.clone())).unwrap_or_default()
            } else {
                DUAL.with(|c| c.try_borrow().ok().and_then(|d| d.partner.as_ref().map(|p| p.dir.clone()))).unwrap_or_default()
            };
            let title = label(&dir);
            let full = address_text(&dir);
            let glyph = if this_pc(&dir) { "\u{E7F4}" } else { "\u{E838}" };
            SetBkMode(dc, TRANSPARENT as i32);
            let f_ic = ui::kept_font(13, 400, winrust_common::style::icon_face()) as HFONT;
            let f_tx = ui::kept_font(13, if is_active { 600 } else { 400 }, ui::ui_face()) as HFONT;
            let of = SelectObject(dc, f_ic);
            let ic_col = if is_active { pal.accent } else { pal.dim };
            ui::text(dc, glyph, RECT { left: ui::sc(10), top: 0, right: ui::sc(30), bottom: cr.bottom }, ic_col, DT_CENTER);
            SelectObject(dc, f_tx);
            let display = if !full.is_empty() && full != title {
                format!("{title}   —   {full}")
            } else {
                title
            };
            let tx_col = if is_active { pal.text } else { pal.dim };
            ui::text(dc, &display, RECT { left: ui::sc(32), top: 0, right: cr.right - ui::sc(10), bottom: cr.bottom }, tx_col, DT_LEFT);
            SelectObject(dc, of);
            EndPaint(h, &ps);
            0
        }
        WM_MOUSEMOVE => {
            let changed = DUAL.with_borrow_mut(|d| {
                let prev = d.hover_hdr;
                d.hover_hdr = Some(side);
                prev != Some(side)
            });
            if changed {
                let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
                TrackMouseEvent(&mut tme);
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        WM_MOUSELEAVE => {
            DUAL.with_borrow_mut(|d| {
                if d.hover_hdr == Some(side) {
                    d.hover_hdr = None;
                }
            });
            InvalidateRect(h, ptr::null(), 0);
            0
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
            let parent = GetParent(h);
            if active_side() != Some(side) {
                activate_partner(parent);
            }
            let list = ST.with_borrow(|st| st.list);
            if !list.is_null() {
                SetFocus(list);
            }
            0
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_reorder_places_dragged_tab_on_chosen_side() {
        assert_eq!(compute_split_reorder(0, 1, Side::Left), (0, 0, 1));
        assert_eq!(compute_split_reorder(0, 1, Side::Right), (1, 0, 1));
        assert_eq!(compute_split_reorder(1, 0, Side::Left), (0, 0, 1));
        assert_eq!(compute_split_reorder(1, 0, Side::Right), (1, 0, 1));
        assert_eq!(compute_split_reorder(0, 2, Side::Left), (1, 1, 2));
        assert_eq!(compute_split_reorder(0, 2, Side::Right), (2, 1, 2));
        assert_eq!(compute_split_reorder(2, 0, Side::Left), (0, 0, 1));
        assert_eq!(compute_split_reorder(2, 0, Side::Right), (1, 0, 1));
    }

    #[test]
    fn encode_and_decode_split_round_trip() {
        for from in [0, 1, 7, 42] {
            for target in [0, 2, 15] {
                for side in [Side::Left, Side::Right] {
                    assert_eq!(decode_split(encode_split(from, target, side)), (from, target, side));
                }
            }
        }
    }

    #[test]
    fn pane_widths_respect_ratio_and_minimum_bounds() {
        assert_eq!(pane_widths(1006, 6, 500, 180), (500, 500));
        assert_eq!(pane_widths(1006, 6, 200, 180), (200, 800));
        assert_eq!(pane_widths(1006, 6, 50, 180), (200, 800)); // clamped to 20%
        assert_eq!(pane_widths(1006, 6, 950, 180), (800, 200)); // clamped to 80%
        assert_eq!(pane_widths(306, 6, 500, 180), (150, 150)); // narrow window splits evenly
    }

    #[test]
    fn split_pair_helpers_track_sides_and_partners() {
        let p = SplitPair { left: 1, right: 2, ratio: 500 };
        assert!(p.contains(1) && p.contains(2) && !p.contains(0) && !p.contains(3));
        assert_eq!(p.other(1), Some(2));
        assert_eq!(p.other(2), Some(1));
        assert_eq!(p.other(0), None);
        assert_eq!(p.side_of(1), Some(Side::Left));
        assert_eq!(p.side_of(2), Some(Side::Right));
    }

    #[test]
    fn split_pair_survives_outside_tab_mutations_and_unsplits_when_member_removed() {
        DUAL.with_borrow_mut(|d| {
            d.pair = Some(SplitPair { left: 1, right: 2, ratio: 500 });
        });
        unsafe {
            // Inserting before left shifts pair right
            on_tab_inserted(ptr::null_mut(), 0);
            assert_eq!(split_pair(), Some(SplitPair { left: 2, right: 3, ratio: 500 }));
            // Removing before left shifts pair left
            before_tab_removed(ptr::null_mut(), 0);
            assert_eq!(split_pair(), Some(SplitPair { left: 1, right: 2, ratio: 500 }));
            // Moving an outside tab around the pair keeps it intact
            on_tab_moved(ptr::null_mut(), 0, 3);
            assert_eq!(split_pair(), Some(SplitPair { left: 0, right: 1, ratio: 500 }));
            // Removing a member of the pair unsplits cleanly
            before_tab_removed(ptr::null_mut(), 1);
            assert_eq!(split_pair(), None);
        }
    }
}
