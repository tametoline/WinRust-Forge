//! Tab strip overflow layout, scroll state, hit/gap helpers and active-tab reveal (#3461).
#![allow(unsafe_op_in_unsafe_fn)]
use super::*;

/// DPI-scaled pixel metrics for the top tab strip.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TabMetrics {
    pub(crate) top: i32, pub(crate) bottom: i32, pub(crate) pad: i32, pub(crate) gap: i32,
    pub(crate) min_w: i32, pub(crate) max_w: i32, pub(crate) pin_w: i32, pub(crate) pin_sep: i32,
    pub(crate) close_w_min: i32, pub(crate) close_fit: i32,
    pub(crate) close_l: i32, pub(crate) close_r: i32, pub(crate) close_half_h: i32,
    pub(crate) plus_w: i32, pub(crate) nav_w: i32, pub(crate) btn_inset_y: i32, pub(crate) reserve_w: i32,
}

impl TabMetrics {
    pub(crate) fn current() -> Self {
        Self {
            top: sc(8), bottom: sc(36), pad: sc(12), gap: sc(4), min_w: sc(44), max_w: sc(220),
            pin_w: sc(136), pin_sep: sc(10),
            close_w_min: sc(72), close_fit: sc(32), close_l: sc(26), close_r: sc(6), close_half_h: sc(10),
            plus_w: sc(26), nav_w: sc(24), btn_inset_y: sc(2), reserve_w: sc(36),
        }
    }
}

/// Laid-out tab strip. `tabs` and `close` keep real tab indices (`0..n`); off-screen tabs have empty rects.
pub(crate) struct TabStrip {
    pub(crate) tabs: Vec<RECT>, pub(crate) close: Vec<RECT>, pub(crate) prev: RECT, pub(crate) next: RECT,
    pub(crate) plus: RECT, pub(crate) first: usize, pub(crate) visible: usize,
}

#[derive(Clone, Copy)]
struct StripGeom { prev: RECT, next: RECT, plus: RECT, track_l: i32, tw: i32, visible: usize, overflow: bool }

fn strip_geometry(cw: i32, n: usize, m: TabMetrics, close_lock_w: Option<i32>) -> StripGeom {
    let empty = rc(0, 0, 0, 0);
    let (btn_t, btn_b) = (m.top + m.btn_inset_y, m.bottom - m.btn_inset_y);
    if cw <= 0 {
        return StripGeom { prev: empty, next: empty, plus: empty, track_l: 0, tw: 0, visible: 0, overflow: false };
    }
    if n == 0 {
        let pl = m.pad.min((cw - m.plus_w).max(0));
        let pr = (pl + m.plus_w).min(cw);
        return StripGeom { prev: empty, next: empty, plus: rc(pl, btn_t, pr, btn_b), track_l: pl, tw: 0, visible: 0, overflow: false };
    }
    // Normal geometry when all tabs and '+' fit within the right margin.
    let mut tw = ((cw - m.pad * 2 - m.reserve_w) / n as i32 - m.gap).clamp(m.min_w, m.max_w);
    if let Some(lock) = close_lock_w {
        tw = tw.min(lock.clamp(m.min_w, m.max_w));
    }
    let px = m.pad + n as i32 * (tw + m.gap);
    if px + m.plus_w <= cw - m.pad {
        return StripGeom { prev: empty, next: empty, plus: rc(px, btn_t, px + m.plus_w, btn_b), track_l: m.pad, tw, visible: n, overflow: false };
    }
    if n == 1 {
        let pad = m.pad.min(((cw - m.plus_w - m.gap - m.min_w) / 2).max(0));
        let pr = (cw - pad).max(0);
        let pl = (pr - m.plus_w).max(0);
        let track_w = (pl - m.gap - pad).max(0);
        return StripGeom { prev: empty, next: empty, plus: rc(pl, btn_t, pr, btn_b), track_l: pad, tw: track_w, visible: usize::from(track_w > 0), overflow: false };
    }
    // Overflow mode: [<] [visible tabs...] [>] [+], with '+' always inside [0, cw] and disjoint.
    let min_chrome = 2 * m.nav_w + m.plus_w + 3 * m.gap + m.min_w;
    let pad = m.pad.min(((cw - min_chrome) / 2).max(0));
    let pr = (cw - pad).max(0);
    let pl = (pr - m.plus_w).max(0);
    let plus = rc(pl, btn_t, pr, btn_b);
    let (next_r, prev_l) = (pl - m.gap, pad);
    let (next_l, prev_r) = (next_r - m.nav_w, prev_l + m.nav_w);
    let track_l = prev_r + m.gap;
    let track_w = next_l - m.gap - track_l;
    if track_w > 0 {
        let (prev, next) = (rc(prev_l, btn_t, prev_r, btn_b), rc(next_l, btn_t, next_r, btn_b));
        let visible = if track_w >= m.min_w { (((track_w + m.gap) / (m.min_w + m.gap)) as usize).clamp(1, n - 1) } else { 1 };
        let tw = if track_w >= m.min_w { ((track_w + m.gap) / visible as i32 - m.gap).clamp(m.min_w, m.max_w) } else { track_w };
        return StripGeom { prev, next, plus, track_l, tw, visible, overflow: true };
    }
    let track_w = (pl - m.gap).max(0);
    StripGeom { prev: empty, next: empty, plus, track_l: 0, tw: track_w, visible: usize::from(track_w > 0), overflow: true }
}

fn close_rect(t: RECT, tw: i32, is_active: bool, m: TabMetrics) -> RECT {
    // A tab too narrow for a name beside the cross has one only while it is the active one, as in browsers.
    if tw < m.close_fit || (tw < m.close_w_min && !is_active) { return rc(0, 0, 0, 0); }
    let cy = (t.top + t.bottom) / 2;
    rc(t.right - m.close_l, cy - m.close_half_h, t.right - m.close_r, cy + m.close_half_h)
}

/// At the minimum tab width the usual padding consumes the entire space beside the active close button.
#[cfg(test)]
pub(crate) fn tab_caption(t: RECT, close: RECT, colored: bool) -> (RECT, bool) {
    tab_caption_for(t, close, colored, false)
}

pub(crate) fn tab_caption_for(t: RECT, close: RECT, colored: bool, pinned: bool) -> (RECT, bool) {
    let has_close = close.right > close.left;
    let end = if has_close { close.left } else { t.right };
    if pinned {
        let w = t.right - t.left;
        let pin_pad = if w < sc(42) { sc(18) } else { sc(24) };
        let dot = colored && end - (t.left + pin_pad) >= sc(28);
        let left = t.left + pin_pad + if dot { sc(14) } else { sc(2) };
        let right = end - sc(8);
        return (rc(left, t.top, right, t.bottom), dot);
    }
    let compact = has_close && end - t.left < sc(36);
    let dot = colored && !compact && end - t.left >= sc(24);
    let left = t.left + sc(if compact { 2 } else if dot { 26 } else { 14 });
    let right = end - sc(if compact { 1 } else if has_close { 4 } else { 10 });
    (rc(left, t.top, right, t.bottom), dot)
}

fn build_strip(cw: i32, geom: StripGeom, n: usize, active: usize, first: usize, m: TabMetrics, close_lock_w: Option<i32>) -> TabStrip {
    let empty = rc(0, 0, 0, 0);
    let (mut tabs, mut close) = (vec![empty; n], vec![empty; n]);
    let pc = crate::navigate::pinned_tabs::count().min(n);
    let mut plus = geom.plus;
    let mut used_pinned_layout = false;
    if !geom.overflow && pc > 0 && geom.visible == n {
        let pin_w = geom.tw.min(m.pin_w).max(m.min_w);
        let unpinned = n - pc;
        let sep = if unpinned > 0 { m.pin_sep } else { 0 };
        let avail_u = cw - m.pad * 2 - m.reserve_w - pc as i32 * (pin_w + m.gap) - sep;
        let mut unpin_w = if unpinned > 0 {
            (avail_u / unpinned as i32 - m.gap).clamp(m.min_w, m.max_w)
        } else {
            0
        };
        if unpinned > 0 && let Some(lock) = close_lock_w {
            unpin_w = unpin_w.min(lock.clamp(m.min_w, m.max_w));
        }
        let end_x = m.pad + pc as i32 * (pin_w + m.gap) + sep + unpinned as i32 * (unpin_w + m.gap);
        if end_x + m.plus_w <= cw - m.pad {
            for i in 0..pc {
                let l = m.pad + i as i32 * (pin_w + m.gap);
                tabs[i] = rc(l, m.top, l + pin_w, m.bottom);
                close[i] = empty;
            }
            let u_start = m.pad + pc as i32 * (pin_w + m.gap) + sep;
            for j in 0..unpinned {
                let i = pc + j;
                let l = u_start + j as i32 * (unpin_w + m.gap);
                let t = rc(l, m.top, l + unpin_w, m.bottom);
                tabs[i] = t;
                close[i] = close_rect(t, unpin_w, i == active, m);
            }
            plus = rc(end_x, geom.plus.top, end_x + m.plus_w, geom.plus.bottom);
            used_pinned_layout = true;
        }
    }
    if !used_pinned_layout {
        for slot in 0..geom.visible {
            let i = first + slot;
            let l = geom.track_l + slot as i32 * (geom.tw + m.gap);
            let t = rc(l, m.top, l + geom.tw, m.bottom);
            tabs[i] = t;
            close[i] = if i < pc { empty } else { close_rect(t, geom.tw, i == active, m) };
        }
    }
    // Joined split-tab pair: fuse the gap between `pair.left` and `pair.right` so they sit flush ("半分くっついた状態").
    if let Some(pair) = crate::dual::split_pair()
        && pair.right == pair.left + 1
        && pair.left >= first
        && pair.right < first + geom.visible
        && pair.right < n
    {
        let seam = (tabs[pair.left].right + tabs[pair.right].left) / 2;
        tabs[pair.left].right = seam;
        tabs[pair.right].left = seam;
        let lw = tabs[pair.left].right - tabs[pair.left].left;
        let rw = tabs[pair.right].right - tabs[pair.right].left;
        close[pair.left] = if pair.left < pc { empty } else { close_rect(tabs[pair.left], lw, pair.left == active, m) };
        close[pair.right] = if pair.right < pc { empty } else { close_rect(tabs[pair.right], rw, pair.right == active, m) };
    }
    TabStrip { tabs, close, prev: geom.prev, next: geom.next, plus, first, visible: geom.visible }
}

/// Stateful scroll offset and rapid-close width lock for the tab strip. Follows the active tab when selection, width
/// or DPI changes, preserves manual scroll, and freezes tab widths while mouse-closing consecutive tabs (like Edge/Chrome)
/// so the next tab slides directly under a stationary pointer without shifting a gap onto it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TabScrollState {
    first: usize, last_active: usize, last_cw: i32, last_scale: i32, follow_active: bool, wheel_rest: [i32; 2],
    close_lock_w: Option<i32>,
}

impl TabScrollState {
    pub(crate) const fn new() -> Self {
        Self { first: 0, last_active: 0, last_cw: 0, last_scale: 0, follow_active: true, wheel_rest: [0; 2], close_lock_w: None }
    }

    pub(crate) fn resolve(&mut self, cw: i32, n: usize, active: usize, scale_key: i32, m: TabMetrics) -> TabStrip {
        if cw != self.last_cw || scale_key != self.last_scale {
            self.close_lock_w = None;
        }
        if active != self.last_active || cw != self.last_cw || scale_key != self.last_scale {
            (self.follow_active, self.last_active, self.last_cw, self.last_scale) = (true, active, cw, scale_key);
        }
        let geom = strip_geometry(cw, n, m, self.close_lock_w);
        let max_first = n.saturating_sub(geom.visible);
        let mut first = self.first.min(max_first);
        if !geom.overflow {
            (first, self.follow_active) = (0, true);
        } else if self.follow_active && geom.visible > 0 && active < n {
            if active < first { first = active; }
            else if active >= first + geom.visible { first = active + 1 - geom.visible; }
        }
        self.first = first;
        build_strip(cw, geom, n, active, first, m, self.close_lock_w)
    }

    pub(crate) fn lock_close_width(&mut self, w: i32) {
        if w > 0 {
            self.close_lock_w = Some(self.close_lock_w.map_or(w, |cur| cur.min(w)));
        }
    }

    pub(crate) fn unlock_close_width(&mut self) -> bool {
        self.close_lock_w.take().is_some()
    }

    pub(crate) fn scroll(&mut self, delta: i32, cw: i32, n: usize, active: usize, scale_key: i32, m: TabMetrics) -> bool {
        let strip = self.resolve(cw, n, active, scale_key, m);
        let max_first = n.saturating_sub(strip.visible);
        if max_first == 0 || delta == 0 { return false; }
        let next = (self.first as isize + delta as isize).clamp(0, max_first as isize) as usize;
        if next == self.first { return false; }
        (self.first, self.follow_active) = (next, false);
        true
    }

    pub(crate) fn wheel(&mut self, delta: i32, horizontal: bool, cw: i32, n: usize, active: usize, scale_key: i32, m: TabMetrics) -> bool {
        let axis = usize::from(horizontal);
        let (steps, rest) = crate::wheel_steps(self.wheel_rest[axis], delta);
        self.wheel_rest[axis] = rest;
        if steps == 0 { return false; }
        self.scroll(if horizontal { steps } else { -steps }, cw, n, active, scale_key, m)
    }

    pub(crate) fn reveal_active(&mut self) { self.follow_active = true; }

    pub(crate) fn on_removed(&mut self, i: usize, was_active: bool) {
        if was_active { self.follow_active = true; } else {
            if i < self.first { self.first -= 1; }
            if i < self.last_active { self.last_active -= 1; }
        }
    }

    pub(crate) fn on_moved(&mut self, from: usize, to: usize) {
        self.close_lock_w = None;
        self.last_active = crate::navigate::moved_active(self.last_active, from, to);
    }

    pub(crate) fn on_inserted(&mut self, at: usize, activate: bool) {
        self.close_lock_w = None;
        if activate { self.follow_active = true; } else {
            if at <= self.first && self.first > 0 { self.first += 1; }
            if at <= self.last_active { self.last_active += 1; }
        }
    }
}

thread_local! { static TAB_SCROLL: RefCell<TabScrollState> = const { RefCell::new(TabScrollState::new()) }; }

pub(crate) fn lock_tab_close_width(w: i32) {
    TAB_SCROLL.with_borrow_mut(|s| s.lock_close_width(w));
}

pub(crate) fn unlock_tab_close_width() -> bool {
    TAB_SCROLL.with_borrow_mut(TabScrollState::unlock_close_width)
}

pub(crate) fn layout_tabs(cw: i32, n: usize, active: usize) -> TabStrip {
    TAB_SCROLL.with_borrow_mut(|s| s.resolve(cw, n, active, sc(96), TabMetrics::current()))
}

pub(crate) fn scroll_tabs(delta: i32, cw: i32, n: usize, active: usize) -> bool {
    TAB_SCROLL.with_borrow_mut(|s| s.scroll(delta, cw, n, active, sc(96), TabMetrics::current()))
}

pub(crate) fn wheel_tabs(delta: i32, horizontal: bool, cw: i32, n: usize, active: usize) -> bool {
    TAB_SCROLL.with_borrow_mut(|s| s.wheel(delta, horizontal, cw, n, active, sc(96), TabMetrics::current()))
}

/// Ensures the active tab is scrolled into view on the next paint.
pub fn reveal_active_tab() {
    TAB_SCROLL.with_borrow_mut(TabScrollState::reveal_active);
    let tab = ST.with(|c| c.try_borrow().map_or(ptr::null_mut(), |s| s.tab));
    if !tab.is_null() { unsafe { InvalidateRect(tab, ptr::null(), 0); } }
}

pub(crate) fn on_tab_removed(i: usize, was_active: bool) { TAB_SCROLL.with_borrow_mut(|s| s.on_removed(i, was_active)); }
pub(crate) fn on_tab_moved(from: usize, to: usize) { TAB_SCROLL.with_borrow_mut(|s| s.on_moved(from, to)); }
pub(crate) fn on_tab_inserted(at: usize, activate: bool) { TAB_SCROLL.with_borrow_mut(|s| s.on_inserted(at, activate)); }
#[cfg(test)]
pub(crate) fn reset_tab_scroll() { TAB_SCROLL.replace(TabScrollState::new()); }

/// Edge-style cursor-on-edge tab drag geometry (instant, zero freeze timer):
/// - Approaching a neighbor tab `T` (width `W`) from the left:
///   - Mouse cursor `d.x` inside `T`'s near-left edge `[T.left .. T.left + edge_w]` (`~25%` of `W`,
///     clamped to `[14..56] px` scaled and `<= 42% W`) immediately previews Dual Pane `[D | T]` (`Side::Left`).
///   - Moving the cursor past `T.left + edge_w` (away from the edge) immediately cancels merge and slides `T`
///     left in real time (`slot += 1`), leaving a full >100%-tab-width merge-free landing zone.
///   - One continuous sweep never triggers both sides of `T`; to attach to `T`'s other side, drag the cursor
///     back onto `T`'s new near edge.
/// - Approaching a neighbor tab `T` from the right is completely symmetric around `T.right`.
const MERGE_EDGE_PCT: i32 = 25;

fn merge_edge_w(w: i32) -> i32 {
    let pct = (w * MERGE_EDGE_PCT) / 100;
    let max_w = (w * 42) / 100;
    pct.clamp(sc(14), sc(56)).min(max_w.max(1))
}

/// Maps real tab index `i` to its live visual slot index while tab `from` is being dragged to `live_slot`.
pub(crate) fn visual_slot_of(i: usize, from: usize, live_slot: usize) -> usize {
    if i == from {
        live_slot
    } else if from < live_slot && i > from && i <= live_slot {
        i - 1
    } else if live_slot < from && i >= live_slot && i < from {
        i + 1
    } else {
        i
    }
}

/// Inverse of `visual_slot_of`: returns the real tab index currently occupying visual slot `vslot`.
pub(crate) fn real_tab_at_visual_slot(vslot: usize, from: usize, live_slot: usize) -> usize {
    if vslot == live_slot {
        from
    } else if from < live_slot && vslot >= from && vslot < live_slot {
        vslot + 1
    } else if live_slot < from && vslot > live_slot && vslot <= from {
        vslot - 1
    } else {
        vslot
    }
}

/// Computes the dragged tab's horizontal bounds `(left, right)` in chrome client coordinates,
/// keeping the user's original click offset (`grab_dx`) and allowing slight overshoot past partition ends
/// so even a 2-tab strip can smoothly reorder past its neighbor.
pub(crate) fn dragged_tab_bounds(tabs: &[RECT], d: &TabDrag, from_pinned: bool, pinned_count: usize) -> (i32, i32) {
    let len = tabs.len();
    let pc = pinned_count.min(len);
    let (p_start, p_end) = if from_pinned { (0, pc) } else { (pc, len) };
    let vis_first = (p_start..p_end).find(|&i| tabs[i].right > tabs[i].left);
    let vis_last = (p_start..p_end).rev().find(|&i| tabs[i].right > tabs[i].left);
    let w = d.tab_w.max(sc(44));
    let raw_l = d.x - d.grab_dx;
    if let (Some(f), Some(l)) = (vis_first, vis_last) {
        let overshoot = if d.unsplit { (w * 28) / 100 } else { (w * 15) / 100 };
        let min_l = tabs[f].left - overshoot;
        let max_l = tabs[l].right - w + overshoot;
        let cl = raw_l.clamp(min_l, max_l.max(min_l));
        (cl, cl + w)
    } else {
        (raw_l, raw_l + w)
    }
}

/// Updates live tab reordering (`d.slot`), Edge-style near-edge dual-pane merge state (`d.merge`),
/// and pull-apart dual-pane unsplit state (`d.unsplit`).
#[cfg(test)]
pub(crate) fn update_tab_drag(
    d: &mut TabDrag,
    tabs: &[RECT],
    cw: i32,
    from_pinned: bool,
    pinned_count: usize,
) {
    update_tab_drag_with_split(d, tabs, cw, from_pinned, pinned_count, None);
}

/// Updates live tab reordering (`d.slot`), Edge-style near-edge dual-pane merge state (`d.merge`),
/// and pull-apart dual-pane unsplit state (`d.unsplit`) with awareness of the current `split` pair.
/// Pure geometry/state-machine helper (no Win32 calls) so every transition is deterministically unit-tested.
pub(crate) fn update_tab_drag_with_split(
    d: &mut TabDrag,
    tabs: &[RECT],
    cw: i32,
    from_pinned: bool,
    pinned_count: usize,
    split: Option<crate::dual::SplitPair>,
) {
    d.unsplit = false;
    let len = tabs.len();
    if d.from >= len || len == 0 {
        d.merge = None;
        return;
    }
    let pc = pinned_count.min(len);
    let (p_start, p_end) = if from_pinned { (0, pc) } else { (pc, len) };
    if p_start >= p_end {
        d.merge = None;
        return;
    }

    // Forgiving vertical/horizontal tear-off zone (matches Edge/Chrome: tiny vertical drift never detaches)
    let tear_top = -sc(16);
    let tear_bottom = sc(56);
    let tear_x = sc(24);
    d.outside = !from_pinned && (d.x < -tear_x || d.x >= cw + tear_x || d.y < tear_top || d.y >= tear_bottom);
    if d.outside {
        d.merge = None;
        return;
    }

    let vis_first = (p_start..p_end).find(|&i| tabs[i].right > tabs[i].left).unwrap_or(p_start);
    let vis_last = (p_start..p_end).rev().find(|&i| tabs[i].right > tabs[i].left).unwrap_or(p_end - 1);
    d.slot = d.slot.clamp(vis_first, vis_last);

    let cx = d.x;

    // 1. Live real-time reordering: as soon as mouse cursor `cx` moves away from a neighbor's near edge
    //    (past `edge_w` into it), that neighbor slides smoothly out of the way and `d.slot` updates —
    //    leaving a >100%-tab-width merge-free zone so one sweep never triggers both sides of the same tab.
    while d.slot < vis_last {
        let next_vslot = d.slot + 1;
        let nr = tabs[next_vslot];
        if nr.right <= nr.left {
            break;
        }
        let cut_x = nr.left + merge_edge_w(nr.right - nr.left);
        if cx > cut_x {
            d.slot = next_vslot;
        } else {
            break;
        }
    }
    while d.slot > vis_first {
        let prev_vslot = d.slot - 1;
        let pr = tabs[prev_vslot];
        if pr.right <= pr.left {
            break;
        }
        let cut_x = pr.right - merge_edge_w(pr.right - pr.left);
        if cx < cut_x {
            d.slot = prev_vslot;
        } else {
            break;
        }
    }

    // 2. Cursor-on-edge Dual-Pane merge check against the immediate left/right neighbor of `d.slot`:
    //    - Right neighbor `slot + 1`: cursor `cx` on left edge `[nr.left .. nr.left + edge_w]` -> `Side::Left` (`[D | T]`)
    //    - Left neighbor `slot - 1`: cursor `cx` on right edge `[pr.right - edge_w .. pr.right]` -> `Side::Right` (`[T | D]`)
    d.merge = None;
    if d.slot < vis_last {
        let next_vslot = d.slot + 1;
        let nr = tabs[next_vslot];
        if nr.right > nr.left {
            let enter_x = nr.left;
            let cut_x = nr.left + merge_edge_w(nr.right - nr.left);
            if cx >= enter_x && cx <= cut_x {
                let target_real = real_tab_at_visual_slot(next_vslot, d.from, d.slot);
                if target_real != d.from {
                    d.merge = Some((target_real, crate::dual::Side::Left));
                }
            }
        }
    }
    if d.merge.is_none() && d.slot > vis_first {
        let prev_vslot = d.slot - 1;
        let pr = tabs[prev_vslot];
        if pr.right > pr.left {
            let enter_x = pr.right;
            let cut_x = pr.right - merge_edge_w(pr.right - pr.left);
            if cx <= enter_x && cx >= cut_x {
                let target_real = real_tab_at_visual_slot(prev_vslot, d.from, d.slot);
                if target_real != d.from {
                    d.merge = Some((target_real, crate::dual::Side::Right));
                }
            }
        }
    }

    // Suppress no-op self-merge onto the same side of the tab we are ALREADY joined with,
    // while keeping opposite-side swaps (Left <-> Right) and merges with a 3rd tab armed.
    if let Some(sp) = split
        && sp.contains(d.from)
        && let Some((target, side)) = d.merge
        && sp.contains(target)
    {
        let already_same_side = (d.from == sp.left && side == crate::dual::Side::Left)
            || (d.from == sp.right && side == crate::dual::Side::Right);
        if already_same_side {
            d.merge = None;
        }
    }

    // 3. Pull-apart Dual-Pane unsplit: dragging either joined half away from its partner (left half pulled left,
    //    right half pulled right, or moved to another slot without re-merging) arms clean in-place unsplit.
    if let Some(sp) = split
        && sp.contains(d.from)
        && d.merge.is_none()
    {
        let pull = sc(24);
        let pulled_apart = (d.from == sp.right && d.x - d.x0 >= pull)
            || (d.from == sp.left && d.x0 - d.x >= pull);
        if d.slot != d.from || pulled_apart {
            d.unsplit = true;
        }
    }
}

// Smoothly animated X offsets for non-dragged tabs during live real-time tab reordering.
thread_local! {
    static TAB_SLIDE: RefCell<HashMap<usize, (f32, u64)>> = RefCell::new(HashMap::new());
}

pub(crate) fn clear_tab_slide() {
    TAB_SLIDE.with_borrow_mut(HashMap::clear);
}

/// Seeds `TAB_SLIDE` with resting positions at the start of a tab drag so tabs slide smoothly from where they stood.
pub(crate) fn init_tab_slide(tabs: &[RECT], now_ms: u64) {
    TAB_SLIDE.with_borrow_mut(|m| {
        m.clear();
        for (i, r) in tabs.iter().enumerate() {
            if r.right > r.left {
                m.insert(i, (r.left as f32, now_ms));
            }
        }
    });
}

/// Returns the eased current visual `left` coordinate for tab `real_idx` toward `target_left`.
/// Keeps the 60 fps frame timer running (`BUSY = true`) while still sliding.
pub(crate) fn ease_tab_left(real_idx: usize, target_left: i32) -> i32 {
    let target = target_left as f32;
    if !winrust_common::motion::enabled() {
        return target_left;
    }
    let t = now();
    let cur = TAB_SLIDE.with_borrow_mut(|m| {
        let e = m.entry(real_idx).or_insert((target, t));
        let dt = t.saturating_sub(e.1).min(50) as f32;
        e.1 = t;
        let diff = target - e.0;
        if diff.abs() <= 0.6 {
            e.0 = target;
        } else {
            let alpha = 1.0 - (-dt / 42.0).exp();
            e.0 += diff * alpha;
            if (target - e.0).abs() <= 0.6 {
                e.0 = target;
            }
        }
        e.0
    });
    if (target - cur).abs() > 0.6 {
        BUSY.set(true);
    }
    cur.round() as i32
}

/// Center body of another visible tab when dragging tab `from` over the tab bar (legacy helper kept for tests).
#[cfg(test)]
pub(crate) fn tab_merge_target(tabs: &[RECT], from: usize, x: i32, y: i32) -> Option<(usize, crate::dual::Side)> {
    if tabs.len() < 2 || y < 0 || y >= sc(40) {
        return None;
    }
    let from_pinned = crate::navigate::pinned_tabs::is_pinned(from);
    for (i, t) in tabs.iter().enumerate() {
        if i == from || t.right <= t.left || crate::navigate::pinned_tabs::is_pinned(i) != from_pinned {
            continue;
        }
        let w = t.right - t.left;
        let edge = (w / 5).max(4);
        if x >= t.left + edge && x < t.right - edge {
            let side = if x < (t.left + t.right) / 2 {
                crate::dual::Side::Left
            } else {
                crate::dual::Side::Right
            };
            return Some((i, side));
        }
    }
    None
}

/// The gap between the visible tabs (first..=first+visible) nearest to client `x`: where a dragged tab lands.
pub(crate) fn tab_gap(tabs: &[RECT], x: i32) -> usize {
    let mut last_vis = None;
    for (i, t) in tabs.iter().enumerate() {
        if t.right <= t.left { continue; }
        if x < (t.left + t.right) / 2 { return i; }
        last_vis = Some(i);
    }
    last_vis.map_or(tabs.len(), |i| i + 1)
}

/// Client x coordinate of the drag-drop insertion halo for tab gap `slot`.
pub(crate) fn tab_gap_x(tabs: &[RECT], slot: usize, fallback: i32, half_gap: i32) -> i32 {
    let (Some(first), Some(last)) = (tabs.iter().position(|t| t.right > t.left), tabs.iter().rposition(|t| t.right > t.left)) else { return fallback };
    if slot <= first { tabs[first].left - half_gap }
    else if slot > last { tabs[last].right + half_gap }
    else { tabs[slot].left - half_gap }
}

/// Whether the screen coordinates in a wheel message's `lParam` rest over the chrome window's tab bar row.
pub unsafe fn over_tab_bar(lp: LPARAM) -> bool {
    let tab = ST.with(|c| c.try_borrow().map_or(ptr::null_mut(), |s| s.tab));
    if tab.is_null() { return false; }
    let mut pt = POINT { x: (lp & 0xFFFF) as i16 as i32, y: ((lp >> 16) & 0xFFFF) as i16 as i32 };
    if WindowFromPoint(pt) != tab { return false; }
    ScreenToClient(tab, &mut pt);
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(tab, &mut cr);
    pt.x >= 0 && pt.x < cr.right && pt.y >= 0 && pt.y < sc(40)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics_96() -> TabMetrics {
        TabMetrics {
            top: 8, bottom: 36, pad: 12, gap: 4, min_w: 44, max_w: 220, pin_w: 136, pin_sep: 10,
            close_w_min: 72, close_fit: 32, close_l: 26, close_r: 6, close_half_h: 10,
            plus_w: 26, nav_w: 24, btn_inset_y: 2, reserve_w: 36,
        }
    }

    #[test]
    fn issue_3461_width_790_keeps_plus_inside_and_tabs_unclipped() {
        let m = metrics_96();
        let mut s = TabScrollState::new();
        // 15 tabs still fit in normal non-overflow geometry at 790 px / 96 DPI.
        let fit = s.resolve(790, 15, 0, 96, m);
        assert_eq!((fit.first, fit.visible), (0, 15));
        assert_eq!((fit.prev.right, fit.next.right), (0, 0));
        assert_eq!((fit.tabs[0].left, fit.tabs[0].right), (12, 56));
        assert_eq!((fit.tabs[14].left, fit.tabs[14].right), (684, 728));
        assert_eq!((fit.plus.left, fit.plus.right), (732, 758));

        // 16 tabs previously placed '+' at x780..806; now it stays strictly inside and disjoint.
        let ov16 = s.resolve(790, 16, 0, 96, m);
        assert_eq!(ov16.tabs.len(), 16);
        assert_eq!((ov16.first, ov16.visible), (0, 14));
        assert_eq!((ov16.prev.left, ov16.prev.right), (12, 36));
        assert_eq!((ov16.next.left, ov16.next.right), (724, 748));
        assert_eq!((ov16.plus.left, ov16.plus.right), (752, 778));
        assert!(ov16.tabs[13].right < ov16.next.left);
        assert_eq!((ov16.tabs[14].right, ov16.tabs[15].right), (0, 0));

        // 17 and 120 tabs keep the exact same unclipped controls and visible window.
        for n in [17, 30, 120] {
            let ov = s.resolve(790, n, n - 1, 96, m);
            assert_eq!(ov.tabs.len(), n);
            assert_eq!(ov.visible, 14);
            assert_eq!(ov.first, n - 14);
            assert!(ov.plus.left > ov.next.right && ov.plus.right <= 790);
            assert!(ov.tabs[n - 1].right > ov.tabs[n - 1].left && ov.tabs[n - 1].right < ov.next.left);
            assert_eq!(ov.tabs[0].right, 0);
        }
    }

    #[test]
    fn active_tab_becomes_visible_when_selection_changes_or_window_resizes() {
        let m = metrics_96();
        let mut s = TabScrollState::new();
        for active in [0, 15, 19, 0, 14, 13, 19] {
            let strip = s.resolve(790, 20, active, 96, m);
            assert!(strip.first <= active && active < strip.first + strip.visible, "active {active} not in {}..{}", strip.first, strip.first + strip.visible);
            assert!(strip.tabs[active].right > strip.tabs[active].left);
        }
        // Shrinking from wide (no overflow) to narrow keeps active tab 15 visible, then widening exits overflow.
        let wide = s.resolve(900, 16, 15, 96, m);
        assert_eq!((wide.first, wide.visible, wide.prev.right), (0, 16, 0));
        for cw in [790, 400, 150, 84] {
            let narrow = s.resolve(cw, 16, 15, 96, m);
            let right_limit = if narrow.next.right > narrow.next.left { narrow.next.left } else { narrow.plus.left };
            assert!(narrow.tabs[15].right > narrow.tabs[15].left && narrow.tabs[15].right < right_limit, "cw={cw}");
        }
        let wide_again = s.resolve(900, 16, 15, 96, m);
        assert_eq!((wide_again.first, wide_again.visible, wide_again.prev.right), (0, 16, 0));
    }

    #[test]
    fn manual_scroll_buttons_and_wheel_navigate_overflow_without_snapping_back() {
        let m = metrics_96();
        let mut s = TabScrollState::new();
        let start = s.resolve(790, 20, 0, 96, m);
        assert_eq!((start.first, start.visible), (0, 14));
        assert!(!s.scroll(-1, 790, 20, 0, 96, m));
        for expected in 1..=6 {
            assert!(s.scroll(1, 790, 20, 0, 96, m));
            let strip = s.resolve(790, 20, 0, 96, m);
            assert_eq!(strip.first, expected);
            // Subsequent resolve calls (e.g. hover/paint) keep the scrolled position.
            assert_eq!(s.resolve(790, 20, 0, 96, m).first, expected);
        }
        assert!(!s.scroll(1, 790, 20, 0, 96, m)); // reached end
        // Vertical wheel up (+120) scrolls left; fractional deltas accumulate.
        assert!(!s.wheel(60, false, 790, 20, 0, 96, m));
        assert!(s.wheel(60, false, 790, 20, 0, 96, m));
        assert_eq!(s.resolve(790, 20, 0, 96, m).first, 5);
        // Vertical wheel down (-120) scrolls right; horizontal wheel left (-120) scrolls left.
        assert!(s.wheel(-120, false, 790, 20, 0, 96, m));
        assert_eq!(s.resolve(790, 20, 0, 96, m).first, 6);
        assert!(s.wheel(-120, true, 790, 20, 0, 96, m));
        assert_eq!(s.resolve(790, 20, 0, 96, m).first, 5);
        // Explicit reveal or selecting another tab brings the active tab back into view.
        s.reveal_active();
        assert_eq!(s.resolve(790, 20, 0, 96, m).first, 0);
    }

    #[test]
    fn fractional_wheel_deltas_from_different_axes_do_not_combine() {
        let m = metrics_96();
        let mut s = TabScrollState::new();
        assert!(s.scroll(2, 790, 20, 0, 96, m));
        assert!(!s.wheel(60, true, 790, 20, 0, 96, m));
        assert!(!s.wheel(60, false, 790, 20, 0, 96, m));
        assert!(s.wheel(60, true, 790, 20, 0, 96, m));
        assert_eq!(s.first, 3);
        assert!(s.wheel(60, false, 790, 20, 0, 96, m));
        assert_eq!(s.first, 2);
    }

    #[test]
    fn tab_mutations_keep_scroll_stable_and_reveal_active_on_close() {
        let m = metrics_96();
        let mut s = TabScrollState::new();
        s.resolve(790, 20, 18, 96, m); // first = 6, showing 6..20
        assert!(s.scroll(-6, 790, 20, 18, 96, m)); // scrolled to 0..14 while active is 18
        assert_eq!(s.resolve(790, 20, 18, 96, m).first, 0);
        // Closing inactive tab 2 shifts active 18 -> 17 without yanking scroll away from 0.
        s.on_removed(2, false);
        assert_eq!(s.resolve(790, 19, 17, 96, m).first, 0);
        // Reordering visible inactive tab 1 -> 5 keeps scroll at 0.
        s.on_moved(1, 5);
        assert_eq!(s.resolve(790, 19, 17, 96, m).first, 0);
        // Closing active tab (even if index stays 16 -> 16) reveals the new active tab.
        s.on_removed(16, true);
        let after = s.resolve(790, 18, 16, 96, m);
        assert!(after.first <= 16 && 16 < after.first + after.visible);
    }

    #[test]
    fn visible_tab_gap_and_halo_preserve_real_indices_when_scrolled() {
        let m = metrics_96();
        let mut s = TabScrollState::new();
        s.resolve(790, 20, 0, 96, m);
        assert!(s.scroll(4, 790, 20, 0, 96, m));
        let strip = s.resolve(790, 20, 0, 96, m); // visible 4..18
        assert_eq!((strip.first, strip.visible), (4, 14));
        assert_eq!(tab_gap(&strip.tabs, strip.prev.left), 4);
        assert_eq!(tab_gap(&strip.tabs, strip.tabs[4].left + 2), 4);
        assert_eq!(tab_gap(&strip.tabs, strip.tabs[6].right - 2), 7);
        assert_eq!(tab_gap(&strip.tabs, strip.tabs[17].right - 2), 18);
        assert_eq!(tab_gap(&strip.tabs, strip.next.right), 18);
        assert_eq!(tab_gap_x(&strip.tabs, 4, 12, 2), strip.tabs[4].left - 2);
        assert_eq!(tab_gap_x(&strip.tabs, 7, 12, 2), strip.tabs[7].left - 2);
        assert_eq!(tab_gap_x(&strip.tabs, 18, 12, 2), strip.tabs[17].right + 2);
        assert_eq!(tab_gap_x(&strip.tabs, 20, 12, 2), strip.tabs[17].right + 2);
        assert_eq!(crate::navigate::tab_drop_index(6, tab_gap(&strip.tabs, strip.tabs[4].left)), 4);
        assert_eq!(crate::navigate::tab_drop_index(6, tab_gap(&strip.tabs, strip.tabs[17].right)), 17);
    }

    #[test]
    fn tab_merge_target_triggers_only_in_center_zone_of_other_tabs() {
        let tabs = [rc(12, 8, 112, 36), rc(116, 8, 216, 36)];
        // Outer 20% edges keep normal tab reordering
        assert_eq!(tab_merge_target(&tabs, 0, 120, 20), None);
        assert_eq!(tab_merge_target(&tabs, 0, 210, 20), None);
        // Center-left and center-right trigger dual-pane merge with matching side
        assert_eq!(tab_merge_target(&tabs, 0, 145, 20), Some((1, crate::dual::Side::Left)));
        assert_eq!(tab_merge_target(&tabs, 0, 185, 20), Some((1, crate::dual::Side::Right)));
        // Own tab never merges with itself, nor outside tab bar height
        assert_eq!(tab_merge_target(&tabs, 0, 62, 20), None);
        assert_eq!(tab_merge_target(&tabs, 0, 166, 45), None);
    }

    #[test]
    fn edge_style_drag_merges_near_target_edge_and_reorders_past_it() {
        set_dpi(96);
        // Three 200px tabs: T0 [12..212], T1 [216..416], T2 [420..620] (edge_w = 50px)
        let tabs = [rc(12, 8, 212, 36), rc(216, 8, 416, 36), rc(420, 8, 620, 36)];
        // Verify identical cursor-driven behavior regardless of where the user grabbed the tab!
        for grab_dx in [12, 100, 188] {
            let mut d = TabDrag {
                from: 0, x0: 12 + grab_dx, y0: 20, grab_dx, tab_w: 200,
                x: 12 + grab_dx, y: 20, moved: true, slot: 0, merge: None, unsplit: false, outside: false, target: ptr::null_mut(),
            };

            // 1. Cursor still inside T0 / gap (before T1.left = 216): neither merge nor reorder
            d.x = 214;
            update_tab_drag(&mut d, &tabs, 900, false, 0);
            assert_eq!((d.slot, d.merge), (0, None));

            // 2. Cursor touches T1's left edge [216..266]: immediate Dual Pane [T0 | T1] (Side::Left)
            d.x = 230;
            update_tab_drag(&mut d, &tabs, 900, false, 0);
            assert_eq!((d.slot, d.merge), (0, Some((1, crate::dual::Side::Left))));

            // 3. Cursor moves away from T1's left edge (> 266): T1 immediately slides left -> slot 1, merge OFF!
            //    Continuing rightward across slot 1 NEVER triggers T1's right side on the same sweep.
            for sweep_x in [267, 316, 400, 419] {
                d.x = sweep_x;
                update_tab_drag(&mut d, &tabs, 900, false, 0);
                assert_eq!((d.slot, d.merge), (1, None), "sweep_x={sweep_x} grab_dx={grab_dx}");
            }

            // 4. To attach T0 to T1's OTHER (right) side, bring cursor back left onto T1's new right edge [162..212]
            d.x = 195;
            update_tab_drag(&mut d, &tabs, 900, false, 0);
            assert_eq!((d.slot, d.merge), (1, Some((1, crate::dual::Side::Right))));

            // 5. Moving further left past 162: T1 slides right back to slot 1 -> slot 0, merge OFF!
            d.x = 160;
            update_tab_drag(&mut d, &tabs, 900, false, 0);
            assert_eq!((d.slot, d.merge), (0, None));

            // 6. Fast drag all the way from slot 0 to slot 2 (cursor = 520) -> lands cleanly in slot 2 with no merge
            d.x = 520;
            update_tab_drag(&mut d, &tabs, 900, false, 0);
            assert_eq!((d.slot, d.merge), (2, None));
        }
    }

    #[test]
    fn two_tab_strip_can_reorder_both_ways_and_merge() {
        set_dpi(96);
        let tabs = [rc(12, 8, 212, 36), rc(216, 8, 416, 36)];
        let mut d = TabDrag {
            from: 0, x0: 180, y0: 20, grab_dx: 168, tab_w: 200,
            x: 180, y: 20, moved: true, slot: 0, merge: None, unsplit: false, outside: false, target: ptr::null_mut(),
        };
        // Cursor onto T1's left edge [216..266] -> [T0 | T1]
        d.x = 225;
        update_tab_drag(&mut d, &tabs, 800, false, 0);
        assert_eq!((d.slot, d.merge), (0, Some((1, crate::dual::Side::Left))));
        // Cursor away from edge (> 266) -> cleanly reorders [T0, T1] -> [T1, T0]
        d.x = 290;
        update_tab_drag(&mut d, &tabs, 800, false, 0);
        assert_eq!((d.slot, d.merge), (1, None));
        // Cursor back onto T1's new right edge [162..212] -> merges [T1 | T0]
        d.x = 190;
        update_tab_drag(&mut d, &tabs, 800, false, 0);
        assert_eq!((d.slot, d.merge), (1, Some((1, crate::dual::Side::Right))));
        // Cursor further left (< 162) -> cleanly reorders back [T0, T1]
        d.x = 120;
        update_tab_drag(&mut d, &tabs, 800, false, 0);
        assert_eq!((d.slot, d.merge), (0, None));
    }

    #[test]
    fn visual_slot_mapping_is_bijective_and_respects_partitions() {
        for from in 0..5 {
            for live in 0..5 {
                for i in 0..5 {
                    let v = visual_slot_of(i, from, live);
                    assert_eq!(real_tab_at_visual_slot(v, from, live), i);
                }
            }
        }
        // Unpinned tab never slides into or merges with pinned tabs (0..2)
        set_dpi(96);
        let tabs = [rc(12, 8, 148, 36), rc(152, 8, 288, 36), rc(302, 8, 502, 36), rc(506, 8, 706, 36)];
        let mut d = TabDrag {
            from: 2, x0: 402, y0: 20, grab_dx: 100, tab_w: 200,
            x: 220, y: 20, moved: true, slot: 2, merge: None, unsplit: false, outside: false, target: ptr::null_mut(),
        };
        update_tab_drag(&mut d, &tabs, 900, false, 2);
        assert_eq!((d.slot, d.merge), (2, None), "unpinned tab must stay in unpinned partition");
    }

    #[test]
    fn pulling_apart_dual_pane_tab_arms_unsplit_both_ways() {
        set_dpi(96);
        // Two fused split tabs [T0 | T1] at [12..214] and [214..416]
        let tabs = [rc(12, 8, 214, 36), rc(214, 8, 416, 36)];
        let pair = Some(crate::dual::SplitPair { left: 0, right: 1, ratio: 500 });

        // Pulling right half (T1) rightward away from T0 by >= 24px arms unsplit cleanly
        let mut r = TabDrag {
            from: 1, x0: 300, y0: 20, grab_dx: 86, tab_w: 202,
            x: 310, y: 20, moved: true, slot: 1, merge: None, unsplit: false, outside: false, target: ptr::null_mut(),
        };
        update_tab_drag_with_split(&mut r, &tabs, 900, false, 0, pair);
        assert!(!r.unsplit, "small nudge should not unsplit");
        r.x = 330;
        update_tab_drag_with_split(&mut r, &tabs, 900, false, 0, pair);
        assert!(r.unsplit && r.slot == 1 && r.merge.is_none());
        // Pulling back next to T0 cancels unsplit
        r.x = 305;
        update_tab_drag_with_split(&mut r, &tabs, 900, false, 0, pair);
        assert!(!r.unsplit);

        // Pulling left half (T0) leftward away from T1 by >= 24px arms unsplit cleanly
        let mut l = TabDrag {
            from: 0, x0: 100, y0: 20, grab_dx: 88, tab_w: 202,
            x: 70, y: 20, moved: true, slot: 0, merge: None, unsplit: false, outside: false, target: ptr::null_mut(),
        };
        update_tab_drag_with_split(&mut l, &tabs, 900, false, 0, pair);
        assert!(l.unsplit && l.slot == 0 && l.merge.is_none());

        // Dragging T0 slightly onto T1's left edge (already the same [T0 | T1] orientation) must NOT arm a misleading merge
        l.x = 225;
        update_tab_drag_with_split(&mut l, &tabs, 900, false, 0, pair);
        assert_eq!(l.merge, None);
    }

    #[test]
    fn rapid_close_width_lock_keeps_next_tab_under_stationary_cursor() {
        set_dpi(96);
        let m = TabMetrics::current();
        let mut scroll = TabScrollState::new();
        let cw = 900;

        // With 10 tabs each tab is narrower than max_w; locking width on close keeps tab 2 in tab 1's exact rect.
        let before = scroll.resolve(cw, 10, 1, 96, m);
        let w10 = before.tabs[1].right - before.tabs[1].left;
        let rect1 = before.tabs[1];
        assert!(w10 < m.max_w);

        scroll.lock_close_width(w10);
        scroll.on_removed(1, true);
        let after = scroll.resolve(cw, 9, 1, 96, m);
        assert_eq!(after.tabs[1].left, rect1.left);
        assert_eq!(after.tabs[1].right, rect1.right);

        // Unlocking (e.g. pointer leaves tab strip or closes the last tab) restores full dynamic width.
        assert!(scroll.unlock_close_width());
        let restored = scroll.resolve(cw, 9, 1, 96, m);
        assert!(restored.tabs[1].right - restored.tabs[1].left > w10);

        // Inserting a tab or changing window width also clears the lock automatically.
        scroll.lock_close_width(w10);
        scroll.on_inserted(2, false);
        let after_ins = scroll.resolve(cw, 10, 1, 96, m);
        assert_eq!(after_ins.tabs[1].right - after_ins.tabs[1].left, w10);
        scroll.lock_close_width(m.min_w);
        let resized = scroll.resolve(cw + 100, 10, 1, 96, m);
        assert!(resized.tabs[1].right - resized.tabs[1].left > m.min_w);
    }
}
