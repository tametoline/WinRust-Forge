#![allow(unsafe_op_in_unsafe_fn)]
use super::*;
use windows_sys::Win32::{UI::Input::KeyboardAndMouse::{GetFocus}};

// ---------- painting ----------

/// GDI+ for anti-aliased rounded shapes (started once in main); fill() falls back to plain GDI without it.
pub fn gdiplus_start() {
    use windows_sys::Win32::Graphics::GdiPlus::{GdiplusStartup, GdiplusStartupInput};
    unsafe {
        let (mut tok, mut inp): (usize, GdiplusStartupInput) = (0, std::mem::zeroed());
        inp.GdiplusVersion = 1;
        GdiplusStartup(&mut tok, &inp, ptr::null_mut());
    }
}

/// Fills `r` (right / bottom exclusive) in `c`; `rad` > 0 rounds the corners (rad = corner diameter), anti-aliased.
pub(crate) unsafe fn fill(dc: HDC, r: RECT, c: u32, rad: i32) {
    fill_flat(dc, r, c, rad);
    winrust_common::style::finish(dc, r, c, rad);
}

/// Fast flat rectangle fill using the stock DC_BRUSH (no CreateSolidBrush / DeleteObject churn).
pub(crate) unsafe fn fill_rect_solid(dc: HDC, r: &RECT, c: u32) {
    let prev = SetDCBrushColor(dc, c);
    FillRect(dc, r, GetStockObject(DC_BRUSH) as HBRUSH);
    SetDCBrushColor(dc, prev);
}

unsafe fn fill_flat(dc: HDC, r: RECT, c: u32, rad: i32) {
    let rad = if winrust_common::style::style().square() { 0 } else { rad };
    use windows_sys::Win32::Graphics::GdiPlus::*;
    let (wd, ht) = ((r.right - r.left) as f32, (r.bottom - r.top) as f32);
    if wd <= 0.0 || ht <= 0.0 { return; }
    if rad <= 0 {
        fill_rect_solid(dc, &r, c);
        return;
    }
    let mut g: *mut GpGraphics = ptr::null_mut();
    if GdipCreateFromHDC(dc, &mut g) != 0 || g.is_null() {
        let prev = SetDCBrushColor(dc, c);
        let (ob, op) = (SelectObject(dc, GetStockObject(DC_BRUSH)), SelectObject(dc, GetStockObject(NULL_PEN)));
        RoundRect(dc, r.left, r.top, r.right + 1, r.bottom + 1, rad, rad);
        SelectObject(dc, ob);
        SelectObject(dc, op);
        SetDCBrushColor(dc, prev);
        return;
    }
    GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    GdipSetPixelOffsetMode(g, PixelOffsetModeHalf); // pixel i spans [i, i+1): straight edges stay crisp
    let (x, y, d) = (r.left as f32, r.top as f32, (rad as f32).min(wd).min(ht));
    let mut path: *mut GpPath = ptr::null_mut();
    GdipCreatePath(FillModeAlternate, &mut path);
    GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
    GdipAddPathArc(path, x + wd - d, y, d, d, 270.0, 90.0);
    GdipAddPathArc(path, x + wd - d, y + ht - d, d, d, 0.0, 90.0);
    GdipAddPathArc(path, x, y + ht - d, d, d, 90.0, 90.0);
    GdipClosePathFigure(path);
    let argb = 0xFF00_0000 | (c & 255) << 16 | (c & 0xFF00) | (c >> 16 & 255); // COLORREF -> ARGB
    struct SolidBr(Cell<*mut GpSolidFill>);
    impl Drop for SolidBr { fn drop(&mut self) { let p = self.0.get(); if !p.is_null() { unsafe { GdipDeleteBrush(p as *mut GpBrush); } } } }
    thread_local! { static SOLID_BR: SolidBr = const { SolidBr(Cell::new(ptr::null_mut())) }; }
    let mut br = SOLID_BR.with(|b| b.0.get());
    if br.is_null() {
        if GdipCreateSolidFill(argb, &mut br) == 0 && !br.is_null() { SOLID_BR.with(|b| b.0.set(br)); }
    } else {
        GdipSetSolidFillColor(br, argb);
    }
    if !br.is_null() { GdipFillPath(g, br as *mut GpBrush, path); }
    GdipDeletePath(path);
    GdipDeleteGraphics(g);
}

/// Strokes a 1 px anti-aliased rounded border strictly inside `r` (right / bottom exclusive) in `c`.
pub(crate) unsafe fn stroke_rounded_rect(dc: HDC, r: RECT, c: u32, rad: i32) {
    let rad = if winrust_common::style::style().square() { 0 } else { rad };
    use windows_sys::Win32::Graphics::GdiPlus::*;
    let (wd, ht) = ((r.right - r.left) as f32, (r.bottom - r.top) as f32);
    if wd <= 1.0 || ht <= 1.0 { return; }
    let mut g: *mut GpGraphics = ptr::null_mut();
    if GdipCreateFromHDC(dc, &mut g) != 0 || g.is_null() {
        let prev = SetDCBrushColor(dc, c);
        FrameRect(dc, &r, GetStockObject(DC_BRUSH) as HBRUSH);
        SetDCBrushColor(dc, prev);
        return;
    }
    GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    GdipSetPixelOffsetMode(g, PixelOffsetModeHalf);
    let (x, y, w, h) = (r.left as f32 + 0.5, r.top as f32 + 0.5, (wd - 1.0).max(1.0), (ht - 1.0).max(1.0));
    let mut path: *mut GpPath = ptr::null_mut();
    GdipCreatePath(FillModeAlternate, &mut path);
    let d = (rad as f32).min(w).min(h);
    if d <= 0.5 {
        GdipAddPathRectangle(path, x, y, w, h);
    } else {
        GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
        GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
        GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
        GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
        GdipClosePathFigure(path);
    }
    let argb = 0xFF00_0000 | (c & 255) << 16 | (c & 0xFF00) | (c >> 16 & 255);
    let mut pen: *mut GpPen = ptr::null_mut();
    if GdipCreatePen1(argb, 1.0, UnitPixel, &mut pen) == 0 && !pen.is_null() {
        GdipDrawPath(g, pen, path);
        GdipDeletePen(pen);
    }
    GdipDeletePath(path);
    GdipDeleteGraphics(g);
}

pub(crate) unsafe fn text(dc: HDC, s: &str, mut r: RECT, c: u32, flags: u32) {
    SetTextColor(dc, c);
    thread_local! { static WIDE: RefCell<Vec<u16>> = RefCell::new(Vec::with_capacity(128)); }
    WIDE.with_borrow_mut(|buf| {
        buf.clear();
        buf.extend(s.encode_utf16());
        DrawTextW(dc, buf.as_ptr(), buf.len() as i32, &mut r, flags | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS);
    });
}

/// Distinct Fluent colors for the toolbar command icons (Cut, Copy, Paste, Rename, Delete, PowerShell, Admin PowerShell).
pub(crate) fn cmd_color(i: usize, light: bool) -> u32 {
    use winrust_common::style::rgb;
    if light {
        match i {
            0 => rgb(216, 67, 21),  // Cut (coral-orange)
            1 => rgb(0, 103, 192),  // Copy (blue)
            2 => rgb(154, 96, 0),   // Paste (amber)
            3 => rgb(16, 124, 65),  // Rename (emerald)
            4 => rgb(196, 43, 28),  // Delete (red)
            5 => rgb(1, 90, 180),   // PowerShell (blue)
            6 => rgb(122, 62, 196), // PowerShell Admin (violet)
            _ => pal().text,
        }
    } else {
        match i {
            0 => rgb(255, 138, 101), // Cut (coral-orange)
            1 => rgb(96, 185, 255),  // Copy (sky blue)
            2 => rgb(245, 192, 92),  // Paste (amber gold)
            3 => rgb(92, 219, 149),  // Rename (mint green)
            4 => rgb(255, 107, 107), // Delete (red)
            5 => rgb(110, 178, 255), // PowerShell (blue)
            6 => rgb(192, 148, 255), // PowerShell Admin (violet)
            _ => pal().text,
        }
    }
}

/// The colour of an error: a red that reads on a light and on a dark window.
pub(crate) fn error_red() -> u32 { mix(winrust_common::style::rgb(224, 48, 48), pal().text, 0.25) }

/// A rounded highlight that eases in on hover and flashes in the accent colour on click; `base` is what it sits on.
pub(crate) unsafe fn glow(dc: HDC, key: i32, r: RECT, base: u32, to: u32, rad: i32, on: bool) {
    let (t, p) = (hv(key, on), press_t(key));
    if t > 0.01 || p > 0.0 { fill(dc, r, mix(mix(base, to, t), pal().accent, 0.45 * p), rad); }
}

/// A folder's colour label, 8 px round.
pub(crate) unsafe fn spot(dc: HDC, cx: i32, cy: i32, c: u32) {
    fill(dc, rc(cx - sc(4), cy - sc(4), cx + sc(4), cy + sc(4)), c, sc(8));
}

pub(crate) unsafe fn paint_chrome(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let wdc = BeginPaint(hwnd, &mut ps);
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut cr);
    // everything painting needs from the window state, copied out so nothing is borrowed while drawing
    let snap = ST.with(|c| {
        c.try_borrow().ok().map(|s| {
            (
                s.tabs.iter().map(|t| label(&t.dir)).collect::<Vec<_>>(),
                s.tabs.iter().map(|t| t.pinned).collect::<Vec<_>>(),
                s.active,
                s.hist.pos > 0 || searching(),
                s.hist.pos + 1 < s.hist.v.len(),
                s.thumbs,
                s.edit,
                s.dir.clone(),
                s.tabs.iter().map(|t| labels::color(&t.dir)).collect::<Vec<_>>(),
            )
        })
    });
    let Some((labels, pinned, active, can_back, can_fwd, thumbs, edit, dir, colors)) = snap else { EndPaint(hwnd, &ps); return };
    thread_local!(static FRAME: winrust_common::backbuf::BackBuffer = const { winrust_common::backbuf::BackBuffer::new() });
    let dc = FRAME.with(|f| f.get(wdc, cr.right, cr.bottom));
    if dc.is_null() { EndPaint(hwnd, &ps); return; }
    BUSY.set(false);
    fill_rect_solid(dc, &cr, pal().bg);
    winrust_common::style::backdrop(dc, cr, sc(100) as f32 / 100.0);
    SetBkMode(dc, TRANSPARENT as i32);
    let l = layout(cr.right, labels.len());
    let hot = HOT.get();
    let (f_txt, f_glyph, f_small, f_chip) = (kept_font(13, 400, ui_face()) as HFONT, kept_font(16, 400, winrust_common::style::icon_face()) as HFONT, kept_font(12, 400, winrust_common::style::icon_face()) as HFONT, kept_font(12, 400, ui_face()) as HFONT);
    let of = SelectObject(dc, f_txt);

    // tabs
    let drag = TABDRAG.get().filter(|d| d.moved);
    let drop_hot = TAB_DROP_HOT.get();
    let split = crate::dual::split_pair();
    let pinned_n = pinned.iter().take_while(|&&p| p).count();
    let live_drag = drag.filter(|d| !d.outside && d.from < l.tabs.len());

    // Live animated rectangles for every tab: while dragging inside the strip, non-dragged tabs
    // smoothly slide in real time into their new visual slots (matching Microsoft Edge).
    let anim_tabs: Vec<RECT> = if let Some(d) = live_drag {
        l.tabs
            .iter()
            .enumerate()
            .map(|(i, &rest)| {
                if rest.right <= rest.left || i == d.from {
                    return rest;
                }
                let vslot = visual_slot_of(i, d.from, d.slot);
                let target_r = l.tabs.get(vslot).copied().filter(|r| r.right > r.left).unwrap_or(rest);
                let cur_l = ease_tab_left(i, target_r.left);
                let w = rest.right - rest.left;
                rc(cur_l, rest.top, cur_l + w, rest.bottom)
            })
            .collect()
    } else {
        l.tabs.clone()
    };

    let split_capsule_visible = split.is_some_and(|sp| {
        live_drag.is_none_or(|d| !sp.contains(d.from) || (!d.unsplit && d.merge.is_none()))
    });
    // Draw unified outer capsule behind a joined dual-pane tab pair ("半分くっついた状態")
    if split_capsule_visible
        && let Some(sp) = split
        && sp.right == sp.left + 1
        && let (Some(tl), Some(tr)) = (anim_tabs.get(sp.left), anim_tabs.get(sp.right))
        && tl.right > tl.left
        && tr.right > tr.left
    {
        let joined = rc(tl.left - sc(1).max(1), tl.top - sc(1).max(1), tr.right + sc(1).max(1), tr.bottom + sc(1).max(1));
        let pair_active = sp.contains(active);
        let rim = if pair_active { mix(pal().accent, pal().text, 0.15) } else { mix(pal().line, pal().accent, 0.45) };
        fill(dc, joined, rim, sc(9));
        fill(dc, rc(tl.left, tl.top, tr.right, tr.bottom), mix(pal().bg, pal().active, 0.45), sc(8));
    }

    for (i, t) in anim_tabs.iter().enumerate() {
        if t.right <= t.left { continue; }
        // During live in-strip drag, the dragged tab is drawn lifted on top in Pass 2 below.
        if live_drag.is_some_and(|d| d.from == i) { continue; }
        let on = i == active;
        let is_pinned = pinned.get(i).copied().unwrap_or(false);
        let in_split = split_capsule_visible && split.is_some_and(|sp| sp.contains(i));
        let is_drop_hot = drop_hot == Some(i);
        let merge_side = live_drag.and_then(|d| d.merge).and_then(|(target, side)| (target == i).then_some(side));
        let (th, ta) = (hv(TAB + i as i32, live_drag.is_none() && (hot == TAB + i as i32 || hot == CLOSE + i as i32) || is_drop_hot), hv(TAB_ACTIVE + i as i32, on));
        let p = press_t(TAB + i as i32);
        let idle = if in_split && !on {
            mix(pal().bg, pal().active, 0.45)
        } else if is_pinned && !on {
            mix(pal().bg, pal().hover, 0.35)
        } else {
            pal().bg
        };
        let base = mix(mix(mix(idle, pal().hover, th), pal().active, ta), pal().accent, 0.35 * p);
        let (picked, pulled) = drag.map_or((false, false), |d| (d.from == i, d.from == i && d.outside && !is_pinned && (l.tabs.len() > 1 || !d.target.is_null())));
        let rad = if in_split { sc(6) } else { sc(8) };
        if is_drop_hot || merge_side.is_some() {
            let halo = if merge_side.is_some() {
                rc(t.left - sc(1).max(1), t.top - sc(1).max(1), t.right + sc(1).max(1), t.bottom + sc(1).max(1))
            } else {
                *t
            };
            fill(dc, halo, pal().accent, rad + i32::from(merge_side.is_some()));
            fill(dc, rc(t.left + sc(1).max(1), t.top + sc(1).max(1), t.right - sc(1).max(1), t.bottom - sc(1).max(1)), mix(base, pal().accent, 0.24), (rad - 1).max(0));
        } else {
            fill(dc, *t, if pulled { mix(base, pal().accent, 0.45) } else if picked { mix(base, pal().bg, 0.55) } else { base }, rad);
        }
        if ta > 0.01 {
            let half = sc(12).min((t.right - t.left) / 2);
            let cx = (t.left + t.right) / 2;
            fill(dc, rc(cx - half, t.bottom - sc(3), cx + half, t.bottom), mix(pal().active, pal().accent, ta), sc(3));
        }
        if is_pinned {
            SelectObject(dc, f_small);
            let pin_r = rc(t.left + sc(6), t.top, (t.left + sc(24)).min(t.right), t.bottom);
            let pin_col = mix(mix(pal().dim, pal().accent, 0.65), pal().accent, ta.max(th));
            text(dc, "\u{E718}", pin_r, pin_col, DT_CENTER);
        }
        SelectObject(dc, f_txt);
        let dx = t.left - l.tabs[i].left;
        let close = if l.close[i].right > l.close[i].left {
            rc(l.close[i].left + dx, l.close[i].top, l.close[i].right + dx, l.close[i].bottom)
        } else {
            l.close[i]
        };
        let (text_r, has_spot) = tab_caption_for(*t, close, colors[i].is_some(), is_pinned);
        if has_spot {
            if let Some(c) = colors[i] {
                let dot_x = t.left + if is_pinned { sc(30) } else { sc(16) };
                spot(dc, dot_x, (t.top + t.bottom) / 2, c);
            }
        }
        if text_r.right > text_r.left {
            text(dc, &labels[i], text_r, pal().text, DT_LEFT);
        }
        if !is_pinned && live_drag.is_none() && close.right > 0 && (on || th > 0.05) {
            glow(dc, CLOSE + i as i32, close, mix(pal().bg, pal().active, ta), pal().hover, sc(6), hot == CLOSE + i as i32);
            SelectObject(dc, f_small);
            text(dc, "\u{E711}", close, mix(pal().dim, pal().text, if hot == CLOSE + i as i32 { 1.0 } else { 0.4 }), DT_CENTER);
        }
        // Crisp edge-dock accent bar on the attaching edge of the merge target tab
        if let Some(side) = merge_side {
            let bar_w = sc(3).max(2);
            let bar = match side {
                crate::dual::Side::Left => rc(t.left + sc(1), t.top + sc(4), t.left + sc(1) + bar_w, t.bottom - sc(4)),
                crate::dual::Side::Right => rc(t.right - sc(1) - bar_w, t.top + sc(4), t.right - sc(1), t.bottom - sc(4)),
            };
            fill(dc, bar, pal().accent, sc(2));
        }
    }
    // Edge-style vertical hairline separators between adjacent inactive, non-hovered tabs
    // (and after the last inactive tab before '+') so tab boundaries stay clear at a glance.
    if live_drag.is_none() {
        let sep_col = mix(pal().bg, pal().text, 0.38);
        let sep_w = sc(1).max(1);
        let pinned_sep_pair = (pinned_n > 0 && pinned_n < l.tabs.len()).then_some((pinned_n - 1, pinned_n));
        let is_tab_idle = |idx: usize| -> bool {
            idx != active
                && hot != TAB + idx as i32
                && hot != CLOSE + idx as i32
                && drop_hot != Some(idx)
                && !(split_capsule_visible && split.is_some_and(|sp| sp.contains(idx)))
        };
        let sep_top = |r: RECT| r.top + sc(7);
        let sep_bot = |r: RECT| (r.bottom - sc(7)).max(r.top + sc(7) + 1);
        for (sx, top, bot) in inactive_tab_dividers(&anim_tabs, l.plus, is_tab_idle, pinned_sep_pair) {
            let t_rect = rc(0, top, 0, bot);
            fill_rect_solid(dc, &rc(sx, sep_top(t_rect), sx + sep_w, sep_bot(t_rect)), sep_col);
        }
    }
    // Crisp subtle separator between the pinned tab block and regular tabs
    if pinned_n > 0
        && pinned_n < l.tabs.len()
        && let (Some(lp), Some(ru)) = (l.tabs.get(pinned_n - 1), l.tabs.get(pinned_n))
        && lp.right > lp.left
        && ru.right > ru.left
        && ru.left > lp.right
    {
        let sx = (lp.right + ru.left) / 2;
        fill_rect_solid(dc, &rc(sx, lp.top + sc(6), sx + sc(1).max(1), lp.bottom - sc(6)), mix(pal().bg, pal().text, 0.38));
    }
    // Crisp seam divider between the two joined halves of a split tab pair
    if split_capsule_visible
        && let Some(sp) = split
        && sp.right == sp.left + 1
        && let (Some(tl), Some(tr)) = (anim_tabs.get(sp.left), anim_tabs.get(sp.right))
        && tl.right > tl.left
        && tr.right > tr.left
    {
        let seam_x = tl.right;
        let seam_col = if sp.contains(active) { pal().accent } else { pal().line };
        fill_rect_solid(dc, &rc(seam_x, tl.top + sc(5), seam_x + sc(1).max(1), tl.bottom - sc(5)), seam_col);
    }
    // Remote tab-drag or OLE folder-drop insertion indicator between tabs
    if let Some(slot) = REMOTE_HOVER.get().or_else(|| TAB_DROP_SLOT.get()) {
        let gx = tab_gap_x(&l.tabs, slot, sc(12), sc(2));
        fill(dc, rc(gx - sc(5), sc(12), gx + sc(5), sc(32)), mix(pal().bg, pal().accent, 0.28), sc(5));
        let bar_w = sc(2).max(2);
        fill(dc, rc(gx - bar_w / 2, sc(10), gx - bar_w / 2 + bar_w, sc(34)), pal().accent, sc(2));
    }
    // Pass 2: Draw the lifted dragged tab smoothly on top, following the cursor 1:1 with exact grab offset
    if let Some(d) = live_drag
        && let (Some(&rest_t), Some(from_label)) = (l.tabs.get(d.from), labels.get(d.from))
    {
        let from_pinned = pinned.get(d.from).copied().unwrap_or(false);
        let (dl, dr) = dragged_tab_bounds(&l.tabs, &d, from_pinned, pinned_n);
        let tabs_right = if l.cap_min.right > l.cap_min.left { l.cap_min.left } else { cr.right };
        let saved = SaveDC(dc);
        IntersectClipRect(dc, 0, 0, tabs_right, sc(40));
        let g = rc(dl, rest_t.top, dr, rest_t.bottom);
        if let Some((target, side)) = d.merge {
            // Armed dual-pane merge preview: show the two joined halves [Left | Right] directly on the lifted card
            let target_label = labels.get(target).map(String::as_str).unwrap_or("");
            let (left_lbl, right_lbl, dragged_left) = match side {
                crate::dual::Side::Left => (from_label.as_str(), target_label, true),
                crate::dual::Side::Right => (target_label, from_label.as_str(), false),
            };
            let mid = (g.left + g.right) / 2;
            fill(dc, g, pal().accent, sc(8));
            fill(dc, rc(g.left + 1, g.top + 1, g.right - 1, g.bottom - 1), mix(pal().active, pal().bg, 0.25), sc(7));
            let active_half = if dragged_left {
                rc(g.left + sc(2), g.top + sc(2), mid - sc(1), g.bottom - sc(2))
            } else {
                rc(mid + sc(1), g.top + sc(2), g.right - sc(2), g.bottom - sc(2))
            };
            fill(dc, active_half, mix(pal().active, pal().accent, 0.42), sc(5));
            fill_rect_solid(dc, &rc(mid, g.top + sc(4), mid + sc(1).max(1), g.bottom - sc(4)), pal().accent);
            SelectObject(dc, f_txt);
            let lr = rc(g.left + sc(8), g.top, (mid - sc(6)).max(g.left + sc(8)), g.bottom);
            let rr = rc((mid + sc(7)).min(g.right - sc(6)), g.top, (g.right - sc(6)).max(mid + sc(7)), g.bottom);
            if lr.right > lr.left {
                text(dc, left_lbl, lr, pal().text, DT_LEFT);
            }
            if rr.right > rr.left {
                text(dc, right_lbl, rr, pal().text, DT_LEFT);
            }
        } else {
            let rim = mix(pal().line, pal().accent, 0.55);
            let body = mix(pal().active, pal().hover, 0.15);
            fill(dc, g, rim, sc(8));
            fill(dc, rc(g.left + 1, g.top + 1, g.right - 1, g.bottom - 1), body, sc(7));
            if d.from == active {
                let half = sc(12).min((g.right - g.left) / 2);
                let cx = (g.left + g.right) / 2;
                fill(dc, rc(cx - half, g.bottom - sc(3), cx + half, g.bottom), pal().accent, sc(3));
            }
            if from_pinned {
                SelectObject(dc, f_small);
                let pin_r = rc(g.left + sc(6), g.top, (g.left + sc(24)).min(g.right), g.bottom);
                text(dc, "\u{E718}", pin_r, pal().accent, DT_CENTER);
            }
            let (text_r, has_spot) = tab_caption_for(g, rc(0, 0, 0, 0), colors.get(d.from).copied().flatten().is_some(), from_pinned);
            if has_spot && let Some(Some(c)) = colors.get(d.from) {
                let dot_x = g.left + if from_pinned { sc(30) } else { sc(16) };
                spot(dc, dot_x, (g.top + g.bottom) / 2, *c);
            }
            if text_r.right > text_r.left {
                SelectObject(dc, f_txt);
                text(dc, from_label, text_r, pal().text, DT_LEFT);
            }
        }
        RestoreDC(dc, saved);
    }
    SelectObject(dc, f_small);
    for (k, r, g, enabled) in [(TABS_PREV, l.tabs_prev, "\u{E76B}", l.can_prev()), (TABS_NEXT, l.tabs_next, "\u{E76C}", l.can_next())] {
        if r.right <= r.left { continue; }
        if enabled { glow(dc, k, r, pal().bg, pal().hover, sc(6), hot == k); }
        text(dc, g, r, if enabled { mix(pal().dim, pal().text, if hot == k { 1.0 } else { 0.4 }) } else { off() }, DT_CENTER);
    }
    if l.plus.right > l.plus.left {
        if TAB_DROP_PLUS.get() {
            fill(dc, l.plus, pal().accent, sc(6));
            fill(dc, rc(l.plus.left + 1, l.plus.top + 1, l.plus.right - 1, l.plus.bottom - 1), mix(pal().bg, pal().accent, 0.30), sc(5));
            text(dc, "\u{E710}", l.plus, pal().text, DT_CENTER);
        } else {
            glow(dc, PLUS, l.plus, pal().bg, pal().hover, sc(6), hot == PLUS);
            text(dc, "\u{E710}", l.plus, pal().dim, DT_CENTER);
        }
    }

    // integrated window caption buttons (Minimize, Maximize/Restore, Close)
    if l.cap_close.right > l.cap_close.left {
        let parent = GetParent(hwnd);
        let zoomed = !parent.is_null() && IsZoomed(parent) != 0;
        let active_win = !parent.is_null() && GetForegroundWindow() == parent;
        let glyph_base = if active_win { pal().text } else { mix(pal().dim, pal().text, 0.45) };
        let f_cap = kept_font(10, 400, winrust_common::style::icon_face()) as HFONT;
        SelectObject(dc, f_cap);
        for (k, r, g) in [
            (CAP_MIN, l.cap_min, "\u{E921}"),
            (CAP_MAX, l.cap_max, if zoomed { "\u{E923}" } else { "\u{E922}" }),
        ] {
            let t = hv(k, hot == k);
            let pressed = CAP_DOWN.get() == k && hot == k;
            if pressed {
                fill_rect_solid(dc, &r, pal().active);
            } else if t > 0.01 {
                fill_rect_solid(dc, &r, mix(pal().bg, pal().hover, t));
            }
            text(dc, g, r, mix(glyph_base, pal().text, t.max(f32::from(pressed))), DT_CENTER);
        }
        let close_t = hv(CAP_CLOSE, hot == CAP_CLOSE);
        let close_pressed = CAP_DOWN.get() == CAP_CLOSE && hot == CAP_CLOSE;
        let close_red = winrust_common::style::rgb(196, 43, 28);
        if close_pressed {
            fill_rect_solid(dc, &l.cap_close, winrust_common::style::rgb(174, 38, 25));
        } else if close_t > 0.01 {
            fill_rect_solid(dc, &l.cap_close, mix(pal().bg, close_red, close_t));
        }
        text(dc, "\u{E8BB}", l.cap_close, mix(glyph_base, 0x00FF_FFFF, close_t.max(f32::from(close_pressed))), DT_CENTER);
    }

    // toolbar buttons
    let load_vis = crate::listing::loading_visual().is_some();
    SelectObject(dc, f_glyph);
    for (k, r, g, enabled) in [(BACK, l.back, "\u{E72B}", can_back), (FWD, l.fwd, "\u{E72A}", can_fwd), (UP, l.up, "\u{E74A}", true), (RELOAD, l.reload, if load_vis { "\u{E711}" } else { "\u{E72C}" }, true), (SEARCH, l.search, "\u{E721}", true), (VIEW, l.view, if thumbs { "\u{E80A}" } else { "\u{E8FD}" }, true), (MORE, l.more, "\u{E712}", true)] {
        if r.right <= r.left { continue; }
        if enabled { glow(dc, k, r, pal().bg, pal().hover, sc(8), hot == k); }
        let ink = if !enabled { off() } else if k == RELOAD && load_vis { pal().accent } else { pal().text };
        text(dc, g, r, ink, DT_CENTER);
    }
    // the history timeline toggle (between Search and View): lit while the pane is shown
    if l.history.right > l.history.left {
        let hist_on = crate::history::enabled();
        let hist_base = if hist_on { mix(pal().bg, pal().accent, 0.16) } else { pal().bg };
        if hist_on { fill(dc, l.history, hist_base, sc(8)); }
        glow(dc, HISTORY, l.history, hist_base, pal().hover, sc(8), hot == HISTORY);
        text(dc, "\u{E81C}", l.history, if hist_on { pal().accent } else { pal().text }, DT_CENTER);
    }
    // the details pane toggle: lit while the pane is shown
    if l.side.right > l.side.left {
        let side_on = crate::details::enabled();
        let side_base = if side_on { mix(pal().bg, pal().accent, 0.16) } else { pal().bg };
        if side_on { fill(dc, l.side, side_base, sc(8)); }
        glow(dc, SIDE, l.side, side_base, pal().hover, sc(8), hot == SIDE);
        text(dc, "\u{E946}", l.side, if side_on { pal().accent } else { pal().text }, DT_CENTER);
    }

    // New button with its drop-down chevron
    if l.new.right > l.new.left {
        glow(dc, NEW, l.new, pal().bg, pal().hover, sc(8), hot == NEW);
        SelectObject(dc, f_glyph);
        text(dc, "\u{E710}", rc(l.new.left + sc(10), l.new.top, l.new.left + sc(26), l.new.bottom), pal().text, DT_CENTER);
        if l.new.right - l.new.left > sc(36) {
            SelectObject(dc, f_txt);
            text(dc, new_label(), rc(l.new.left + sc(30), l.new.top, l.new.right - sc(20), l.new.bottom), pal().text, DT_LEFT);
            SelectObject(dc, f_small);
            text(dc, "\u{E70D}", rc(l.new.right - sc(20), l.new.top, l.new.right - sc(6), l.new.bottom), pal().dim, DT_CENTER);
            SelectObject(dc, f_glyph);
        }
    }

    let light = winrust_common::style::style().light();
    for (i, r) in l.cmds.iter().enumerate() {
        glow(dc, CMD + i as i32, *r, pal().bg, pal().hover, sc(8), hot == CMD + i as i32);
        text(dc, CMD_GLYPHS[i], *r, cmd_color(i, light), DT_CENTER);
    }

    // Sort button with its drop-down chevron (or icon only when narrow)
    if l.sort.right > l.sort.left {
        glow(dc, SORT, l.sort, pal().bg, pal().hover, sc(8), hot == SORT);
        SelectObject(dc, f_glyph);
        if l.sort.right - l.sort.left > sc(36) {
            text(dc, "\u{E8CB}", rc(l.sort.left + sc(10), l.sort.top, l.sort.left + sc(26), l.sort.bottom), pal().accent, DT_CENTER);
            SelectObject(dc, f_txt);
            text(dc, sort_label(), rc(l.sort.left + sc(30), l.sort.top, l.sort.right - sc(20), l.sort.bottom), pal().text, DT_LEFT);
            SelectObject(dc, f_small);
            text(dc, "\u{E70D}", rc(l.sort.right - sc(20), l.sort.top, l.sort.right - sc(6), l.sort.bottom), pal().dim, DT_CENTER);
            SelectObject(dc, f_glyph);
        } else {
            text(dc, "\u{E8CB}", l.sort, pal().accent, DT_CENTER);
        }
    }

    // address pill: accent outline while it is being edited
    let focused = !edit.is_null() && GetFocus() == edit;
    let f = hv(2000, focused);
    fill(dc, l.pill, mix(pal().line, pal().accent, f), sc(18));
    fill(dc, rc(l.pill.left + 1, l.pill.top + 1, l.pill.right - 1, l.pill.bottom - 1), pill(), sc(17));
    SelectObject(dc, f_glyph);
    let searching = SEARCHING.with_borrow(|s| s.clone());
    let pill_glyph = if recent() && !asking() {
        "\u{E823}"
    } else if searching.is_some() || asking() {
        "\u{E721}"
    } else if this_pc(&dir) {
        "\u{E7F4}"
    } else {
        "\u{E838}"
    };
    text(dc, pill_glyph, rc(l.pill.left + sc(10), l.pill.top, l.pill.left + sc(38), l.pill.bottom), mix(pal().dim, pal().accent, f), DT_CENTER);
    let sr = if let Some((chip_label, chip_w)) = scope_chip_metrics(hwnd, &dir) {
        let sr = rc((l.pill.right - sc(6) - chip_w).max(l.pill.left + sc(44)), l.pill.top + sc(5), l.pill.right - sc(6), l.pill.bottom - sc(5));
        SCOPE_RECT.set(sr);
        let chip_base = mix(pill(), pal().text, 0.08);
        fill(dc, sr, chip_base, sc(8));
        glow(dc, SCOPE, sr, chip_base, pal().hover, sc(8), hot == SCOPE);
        SelectObject(dc, f_chip);
        text(dc, &chip_label, sr, if hot == SCOPE { pal().text } else { pal().accent }, DT_CENTER);
        sr
    } else {
        let empty = rc(0, 0, 0, 0);
        SCOPE_RECT.set(empty);
        empty
    };
    // not being edited: the path as clickable parts, like Windows 11 Explorer ("C: > Users > me"); the edit box is hidden
    let mut crumbs = vec![];
    if !focused {
        let (x0, x1) = (l.pill.left + sc(40), if sr.right > sr.left { sr.left - sc(8) } else { l.pill.right - sc(12) });
        let (t, b) = (l.pill.top + sc(5), l.pill.bottom - sc(5));
        if let Some(q) = &searching {
            SelectObject(dc, f_txt);
            text(dc, &if recent() { recent_label().to_string() } else { tf!("Результаты для «{q}»", "Results for \u{201C}{q}\u{201D}", ar: "نتائج “{q}”", ja: "「{q}」の検索結果", pt: "Resultados para \u{201C}{q}\u{201D}", zh: "“{q}”的搜索结果", es: "Resultados de «{q}»", de: "Ergebnisse für „{q}“", fr: "Résultats pour « {q} »", tr: "\u{201C}{q}\u{201D} için sonuçlar", tw: "「{q}」的搜尋結果", uk: "Результати для «{q}»", pl: "Wyniki dla „{q}”") }, rc(x0 + sc(6), l.pill.top, x1.max(x0 + sc(6)), l.pill.bottom), pal().accent, DT_LEFT);
        } else {
            let parts = crumbs_of(&dir);
            let width = |s: &str| { let mut r = rc(0, 0, 0, 0); DrawTextW(dc, w(s).as_ptr(), -1, &mut r, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX); r.right + sc(16) };
            let chev = sc(18);
            SelectObject(dc, f_txt);
            let ws: Vec<i32> = parts.iter().map(|p| width(&p.0)).collect();
            // too long: drop parts from the left; a "..." part then opens the last one dropped
            let mut first = 0;
            while first + 1 < parts.len() && ws[first..].iter().sum::<i32>() + chev * (parts.len() - first) as i32 + width("\u{2026}") > x1 - x0 { first += 1; }
            let mut shown: Vec<(String, PathBuf, i32)> = vec![];
            if first > 0 { shown.push(("\u{2026}".into(), parts[first - 1].1.clone(), width("\u{2026}"))); }
            shown.extend(parts[first..].iter().zip(&ws[first..]).map(|(p, &wd)| (p.0.clone(), p.1.clone(), wd)));
            let mut x = x0;
            let last = shown.len().saturating_sub(1);
            for (i, (label, path, wd)) in shown.into_iter().enumerate() {
                let r = rc(x, t, (x + wd).min(x1), b);
                glow(dc, CRUMB + i as i32, r, pill(), pal().hover, sc(8), hot == CRUMB + i as i32);
                SelectObject(dc, f_txt);
                text(dc, &label, r, if i == last { pal().text } else { mix(pal().dim, pal().text, if hot == CRUMB + i as i32 { 1.0 } else { 0.35 }) }, DT_CENTER);
                crumbs.push((r, path));
                x = r.right;
                if i < last {
                    SelectObject(dc, f_small);
                    text(dc, "\u{E76C}", rc(x, t, x + chev, b), mix(pal().dim, pill(), 0.3), DT_CENTER);
                    x += chev;
                }
            }
        }
    }
    CRUMBS.set(crumbs);

    // Indeterminate Fluent progress bar along the bottom edge of the address pill during slow loads (>= 120ms)
    if let Some((_, elapsed)) = crate::listing::loading_visual() {
        BUSY.set(true);
        let bar_h = sc(3).max(2);
        let pad_x = sc(12);
        let track_l = l.pill.left + pad_x;
        let track_r = l.pill.right - pad_x;
        let track_w = track_r - track_l;
        if track_w > sc(24) {
            let bar_y = l.pill.bottom - bar_h - sc(1).max(1);
            fill(dc, rc(track_l, bar_y, track_r, bar_y + bar_h), mix(pill(), pal().accent, 0.20), bar_h);
            let phase = (elapsed.as_secs_f32() % 1.5) / 1.5;
            let (seg_l, seg_r) = loading_bar_span(track_l, track_w, phase);
            if seg_r > seg_l {
                fill(dc, rc(seg_l, bar_y, seg_r, bar_y + bar_h), pal().accent, bar_h);
            }
        }
    }

    fill(dc, rc(0, cr.bottom - 1, cr.right, cr.bottom), pal().line, 0); // hairline under the chrome
    FRAME.with(|f| f.show(wdc, &cr));
    SelectObject(dc, of);
    if BUSY.get() { winrust_common::frames::next(hwnd, 4); } else { KillTimer(hwnd, 4); }
    EndPaint(hwnd, &ps);
}

/// Computes `(x, top, bottom)` for Edge-style vertical hairline dividers between consecutive visible
/// inactive tabs (and between the last visible inactive tab and the `+` button).
pub(super) fn inactive_tab_dividers(
    tabs: &[RECT],
    plus: RECT,
    is_idle: impl Fn(usize) -> bool,
    skip_pair: Option<(usize, usize)>,
) -> Vec<(i32, i32, i32)> {
    let visible: Vec<(usize, RECT)> = tabs.iter().copied().enumerate().filter(|(_, r)| r.right > r.left).collect();
    let mut out = Vec::new();
    for pair in visible.windows(2) {
        let ((li, lr), (ri, rr)) = (pair[0], pair[1]);
        if skip_pair == Some((li, ri)) {
            continue;
        }
        if is_idle(li) && is_idle(ri) && rr.left >= lr.right {
            out.push(((lr.right + rr.left) / 2, lr.top, lr.bottom));
        }
    }
    if let Some(&(li, lr)) = visible.last()
        && is_idle(li)
        && plus.right > plus.left
        && plus.left >= lr.right
    {
        out.push(((lr.right + plus.left) / 2, lr.top, lr.bottom));
    }
    out
}

/// Computes the `(left, right)` pixel span of the Fluent indeterminate loading bar for a cyclic `phase` in `0.0..1.0`.
pub(super) fn loading_bar_span(track_l: i32, track_w: i32, phase: f32) -> (i32, i32) {
    if track_w <= 0 {
        return (track_l, track_l);
    }
    let p = phase.clamp(0.0, 1.0);
    let pi = std::f32::consts::PI;
    let u = 0.5 - 0.5 * (p * pi).cos();
    let center = -0.18 + 1.36 * u;
    let half = 0.08 + 0.12 * (p * pi).sin();
    let l = track_l + ((center - half).clamp(0.0, 1.0) * track_w as f32).round() as i32;
    let r = track_l + ((center + half).clamp(0.0, 1.0) * track_w as f32).round() as i32;
    (l, r.max(l))
}

#[cfg(test)]
mod divider_tests {
    use super::*;

    #[test]
    fn edge_style_dividers_appear_only_between_adjacent_inactive_tabs() {
        let tabs = [
            rc(12, 8, 112, 36),
            rc(116, 8, 216, 36),
            rc(220, 8, 320, 36),
        ];
        let plus = rc(324, 10, 350, 34);
        // Active = tab 2 (matching screenshot): divider between 0 & 1 only, none next to active tab 2.
        let divs = inactive_tab_dividers(&tabs, plus, |i| i != 2, None);
        assert_eq!(divs, vec![(114, 8, 36)]);

        // Hovering tab 1 hides the divider beside it.
        let divs_hover = inactive_tab_dividers(&tabs, plus, |i| i != 2 && i != 1, None);
        assert!(divs_hover.is_empty());

        // Active = tab 0: divider between inactive 1 & 2, and between inactive 2 & '+'.
        let divs_first_active = inactive_tab_dividers(&tabs, plus, |i| i != 0, None);
        assert_eq!(divs_first_active, vec![(218, 8, 36), (322, 8, 36)]);

        // Skip pinned-block boundary pair (already painted separately).
        let divs_skip = inactive_tab_dividers(&tabs, plus, |i| i != 2, Some((0, 1)));
        assert!(divs_skip.is_empty());
    }

    #[test]
    fn loading_bar_span_glides_cleanly_within_track_bounds() {
        let (l0, r0) = loading_bar_span(100, 400, 0.0);
        assert_eq!((l0, r0), (100, 100), "starts collapsed at left edge");
        let (lm, rm) = loading_bar_span(100, 400, 0.5);
        assert!(lm > 100 && rm < 500 && rm - lm >= 140, "centered mid-flight: ({lm}, {rm})");
        let (l1, r1) = loading_bar_span(100, 400, 1.0);
        assert_eq!((l1, r1), (500, 500), "exits collapsed at right edge");
        for step in 0..=20 {
            let (a, b) = loading_bar_span(100, 400, step as f32 / 20.0);
            assert!(a >= 100 && b <= 500 && b >= a);
        }
    }
}
