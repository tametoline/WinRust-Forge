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
    pub(crate) view_size: i32,
    pub(crate) thumb_px: i32,
    pub(crate) small_on: bool,
    pub(crate) list_on: bool,
    pub(crate) columns_on: bool,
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
            view_size: view_size(),
            thumb_px: thumb(),
            small_on: viewmode::small(),
            list_on: viewmode::list(),
            columns_on: viewmode::columns(),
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
    temp_swap_depth: u32,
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
            temp_swap_depth: 0,
        }
    }
}

/// Atomically packed `(pane_a_px: u32) | ((pane_b_px: u32) << 32)` for background workers when dual-pane is visible.
/// Both panes' thumbnail pixel sizes stay live even across temporary `TempSwapGuard` swaps with zero race window.
static DUAL_LIVE_PX: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    static DUAL: RefCell<DualState> = RefCell::new(DualState::default());
}

/// True when `px` matches the active pane's `thumb()` or (when dual-pane is visible) either pane's live thumbnail size.
pub(crate) fn is_live_thumb_px(px: i32) -> bool {
    if px <= 0 {
        return false;
    }
    if px == thumb() {
        return true;
    }
    let pair = DUAL_LIVE_PX.load(Relaxed);
    if pair == 0 {
        return false;
    }
    let a = (pair & 0xFFFF_FFFF) as i32;
    let b = (pair >> 32) as i32;
    (a > 0 && px == a) || (b > 0 && px == b)
}

/// Publishes both panes' thumbnail pixel sizes atomically for background icon/thumbnail workers.
pub(crate) fn sync_live_thumb_px() {
    if !is_visible() {
        DUAL_LIVE_PX.store(0, Relaxed);
        return;
    }
    let a = ST.with(|c| c.try_borrow().ok().map_or(0, |st| {
        if st.thumbs && !viewmode::compact_icon() { thumb().max(0) as u32 } else { 0 }
    }));
    let b = DUAL.with(|c| c.try_borrow().ok().and_then(|d| d.partner.as_ref().map(|p| {
        if p.thumbs && !p.small_on && !p.list_on && !p.columns_on { p.thumb_px.max(0) as u32 } else { 0 }
    })).unwrap_or(0));
    DUAL_LIVE_PX.store((a as u64) | ((b as u64) << 32), Relaxed);
}

/// True when dual-pane is visible and both halves currently display non-compact thumbnail/icon views.
pub(crate) fn both_panes_show_thumbs() -> bool {
    if !is_visible() {
        return false;
    }
    let active_on = ST.with(|c| c.try_borrow().is_ok_and(|st| st.thumbs && !viewmode::compact_icon()));
    let partner_on = DUAL.with(|c| {
        c.try_borrow()
            .is_ok_and(|d| d.partner.as_ref().is_some_and(|p| p.thumbs && !p.small_on && !p.list_on && !p.columns_on))
    });
    active_on && partner_on
}

/// Returns `(active_himl, grouped_icons, thumb_px, active_list_hwnd, thumbs_non_compact)` for the partner pane when visible.
pub(crate) fn partner_thumb_target() -> Option<(isize, bool, i32, HWND, bool)> {
    if !is_visible() {
        return None;
    }
    DUAL.with(|c| {
        c.try_borrow().ok().and_then(|d| {
            let p = d.partner.as_ref()?;
            let himl = if p.grouped_icons { p.ghiml } else { p.himl };
            let active_thumbs = p.thumbs && !p.small_on && !p.list_on && !p.columns_on;
            Some((himl, p.grouped_icons, p.thumb_px, p.list, active_thumbs))
        })
    })
}

/// Returns the partner's normal `HIMAGELIST` (`himl` or `ghiml`) matching `target` list HWND, if owned by `PARTNER`.
pub(crate) fn image_list_for_hwnd(target: HWND) -> Option<isize> {
    if target.is_null() {
        return None;
    }
    DUAL.with(|c| {
        c.try_borrow().ok().and_then(|d| {
            let p = d.partner.as_ref()?;
            if p.glist == target {
                Some(p.ghiml)
            } else if p.main_list == target {
                Some(p.himl)
            } else {
                None
            }
        })
    })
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
            let old_vs = VIEW_SIZE.swap(p.view_size, Relaxed);
            p.view_size = old_vs;
            let old_px = THUMB_PX.swap(p.thumb_px, Relaxed);
            p.thumb_px = old_px;
            let old_small = viewmode::swap_small(p.small_on);
            p.small_on = old_small;
            let old_list = viewmode::swap_list(p.list_on);
            p.list_on = old_list;
            let old_cols = viewmode::swap_columns(p.columns_on);
            p.columns_on = old_cols;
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
/// restoring `ST` unconditionally on drop (even on early return or nested re-entrant `WM_PAINT`).
struct TempSwapGuard(bool);
impl Drop for TempSwapGuard {
    fn drop(&mut self) {
        if self.0 {
            let _ = swap_st_and_partner();
            DUAL.with(|c| {
                if let Ok(mut d) = c.try_borrow_mut() {
                    d.temp_swap_depth = d.temp_swap_depth.saturating_sub(1);
                }
            });
        }
    }
}

/// Executes `f` with the pane owning `hwnd` installed in `ST`.
/// Re-entrancy-safe: if an outer temporary swap is active and Windows synchronously sends `WM_PAINT` /
/// `NM_CUSTOMDRAW` / `LVN_GETDISPINFOW` to the other pane (currently parked in `PARTNER`), the nested call
/// swaps it back into `ST` for the duration of `f` and restores the outer state on drop.
pub(crate) fn with_pane_in_st<R>(hwnd: HWND, f: impl FnOnce() -> R) -> R {
    if !is_partner_list(hwnd) {
        return f();
    }
    let swapped = if swap_st_and_partner() {
        DUAL.with(|c| {
            if let Ok(mut d) = c.try_borrow_mut() {
                d.temp_swap_depth += 1;
            }
        });
        true
    } else {
        false
    };
    let _guard = TempSwapGuard(swapped);
    f()
}

/// Temporarily swaps `PARTNER` into `ST` when dual-pane is visible and not already swapped,
/// restoring `ST` unconditionally on drop.
pub(crate) fn with_partner_in_st<R>(f: impl FnOnce() -> R) -> Option<R> {
    if !is_visible() {
        return None;
    }
    let already = DUAL.with(|c| c.try_borrow().is_ok_and(|d| d.temp_swap_depth > 0));
    if already {
        return None;
    }
    if !swap_st_and_partner() {
        return None;
    }
    DUAL.with(|c| {
        if let Ok(mut d) = c.try_borrow_mut() {
            d.temp_swap_depth += 1;
        }
    });
    let _guard = TempSwapGuard(true);
    Some(f())
}

/// Runs `f` with the pane owning `himl` (`ST` or visible `PARTNER`) installed in `ST`.
pub(crate) fn with_pane_of_himl<R>(himl: isize, f: impl FnOnce() -> R) -> Option<R> {
    if himl == 0 {
        return None;
    }
    let in_st = ST.with(|c| c.try_borrow().is_ok_and(|st| st.himl == himl || st.ghiml == himl));
    if in_st {
        return Some(f());
    }
    let in_partner = DUAL.with(|c| {
        c.try_borrow()
            .is_ok_and(|d| d.partner.as_ref().is_some_and(|p| p.himl == himl || p.ghiml == himl))
    });
    if in_partner {
        return with_partner_in_st(f);
    }
    None
}

/// Resets stranded in-flight icon/thumbnail markers on `PARTNER` when `wm::LISTING` bumps,
/// keeping all completed icons (`>= 0`) and thumbnails (`>= 0`) untouched.
pub(crate) fn reset_partner_in_flight() {
    let redraw_list = DUAL.with(|c| {
        let Ok(mut d) = c.try_borrow_mut() else { return ptr::null_mut() };
        let temp_swapped = d.temp_swap_depth > 0;
        let Some(p) = d.partner.as_mut() else { return ptr::null_mut() };
        let mut changed = false;
        for r in p.rows.iter_mut().chain(p.hidden.iter_mut().flatten()) {
            if r.icon == rowicons::ICON_ASKED {
                r.icon = -1;
                changed = true;
            }
            if r.thumb == -1 {
                r.thumb = -2;
                changed = true;
            }
        }
        if changed && !temp_swapped { p.list } else { ptr::null_mut() }
    });
    if !redraw_list.is_null() && is_visible() {
        unsafe { InvalidateRect(redraw_list, ptr::null(), 0); }
    }
}

/// Rebuilds partner image lists and repaints when the global "Always show icons, never thumbnails" toggle flips.
pub(crate) unsafe fn reapply_icons_only() {
    let _ = with_partner_in_st(|| {
        let (himl, ghiml, main_list, glist, active) = ST.with_borrow(|st| (st.himl, st.ghiml, st.main_list, st.glist, st.list));
        let px = thumb();
        if px > 0 {
            let new_himl = if himl != 0 { replace_normal_imagelist(main_list, himl, px, px) } else { 0 };
            let new_ghiml = if ghiml != 0 { replace_normal_imagelist(glist, ghiml, px, px + ui::sc(GROUP_HEAD_PAD)) } else { 0 };
            ST.with_borrow_mut(|st| { st.himl = new_himl; st.ghiml = new_ghiml; });
        }
        listing::pictures::forget_for(himl, ghiml);
        let (cur_h, cur_g) = ST.with_borrow(|st| (st.himl, st.ghiml));
        if cur_h != himl || cur_g != ghiml { listing::pictures::forget_for(cur_h, cur_g); }
        for l in [main_list, glist] {
            if !l.is_null() { InvalidateRect(l, ptr::null(), 1); }
        }
        if !active.is_null() && active != main_list && active != glist {
            InvalidateRect(active, ptr::null(), 1);
        }
    });
}

/// True while `PARTNER` is temporarily swapped into `ST` (e.g. during painting, drop queries, or loading partner).
pub(crate) fn is_temp_swapped() -> bool {
    DUAL.with(|c| c.try_borrow().is_ok_and(|d| d.temp_swap_depth > 0))
}

/// Permanently switches active focus to the partner pane (`O(1)` swap, zero reload).
pub(crate) unsafe fn activate_partner(h: HWND) -> bool {
    if !is_visible() {
        return false;
    }
    let already_swapped = DUAL.with(|c| c.try_borrow().is_ok_and(|d| d.temp_swap_depth > 0));
    if already_swapped {
        return false;
    }
    if filter::is_active() {
        filter::clear_and_restore(h, false);
    }
    let prev_fb_h = filter::bar_height();
    let old_list = ST.with_borrow(|st| st.list);
    if !swap_st_and_partner() {
        return false;
    }
    let (thumbs, dir, rows, main_list, glist, grouped_icons) = ST.with_borrow(|st| {
        (st.thumbs, st.dir.clone(), st.rows.clone(), st.main_list, st.glist, st.grouped_icons)
    });
    filter::on_dir_changed(h, &dir);
    if filter::can_filter_dir(&dir) {
        filter::set_full_rows(&dir, &rows);
    }
    filter::sync_visibility(h);
    let col_mode = thumbs && viewmode::columns() && columns::eligible(&dir);
    let was_cols = columns::is_visible();
    if col_mode {
        if !main_list.is_null() { ShowWindow(main_list, SW_HIDE); }
        if !glist.is_null() { ShowWindow(glist, SW_HIDE); }
        columns::sync_to_dir(h, &dir, &rows);
        show_partner_widgets();
        relayout_main(h);
    } else if was_cols {
        columns::set_visible(h, false);
        if grouped_icons {
            if !main_list.is_null() { ShowWindow(main_list, SW_HIDE); }
            if !glist.is_null() { ShowWindow(glist, SW_SHOW); }
        } else {
            if !glist.is_null() { ShowWindow(glist, SW_HIDE); }
            if !main_list.is_null() { ShowWindow(main_list, SW_SHOW); }
        }
        show_partner_widgets();
        relayout_main(h);
    } else if filter::bar_height() != prev_fb_h {
        relayout_main(h);
    }
    sync_live_thumb_px();
    sync_chrome_to_active(h, old_list);
    true
}

/// Switches focus between Left and Right panes (`F6` shortcut).
pub(crate) unsafe fn toggle_active_pane(h: HWND) -> bool {
    if !activate_partner(h) {
        return false;
    }
    let target = if columns::is_visible() { columns::window() } else { ST.with_borrow(|st| st.list) };
    if !target.is_null() {
        SetFocus(target);
    }
    true
}

/// Updates shared window chrome (title, address bar, tabs, sidebar, details, status bar, headers) after a pane swap.
unsafe fn sync_chrome_to_active(h: HWND, prev_list: HWND) {
    let (dir, list, tab, edit) = ST.with_borrow(|st| (st.dir.clone(), st.list, st.tab, st.edit));
    if !h.is_null() {
        SetWindowTextW(h, w(&window_title(&dir)).as_ptr());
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
    DUAL_LIVE_PX.store(0, Relaxed);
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
    DUAL.with_borrow_mut(|d| d.temp_swap_depth += 1);
    // Load the partner folder using the full existing pipeline (view mode, sort, columns, groups, icons).
    listing::load(h, dir);
    // Reset any in-flight marks on the swapped-out active pane so neither pane has stranded requests.
    DUAL.with_borrow_mut(|d| {
        if let Some(p) = d.partner.as_mut() {
            for r in p.rows.iter_mut().chain(p.hidden.iter_mut().flatten()) {
                if r.icon == rowicons::ICON_ASKED {
                    r.icon = -1;
                }
                if r.thumb == -1 {
                    r.thumb = -2;
                }
            }
        }
    });
    let _ = swap_st_and_partner();
    DUAL.with_borrow_mut(|d| {
        d.temp_swap_depth = d.temp_swap_depth.saturating_sub(1);
        if let Some(p) = d.partner.as_mut() {
            p.loaded = true;
        }
    });
    sync_live_thumb_px();
    show_partner_widgets();
    sync_chrome_to_active(h, active_before);
    relayout_main(h);
    invalidate_partner_list();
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
    let target = if columns::is_visible() { columns::window() } else { ST.with_borrow(|st| st.list) };
    if !target.is_null() {
        SetFocus(target);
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
            let target = if columns::is_visible() { columns::window() } else { ST.with_borrow(|st| st.list) };
            if !target.is_null() {
                SetFocus(target);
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

/// Current directory of the inactive dual-pane partner, when dual-pane mode is visible and loaded.
pub(crate) fn partner_dir() -> Option<PathBuf> {
    if !is_visible() {
        return None;
    }
    DUAL.with(|c| {
        c.try_borrow().ok().and_then(|d| {
            let p = d.partner.as_ref()?;
            (p.loaded && !p.dir.as_os_str().is_empty()).then(|| p.dir.clone())
        })
    })
}

/// Snapshot produced off the UI thread for the inactive dual-pane folder.
pub(crate) struct PartnerSnapshot {
    dir: PathBuf,
    seen: Option<SystemTime>,
    rows: Vec<Row>,
}

struct PartnerPollJob {
    hw: isize,
    dir: PathBuf,
    prev_seen: Option<SystemTime>,
    sort: (usize, bool),
    force: bool,
}

/// Schedules an asynchronous refresh of the inactive partner pane off the UI thread so periodic timer 11 ticks
/// never block on a sleeping HDD or slow drive shown in the inactive half.
pub(crate) unsafe fn refresh_partner(h: HWND, force: bool) {
    use std::sync::{Mutex, atomic::AtomicBool, mpsc::{SyncSender, TrySendError, sync_channel}};
    static PARTNER_BUSY: AtomicBool = AtomicBool::new(false);
    static TX: Mutex<Option<SyncSender<PartnerPollJob>>> = Mutex::new(None);
    if !is_visible() || h.is_null() {
        return;
    }
    let info = DUAL.with(|c| {
        c.try_borrow().ok().and_then(|d| {
            let p = d.partner.as_ref()?;
            if !p.loaded || p.dir.as_os_str().is_empty() {
                return None;
            }
            Some((p.dir.clone(), p.seen_change, p.sort_col, p.sort_asc, p.list))
        })
    });
    let Some((dir, prev_seen, sort_col, sort_asc, plist)) = info else { return };
    if no_folder(&dir) || sh::is_portable(&dir) || zipx::split_zip(&dir).is_some() || listing::in_use(plist) {
        return;
    }
    if PARTNER_BUSY.swap(true, Relaxed) {
        return;
    }
    let job = PartnerPollJob { hw: h as isize, dir, prev_seen, sort: (sort_col, sort_asc), force };
    let Ok(mut slot) = TX.lock() else {
        PARTNER_BUSY.store(false, Relaxed);
        return;
    };
    if slot.is_none() {
        let (tx, rx) = sync_channel::<PartnerPollJob>(1);
        if std::thread::Builder::new().name("partner-poll".into()).spawn(move || {
            while let Ok(job) = rx.recv() {
                struct Reset<'a>(&'a AtomicBool);
                impl Drop for Reset<'_> { fn drop(&mut self) { self.0.store(false, Relaxed); } }
                let _reset = Reset(&PARTNER_BUSY);
                let now_seen = changed_at(&job.dir);
                if !job.force && now_seen == job.prev_seen {
                    continue;
                }
                let Some(rows) = listing::rows_of_dir(&job.dir, job.sort) else { continue };
                let _ = wm::PARTNER_REFRESH.post(job.hw, PartnerSnapshot { dir: job.dir, seen: now_seen, rows });
            }
        }).is_ok() {
            *slot = Some(tx);
        } else {
            PARTNER_BUSY.store(false, Relaxed);
            return;
        }
    }
    if let Some(tx) = slot.as_ref() {
        match tx.try_send(job) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => { PARTNER_BUSY.store(false, Relaxed); }
            Err(TrySendError::Disconnected(_)) => { *slot = None; PARTNER_BUSY.store(false, Relaxed); }
        }
    }
}

/// Applies an asynchronously polled partner snapshot to the inactive dual-pane list on the UI thread.
pub(crate) unsafe fn apply_partner_refresh(h: HWND, snap: PartnerSnapshot) {
    if !is_visible() {
        return;
    }
    let info = DUAL.with(|c| {
        c.try_borrow().ok().and_then(|d| {
            let p = d.partner.as_ref()?;
            if !p.loaded || p.dir != snap.dir {
                return None;
            }
            Some((p.list, p.grouped_icons, p.collapsed.clone()))
        })
    });
    let Some((plist, grouped, collapsed)) = info else { return };
    if listing::in_use(plist) {
        return;
    }
    let PartnerSnapshot { dir, seen: now_seen, rows: mut fresh } = snap;
    let by = if is_home(&dir) || this_pc(&dir) { None } else { listing::group_for_dir(&dir) };
    let groups = if is_home(&dir) {
        home::group_titles()
    } else if this_pc(&dir) {
        ui::this_pc_group_titles()
    } else {
        listing::group_titles(&fresh, by)
    };
    let hidden = if grouped {
        vec![]
    } else {
        listing::insert_headers(&mut fresh, &groups, &collapsed)
    };
    let n = fresh.len();
    DUAL.with_borrow_mut(|d| {
        if let Some(p) = d.partner.as_mut() && p.dir == dir {
            // Preserve valid thumbnail slots and resolved icons across in-place partner refreshes.
            let p_himl = if p.grouped_icons { p.ghiml } else { p.himl };
            if p.thumbs && !p.small_on && !p.list_on && !p.columns_on && p_himl != 0 {
                listing::pictures::carry_for(p_himl, &p.rows, &mut fresh);
            }
            let prev_icons: std::collections::HashMap<&str, (bool, i32)> = p
                .rows
                .iter()
                .filter(|r| !r.hdr && r.icon >= 0)
                .map(|r| (r.name.as_str(), (r.dir, r.icon)))
                .collect();
            for r in &mut fresh {
                if !r.hdr && r.icon < 0 && let Some(&(was_dir, ic)) = prev_icons.get(r.name.as_str()) && was_dir == r.dir {
                    r.icon = ic;
                }
            }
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
    DUAL_LIVE_PX.store(0, Relaxed);
    let partner = DUAL.with_borrow_mut(|d| {
        d.pair = None;
        d.split_drag = None;
        d.splitter = ptr::null_mut();
        d.hdr_left = ptr::null_mut();
        d.hdr_right = ptr::null_mut();
        d.partner.take()
    });
    if let Some(p) = partner {
        ui::drive_tiles::leave(p.main_list);
        ui::drive_tiles::leave(p.glist);
        listing::pictures::forget_for(p.himl, p.ghiml);
        if p.himl != 0 { listing::pictures::destroy_imagelist(p.himl); }
        if p.ghiml != 0 { listing::pictures::destroy_imagelist(p.ghiml); }
    }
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

    #[test]
    fn dual_pane_isolates_thumbicons_thumbnails_drive_tiles_and_view_modes() {
        let _lock = wm::LISTING_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _off = icons_only::force_for_test(false);
        let old_px = THUMB_PX.swap(96, Relaxed);
        let old_vs = VIEW_SIZE.swap(96, Relaxed);
        let old_small = viewmode::swap_small(false);
        let old_list = viewmode::swap_list(true); // Active pane in List view (compact_icon() == true)
        thumbicons::clear_cache();
        thumbicons::forget_slots();
        listing::pictures::clear_caches();
        listing::pictures::clear_inbox();
        let era = wm::LISTING.bump();
        let cg = listing::pictures::cache_gen();
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX { dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_LISTVIEW_CLASSES });
            let inst = GetModuleHandleW(ptr::null());
            let host = CreateWindowExW(0, w("STATIC").as_ptr(), ptr::null(), WS_POPUP, 0, 0, 400, 300, ptr::null_mut(), ptr::null_mut(), inst, ptr::null());
            let lv_a = CreateWindowExW(0, w("SysListView32").as_ptr(), ptr::null(), WS_CHILD | LVS_ICON | LVS_OWNERDATA | LVS_SHAREIMAGELISTS, 0, 0, 180, 280, host, ptr::null_mut(), inst, ptr::null());
            let lv_b = CreateWindowExW(0, w("SysListView32").as_ptr(), ptr::null(), WS_CHILD | LVS_ICON | LVS_OWNERDATA | LVS_SHAREIMAGELISTS, 200, 0, 180, 280, host, ptr::null_mut(), inst, ptr::null());
            let himl_a = listing::pictures::create_imagelist(96, 96);
            let himl_b = listing::pictures::create_imagelist(48, 48);
            put(lv_a, LVM_SETIMAGELIST, LVSIL_NORMAL as usize, himl_a);
            put(lv_b, LVM_SETIMAGELIST, LVSIL_NORMAL as usize, himl_b);

            let prev_st = ST.with_borrow_mut(|st| {
                let old = (
                    st.list, st.main_list, st.glist, st.grouped_icons, st.thumbs,
                    st.himl, st.ghiml, st.dir.clone(), std::mem::take(&mut st.rows),
                    std::mem::take(&mut st.tabs), st.active,
                );
                st.list = lv_a;
                st.main_list = lv_a;
                st.glist = ptr::null_mut();
                st.grouped_icons = false;
                st.thumbs = true; // List view on pane A
                st.himl = himl_a;
                st.ghiml = 0;
                st.dir = PathBuf::from(r"C:\PaneA");
                st.rows = vec![Row { display_date: None, name: "a.txt".into(), dir: false, size: 1, time: 10, icon: -1, thumb: -2, hdr: false, grp: -1 }];
                st.tabs = vec![Tab::new(PathBuf::from(r"C:\PaneA")), Tab::new(PathBuf::from(r"C:\PaneB"))];
                st.active = 0;
                old
            });

            let mut partner = PartnerPane::empty(lv_b, ptr::null_mut(), himl_b, 0);
            partner.tab_idx = 1;
            partner.dir = PathBuf::from(r"C:\PaneB");
            partner.thumbs = true;
            partner.view_size = 48;
            partner.thumb_px = 48;
            partner.small_on = false;
            partner.list_on = false; // Medium Icons (48px) on pane B
            partner.loaded = true;
            partner.rows = vec![Row { display_date: None, name: "photo.png".into(), dir: false, size: 1, time: 20, icon: -1, thumb: -1, hdr: false, grp: -1 }];
            DUAL.with_borrow_mut(|d| {
                d.pair = Some(SplitPair { left: 0, right: 1, ratio: 500 });
                d.partner = Some(partner);
            });
            sync_live_thumb_px();

            // 1. View-mode swap isolates List view (Pane A) from Medium Icons 48px (Pane B),
            //    and nested re-entrant `with_pane_in_st` (e.g. RedrawWindow painting Pane A while Pane B is swapped in)
            //    correctly restores Pane A into ST so neither pane ever paints blank.
            assert!(viewmode::list() && viewmode::compact_icon() && thumb() == 96);
            assert!(is_live_thumb_px(48), "partner pane's 48px icon size must be live for workers");
            with_pane_in_st(lv_b, || {
                assert_eq!(ST.with_borrow(|st| st.list), lv_b);
                assert!(!viewmode::list() && !viewmode::compact_icon() && thumb() == 48 && view_size() == 48);
                with_pane_in_st(lv_a, || {
                    assert_eq!(ST.with_borrow(|st| st.list), lv_a, "nested repaint of Pane A must see Pane A in ST");
                    assert!(viewmode::list() && thumb() == 96);
                });
                assert_eq!(ST.with_borrow(|st| st.list), lv_b, "dropping inner guard must restore Pane B in ST");
            });
            assert_eq!(ST.with_borrow(|st| st.list), lv_a);
            assert!(!is_temp_swapped());
            assert!(viewmode::list() && thumb() == 96 && view_size() == 96);

            // 2. Placeholder icons installed in himl_a must NEVER collide with himl_b, and drain installs into himl_b even while Pane A is in List view.
            let px96 = vec![0xFF11_2233u32; 96 * 96].into_boxed_slice();
            let px48 = vec![0xFF44_88CCu32; 48 * 48].into_boxed_slice();
            thumbicons::seed_test_cache(77, 96, px96);
            thumbicons::seed_test_cache(77, 48, px48);
            assert_eq!(thumbicons::thumb_icon(ptr::null_mut(), himl_a, false, 77, false, None), Some(0));
            assert_eq!(ImageList_GetImageCount(himl_a as _), 1);
            assert_eq!(ImageList_GetImageCount(himl_b as _), 0);
            // Asking for sys=77 on partner himl_b with a real HWND must NOT return himl_a's slot 0; it queues a publish for himl_b.
            let got_before_drain = with_pane_in_st(lv_b, || thumbicons::thumb_icon(host, himl_b, false, 77, false, Some(0)));
            assert_eq!(got_before_drain, None, "partner must not inherit active pane's slot from a different HIMAGELIST");
            thumbicons::drain(host);
            assert_eq!(ImageList_GetImageCount(himl_b as _), 1, "drain must install placeholder directly into partner's himl_b");
            let got_after_drain = with_pane_in_st(lv_b, || thumbicons::thumb_icon(host, himl_b, false, 77, false, Some(0)));
            assert_eq!(got_after_drain, Some(0));

            // Emptying Pane A's himl_a must NOT clear Pane B's himl_b placeholder slots.
            ImageList_Remove(himl_a as _, -1);
            listing::pictures::forget_for(himl_a, 0);
            let still_cached = with_pane_in_st(lv_b, || thumbicons::thumb_icon(host, himl_b, false, 77, false, Some(0)));
            assert_eq!(still_cached, Some(0), "forgetting Pane A's himl must leave Pane B's slots intact");

            // 3. Real thumbnails delivered to pictures::drain install into Partner's himl_b and update Partner's row (not stranded at -1).
            let dib48 = desk_icons::pixels_to_hbitmap(&vec![0xFFAA_5500u32; 48 * 48], 48) as isize;
            listing::pictures::enqueue(host as isize, era, cg, 0, PathBuf::from(r"C:\PaneB\photo.png"), 20, 1, 48, dib48);
            listing::pictures::drain(host);
            let partner_thumb = DUAL.with_borrow(|d| d.partner.as_ref().unwrap().rows[0].thumb);
            assert!(partner_thumb >= 0, "partner thumbnail must install into partner himl instead of staying stranded at -1 (got {partner_thumb})");
            assert_eq!(ImageList_GetImageCount(himl_b as _), 2);

            // 4. Leaving This PC drive tiles on Pane B must NOT destroy Pane A's tile image list.
            ui::drive_tiles::lay_out(lv_a, 16);
            let tiles_a = put(lv_a, LVM_GETIMAGELIST, LVSIL_NORMAL as usize, 0);
            assert_ne!(tiles_a, himl_a);
            ui::drive_tiles::leave(lv_b);
            assert_eq!(put(lv_a, LVM_GETIMAGELIST, LVSIL_NORMAL as usize, 0), tiles_a, "leaving Pane B must keep Pane A's drive tiles intact");
            ui::drive_tiles::leave(lv_a);
            assert_eq!(put(lv_a, LVM_GETIMAGELIST, LVSIL_NORMAL as usize, 0), himl_a, "leaving Pane A restores Pane A's himl");

            // Clean up test state cleanly.
            DUAL_LIVE_PX.store(0, Relaxed);
            DUAL.with_borrow_mut(|d| {
                d.pair = None;
                d.partner = None;
            });
            ST.with_borrow_mut(|st| {
                st.list = prev_st.0;
                st.main_list = prev_st.1;
                st.glist = prev_st.2;
                st.grouped_icons = prev_st.3;
                st.thumbs = prev_st.4;
                st.himl = prev_st.5;
                st.ghiml = prev_st.6;
                st.dir = prev_st.7;
                st.rows = prev_st.8;
                st.tabs = prev_st.9;
                st.active = prev_st.10;
            });
            DestroyWindow(lv_b);
            DestroyWindow(lv_a);
            DestroyWindow(host);
            listing::pictures::destroy_imagelist(himl_a);
            listing::pictures::destroy_imagelist(himl_b);
        }
        thumbicons::clear_cache();
        thumbicons::forget_slots();
        listing::pictures::clear_caches();
        listing::pictures::clear_inbox();
        THUMB_PX.store(old_px, Relaxed);
        VIEW_SIZE.store(old_vs, Relaxed);
        let _ = viewmode::swap_small(old_small);
        let _ = viewmode::swap_list(old_list);
    }
}
