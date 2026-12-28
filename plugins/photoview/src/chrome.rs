//! Windows 11 Photos-style integrated chrome:
//! - Always-visible Top Command Bar (with integrated window caption drag & min/max/close buttons)
//! - Always-visible Bottom Metadata & Zoom Slider Bar
//! - Edit Mode Top Bar (Undo/Redo/Reset, Crop/Markup tabs, Copy, Save Options, Cancel)
//!   and Context Bottom Bar (Crop ratios/transforms/straighten OR Markup tools/colors/size)
//! - Right-hand File Info / EXIF drawer
//! - Wide left/right Edge Navigation zones in View mode
//! - Subtle toast notification banner
use crate::{
    APP, App, TIMER_TOAST,
    edit::{AspectRatio, EditState, EditTab, MarkupTool, PALETTE},
    full, info, view, wide,
};
use std::{
    cell::Cell,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{
        Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute},
        Gdi::*,
        GdiPlus::*,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};
use winrust_common::{style::{icon_face, sans_face}, t};

// ---------- Color palette (Windows 11 Dark Photos style, COLORREF = 0x00BBGGRR, ARGB = 0xAARRGGBB) ----------

const BAR_BG: u32 = 0xFF20_2022;
const BAR_LINE: u32 = 0xFF32_3236;
const BTN_IDLE: u32 = 0xFF2B_2B2F;
const BTN_HOVER: u32 = 0xFF38_383D;
const BTN_PRESS: u32 = 0xFF45_454B;
const ACCENT: u32 = 0xFF4C_C2FF;
const ACCENT_BTN: u32 = 0xFF00_78D4;
const ACCENT_BTN_HOVER: u32 = 0xFF1A_86DC;
const CLOSE_HOVER: u32 = 0xFFC4_2B1C;
const TEXT_MAIN: u32 = 0x00F3_F3F3;
const TEXT_DIM: u32 = 0x00A6_A6AA;
const TEXT_OFF: u32 = 0x0060_6065;
const DRAWER_BG: u32 = 0xFF1E_1E20;

const TOP_VIEW_DIP: i32 = 44;
const BOT_VIEW_DIP: i32 = 38;
const TOP_EDIT_DIP: i32 = 48;
const BOT_EDIT_DIP: i32 = 56;
const INFO_W_DIP: i32 = 292;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum UiId {
    // Window controls
    WinMin,
    WinMax,
    WinClose,
    // View top bar
    Edit,
    RotateCw,
    Delete,
    Print,
    Copy,
    MoreMenu,
    OpenWith,
    // View bottom bar
    InfoToggle,
    FitToggle,
    ZoomDrop,
    ZoomOut,
    ZoomSlider,
    ZoomIn,
    Fullscreen,
    // Info drawer actions
    InfoClose,
    InfoCopyPath,
    InfoReveal,
    // View edge navigation
    EdgePrev,
    EdgeNext,
    // Edit top bar
    EditUndo,
    EditRedo,
    EditReset,
    EditTabCrop,
    EditTabMarkup,
    EditCopy,
    EditSaveOpts,
    EditCancel,
    // Edit crop bottom bar
    CropRotCcw,
    CropRotCw,
    CropFlipH,
    CropFlipV,
    CropAspectDrop,
    CropAspectQuick(usize),
    CropOrientation,
    CropStraighten,
    // Edit markup bottom bar
    MarkupPen,
    MarkupHighlighter,
    MarkupEraser,
    MarkupColor(usize),
    MarkupSizeSlider,
    MarkupClear,
}

#[derive(Clone, Copy)]
pub(crate) struct HitItem {
    pub(crate) id: UiId,
    pub(crate) rect: RECT,
    pub(crate) enabled: bool,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ChromeState {
    pub(crate) hot: Option<UiId>,
    pub(crate) pressed: Option<UiId>,
    pub(crate) slider_drag: Option<UiId>,
    pub(crate) last_pt: (i32, i32),
}

thread_local! {
    static CHROME: Cell<ChromeState> = const { Cell::new(ChromeState { hot: None, pressed: None, slider_drag: None, last_pt: (-1, -1) }) };
    static GDIP_TOKEN: Cell<usize> = const { Cell::new(0) };
}

pub(crate) fn init_gdip() {
    if GDIP_TOKEN.get() != 0 {
        return;
    }
    let mut tok = 0usize;
    let mut inp: GdiplusStartupInput = unsafe { std::mem::zeroed() };
    inp.GdiplusVersion = 1;
    if unsafe { GdiplusStartup(&mut tok, &inp, null_mut()) } == 0 {
        GDIP_TOKEN.set(tok);
    }
}

pub(crate) fn shutdown_gdip() {
    let tok = GDIP_TOKEN.replace(0);
    if tok != 0 {
        unsafe { GdiplusShutdown(tok) };
    }
}

pub(crate) fn state() -> ChromeState {
    CHROME.get()
}

pub(crate) fn set_state(hwnd: HWND, s: ChromeState) {
    let old = CHROME.replace(s);
    if (old.hot, old.pressed, old.slider_drag) != (s.hot, s.pressed, s.slider_drag) && !hwnd.is_null() {
        unsafe { InvalidateRect(hwnd, null(), 0) };
    }
}

#[inline]
pub(crate) fn sc(v: i32, dpi: i32) -> i32 {
    v * dpi.max(96) / 96
}

pub(crate) fn top_bar_h(dpi: i32, editing: bool, fullscreen: bool) -> i32 {
    if fullscreen && !editing {
        0
    } else if editing {
        sc(TOP_EDIT_DIP, dpi)
    } else {
        sc(TOP_VIEW_DIP, dpi)
    }
}

pub(crate) fn bot_bar_h(dpi: i32, editing: bool, fullscreen: bool) -> i32 {
    if fullscreen && !editing {
        0
    } else if editing {
        sc(BOT_EDIT_DIP, dpi)
    } else {
        sc(BOT_VIEW_DIP, dpi)
    }
}

/// Exact image canvas rectangle inside client area `cw × ch`.
pub(crate) fn viewport_rect(cw: i32, ch: i32, dpi: i32, editing: bool, fullscreen: bool, info_open: bool) -> RECT {
    let top = top_bar_h(dpi, editing, fullscreen);
    let bot = bot_bar_h(dpi, editing, fullscreen);
    let right_pad = if !editing && !fullscreen && info_open && cw > sc(INFO_W_DIP + 220, dpi) {
        sc(INFO_W_DIP, dpi)
    } else {
        0
    };
    RECT {
        left: 0,
        top: top.min(ch),
        right: (cw - right_pad).max(0),
        bottom: (ch - bot).max(top.min(ch)),
    }
}

/// Info drawer rectangle when open.
pub(crate) fn info_drawer_rect(cw: i32, ch: i32, dpi: i32, editing: bool, fullscreen: bool, info_open: bool) -> Option<RECT> {
    if editing || fullscreen || !info_open || cw <= sc(INFO_W_DIP + 220, dpi) {
        return None;
    }
    let top = top_bar_h(dpi, false, false);
    let bot = bot_bar_h(dpi, false, false);
    let w = sc(INFO_W_DIP, dpi);
    Some(RECT { left: cw - w, top, right: cw, bottom: (ch - bot).max(top) })
}

/// Maps zoom value `z` to normalized slider fraction `0.0..=1.0` (logarithmic feel matching Windows Photos).
pub(crate) fn zoom_to_slider(z: f64, fit: f64) -> f64 {
    let min_z = fit.clamp(0.05, 0.1);
    let max_z = 8.0_f64.max(min_z * 2.0);
    let clamped = z.clamp(min_z, max_z);
    ((clamped / min_z).ln() / (max_z / min_z).ln()).clamp(0.0, 1.0)
}

/// Maps normalized slider fraction `0.0..=1.0` back to zoom factor `z`.
pub(crate) fn slider_to_zoom(t: f64, fit: f64) -> f64 {
    let min_z = fit.clamp(0.05, 0.1);
    let max_z = 8.0_f64.max(min_z * 2.0);
    min_z * (max_z / min_z).powf(t.clamp(0.0, 1.0))
}

/// Quick ratio buttons shown inline on the Edit Crop bar when there is room.
pub(crate) const QUICK_ASPECTS: [AspectRatio; 5] = [
    AspectRatio::Free,
    AspectRatio::Original,
    AspectRatio::Square,
    AspectRatio::R16x9,
    AspectRatio::R4x3,
];

/// Builds all clickable/draggable rectangles for the current frame.
pub(crate) fn layout_items(a: &App, cw: i32, ch: i32, fullscreen: bool) -> Vec<HitItem> {
    let mut out = Vec::with_capacity(48);
    let dpi = a.dpi.max(96);
    let px = |v: i32| sc(v, dpi);
    let editing = a.edit.is_some();
    let has_img = a.img.is_some();
    let has_file = !a.files.is_empty();
    let top_h = top_bar_h(dpi, editing, fullscreen);
    let bot_h = bot_bar_h(dpi, editing, fullscreen);

    // Window controls on far right of top bar (outside fullscreen).
    let win_w = px(46);
    let win_left = if !fullscreen && top_h > 0 {
        let mut x = cw;
        for id in [UiId::WinClose, UiId::WinMax, UiId::WinMin] {
            x -= win_w;
            out.push(HitItem { id, rect: RECT { left: x, top: 0, right: x + win_w, bottom: top_h }, enabled: true });
        }
        x
    } else {
        cw
    };

    if let Some(ed) = a.edit.as_ref() {
        // ---------- EDIT MODE TOP BAR ----------
        let by = (top_h - px(32)) / 2;
        let bh = px(32);
        let mut lx = px(10);
        let push_l = |out: &mut Vec<HitItem>, lx: &mut i32, id: UiId, w: i32, enabled: bool| {
            out.push(HitItem { id, rect: RECT { left: *lx, top: by, right: *lx + w, bottom: by + bh }, enabled });
            *lx += w + px(4);
        };
        push_l(&mut out, &mut lx, UiId::EditUndo, px(34), ed.can_undo());
        push_l(&mut out, &mut lx, UiId::EditRedo, px(34), ed.can_redo());
        push_l(&mut out, &mut lx, UiId::EditReset, px(70), ed.is_dirty());

        // Right controls: Cancel, Save Options, Copy (from right to left before window buttons)
        let mut rx = win_left - px(10);
        let mut push_r = |id: UiId, w: i32, enabled: bool| {
            rx -= w;
            out.push(HitItem { id, rect: RECT { left: rx, top: by, right: rx + w, bottom: by + bh }, enabled });
            rx -= px(6);
        };
        push_r(UiId::EditCancel, px(84), true);
        push_r(UiId::EditSaveOpts, px(136), true);
        push_r(UiId::EditCopy, px(82), true);

        // Center tabs: Crop | Markup
        let tab_w = px(112);
        let gap = px(6);
        let total_tabs = tab_w * 2 + gap;
        let tab_x = ((cw - total_tabs) / 2).max(lx + px(8)).min((rx - total_tabs).max(lx));
        out.push(HitItem { id: UiId::EditTabCrop, rect: RECT { left: tab_x, top: by, right: tab_x + tab_w, bottom: by + bh }, enabled: true });
        out.push(HitItem { id: UiId::EditTabMarkup, rect: RECT { left: tab_x + tab_w + gap, top: by, right: tab_x + total_tabs, bottom: by + bh }, enabled: true });

        // ---------- EDIT MODE BOTTOM BAR ----------
        let btop = ch - bot_h;
        let cy = btop + (bot_h - px(34)) / 2;
        let ch_btn = px(34);
        match ed.tab {
            EditTab::Crop => {
                // Compute centered layout of: 4 transforms + aspect dropdown + quick pills + orientation + straighten slider
                let show_quick = cw >= px(980);
                let slider_w = px(140);
                let mut total = px(34) * 4 + px(4) * 3 + px(14) + px(110) + px(8) + px(64) + px(16) + slider_w + px(54);
                if show_quick {
                    total += QUICK_ASPECTS.len() as i32 * px(58) + px(10);
                }
                let mut x = ((cw - total) / 2).max(px(12));
                for id in [UiId::CropRotCcw, UiId::CropRotCw, UiId::CropFlipH, UiId::CropFlipV] {
                    out.push(HitItem { id, rect: RECT { left: x, top: cy, right: x + px(34), bottom: cy + ch_btn }, enabled: true });
                    x += px(38);
                }
                x += px(10);
                out.push(HitItem { id: UiId::CropAspectDrop, rect: RECT { left: x, top: cy, right: x + px(110), bottom: cy + ch_btn }, enabled: true });
                x += px(116);
                if show_quick {
                    for i in 0..QUICK_ASPECTS.len() {
                        out.push(HitItem { id: UiId::CropAspectQuick(i), rect: RECT { left: x, top: cy, right: x + px(54), bottom: cy + ch_btn }, enabled: true });
                        x += px(58);
                    }
                    x += px(4);
                }
                out.push(HitItem {
                    id: UiId::CropOrientation,
                    rect: RECT { left: x, top: cy, right: x + px(64), bottom: cy + ch_btn },
                    enabled: ed.aspect.supports_orientation(),
                });
                x += px(78);
                out.push(HitItem {
                    id: UiId::CropStraighten,
                    rect: RECT { left: x, top: cy, right: x + slider_w, bottom: cy + ch_btn },
                    enabled: true,
                });
            }
            EditTab::Markup => {
                let swatch_step = px(26);
                let slider_w = px(116);
                let total = px(78) + px(88) + px(84) + px(18) + (PALETTE.len() as i32) * swatch_step + px(18) + slider_w + px(48) + px(72);
                let mut x = ((cw - total) / 2).max(px(12));
                for (id, w) in [(UiId::MarkupPen, px(74)), (UiId::MarkupHighlighter, px(86)), (UiId::MarkupEraser, px(82))] {
                    out.push(HitItem { id, rect: RECT { left: x, top: cy, right: x + w, bottom: cy + ch_btn }, enabled: true });
                    x += w + px(4);
                }
                x += px(12);
                let sw_y = btop + (bot_h - px(22)) / 2;
                for i in 0..PALETTE.len() {
                    out.push(HitItem { id: UiId::MarkupColor(i), rect: RECT { left: x, top: sw_y, right: x + px(22), bottom: sw_y + px(22) }, enabled: true });
                    x += swatch_step;
                }
                x += px(12);
                out.push(HitItem { id: UiId::MarkupSizeSlider, rect: RECT { left: x, top: cy, right: x + slider_w, bottom: cy + ch_btn }, enabled: true });
                x += slider_w + px(44);
                out.push(HitItem { id: UiId::MarkupClear, rect: RECT { left: x, top: cy, right: x + px(70), bottom: cy + ch_btn }, enabled: !ed.strokes.is_empty() });
            }
        }
        return out;
    }

    // ---------- NORMAL VIEW MODE TOP BAR ----------
    if top_h > 0 {
        let by = (top_h - px(32)) / 2;
        let bh = px(32);
        let mut x = px(8);
        let push = |out: &mut Vec<HitItem>, x: &mut i32, id: UiId, w: i32, enabled: bool| {
            out.push(HitItem { id, rect: RECT { left: *x, top: by, right: *x + w, bottom: by + bh }, enabled });
            *x += w + px(4);
        };
        push(&mut out, &mut x, UiId::Edit, px(76), has_img);
        push(&mut out, &mut x, UiId::RotateCw, px(34), has_img);
        push(&mut out, &mut x, UiId::Delete, px(34), has_file);
        push(&mut out, &mut x, UiId::Print, px(34), has_img);
        push(&mut out, &mut x, UiId::Copy, px(34), has_file);
        push(&mut out, &mut x, UiId::MoreMenu, px(34), has_file);

        let ow_w = px(136);
        let ow_x = win_left - ow_w - px(8);
        if ow_x > x + px(40) {
            out.push(HitItem { id: UiId::OpenWith, rect: RECT { left: ow_x, top: by, right: ow_x + ow_w, bottom: by + bh }, enabled: has_file });
        }
    }

    // ---------- NORMAL VIEW MODE BOTTOM BAR ----------
    if bot_h > 0 {
        let btop = ch - bot_h;
        let by = btop + (bot_h - px(28)) / 2;
        let bh = px(28);
        // Center Info button
        let cx = cw / 2;
        out.push(HitItem { id: UiId::InfoToggle, rect: RECT { left: cx - px(16), top: by, right: cx + px(16), bottom: by + bh }, enabled: has_file });

        // Right Zoom & Fullscreen strip (from right to left)
        let mut rx = cw - px(8);
        let mut push_r = |id: UiId, w: i32, enabled: bool| {
            rx -= w;
            out.push(HitItem { id, rect: RECT { left: rx, top: by, right: rx + w, bottom: by + bh }, enabled });
            rx -= px(4);
        };
        push_r(UiId::Fullscreen, px(30), true);
        push_r(UiId::ZoomIn, px(28), has_img);
        push_r(UiId::ZoomSlider, px(112), has_img);
        push_r(UiId::ZoomOut, px(28), has_img);
        push_r(UiId::ZoomDrop, px(68), has_img);
        push_r(UiId::FitToggle, px(30), has_img);
    }

    // ---------- INFO DRAWER BUTTONS ----------
    if let Some(dr) = info_drawer_rect(cw, ch, dpi, false, fullscreen, a.info_open) {
        out.push(HitItem {
            id: UiId::InfoClose,
            rect: RECT { left: dr.right - px(36), top: dr.top + px(8), right: dr.right - px(8), bottom: dr.top + px(36) },
            enabled: true,
        });
        let btn_y = dr.bottom - px(46);
        let bw = (dr.right - dr.left - px(36)) / 2;
        out.push(HitItem {
            id: UiId::InfoCopyPath,
            rect: RECT { left: dr.left + px(14), top: btn_y, right: dr.left + px(14) + bw, bottom: btn_y + px(32) },
            enabled: has_file,
        });
        out.push(HitItem {
            id: UiId::InfoReveal,
            rect: RECT { left: dr.left + px(22) + bw, top: btn_y, right: dr.right - px(14), bottom: btn_y + px(32) },
            enabled: has_file,
        });
    }

    out
}

/// Generous left/right edge navigation width inside the canvas viewport (18% width, 96..=220 DIP, capped at 25%).
pub(crate) fn edge_width(vw: i32, dpi: i32) -> i32 {
    if vw <= 0 { return 0; }
    ((vw as f64 * 0.18).round() as i32).clamp(sc(96, dpi), sc(220, dpi)).min(vw / 4)
}

/// Hit-tests chrome controls first, then view-mode edge navigation zones inside `vp`.
pub(crate) fn hit_test(a: &App, cw: i32, ch: i32, fullscreen: bool, pt: (i32, i32)) -> Option<UiId> {
    let items = layout_items(a, cw, ch, fullscreen);
    if let Some(it) = items.iter().find(|it| pt.0 >= it.rect.left && pt.0 < it.rect.right && pt.1 >= it.rect.top && pt.1 < it.rect.bottom) {
        return it.enabled.then_some(it.id);
    }
    if a.edit.is_some() || a.files.len() <= 1 {
        return None;
    }
    let vp = viewport_rect(cw, ch, a.dpi.max(96), false, fullscreen, a.info_open);
    if pt.0 < vp.left || pt.0 >= vp.right || pt.1 < vp.top || pt.1 >= vp.bottom {
        return None;
    }
    let ew = edge_width(vp.right - vp.left, a.dpi.max(96));
    if pt.0 < vp.left + ew && a.idx > 0 {
        return Some(UiId::EdgePrev);
    }
    if pt.0 >= vp.right - ew && a.idx + 1 < a.files.len() {
        return Some(UiId::EdgeNext);
    }
    None
}

/// Returns `true` if client point `(x, y)` lies on a draggable empty region of the Top Bar (`HTCAPTION`).
pub(crate) fn is_caption_point(a: &App, cw: i32, ch: i32, fullscreen: bool, pt: (i32, i32)) -> bool {
    if fullscreen {
        return false;
    }
    let top_h = top_bar_h(a.dpi.max(96), a.edit.is_some(), false);
    if pt.1 < 0 || pt.1 >= top_h || pt.0 < 0 || pt.0 >= cw {
        return false;
    }
    let items = layout_items(a, cw, ch, false);
    !items.iter().any(|it| pt.0 >= it.rect.left && pt.0 < it.rect.right && pt.1 >= it.rect.top && pt.1 < it.rect.bottom)
}

/// Finds the screen rect of a specific `UiId` (useful for anchoring popup menus cleanly under buttons).
pub(crate) fn item_rect(a: &App, cw: i32, ch: i32, fullscreen: bool, id: UiId) -> Option<RECT> {
    layout_items(a, cw, ch, fullscreen).into_iter().find(|it| it.id == id).map(|it| it.rect)
}

/// Shows a transient toast notification for 1.8 seconds.
pub(crate) fn show_toast(hwnd: HWND, text: impl Into<String>) {
    let msg = text.into();
    APP.with_borrow_mut(|a| a.toast = Some(msg));
    if !hwnd.is_null() {
        unsafe {
            SetTimer(hwnd, TIMER_TOAST, 1800, None);
            InvalidateRect(hwnd, null(), 0);
        }
    }
}

// ---------- GDI+ / GDI drawing helpers ----------

unsafe fn fill_round(g: *mut GpGraphics, r: RECT, rad: f32, argb: u32) {
    let (x, y, w, h) = (r.left as f32, r.top as f32, (r.right - r.left) as f32, (r.bottom - r.top) as f32);
    if w <= 0.0 || h <= 0.0 { return; }
    let d = (rad * 2.0).min(w).min(h);
    unsafe {
        let mut brush: *mut GpSolidFill = null_mut();
        if GdipCreateSolidFill(argb, &mut brush) != 0 || brush.is_null() { return; }
        if d <= 1.0 {
            GdipFillRectangle(g, brush as *mut GpBrush, x, y, w, h);
        } else {
            let mut path: *mut GpPath = null_mut();
            if GdipCreatePath(FillModeAlternate, &mut path) == 0 && !path.is_null() {
                GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
                GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
                GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
                GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
                GdipClosePathFigure(path);
                GdipFillPath(g, brush as *mut GpBrush, path);
                GdipDeletePath(path);
            }
        }
        GdipDeleteBrush(brush as *mut GpBrush);
    }
}

unsafe fn stroke_round(g: *mut GpGraphics, r: RECT, rad: f32, width: f32, argb: u32) {
    let (x, y, w, h) = (r.left as f32, r.top as f32, (r.right - r.left) as f32, (r.bottom - r.top) as f32);
    if w <= 0.0 || h <= 0.0 { return; }
    let d = (rad * 2.0).min(w).min(h);
    unsafe {
        let mut pen: *mut GpPen = null_mut();
        if GdipCreatePen1(argb, width, UnitPixel, &mut pen) != 0 || pen.is_null() { return; }
        let mut path: *mut GpPath = null_mut();
        if GdipCreatePath(FillModeAlternate, &mut path) == 0 && !path.is_null() {
            GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
            GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
            GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
            GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
            GdipClosePathFigure(path);
            GdipDrawPath(g, pen, path);
            GdipDeletePath(path);
        }
        GdipDeletePen(pen);
    }
}

unsafe fn fill_rect(g: *mut GpGraphics, l: i32, t: i32, r: i32, b: i32, argb: u32) {
    if r <= l || b <= t { return; }
    unsafe {
        let mut brush: *mut GpSolidFill = null_mut();
        if GdipCreateSolidFill(argb, &mut brush) == 0 && !brush.is_null() {
            GdipFillRectangle(g, brush as *mut GpBrush, l as f32, t as f32, (r - l) as f32, (b - t) as f32);
            GdipDeleteBrush(brush as *mut GpBrush);
        }
    }
}

unsafe fn draw_text(dc: HDC, s: &str, mut r: RECT, color: u32, font: HFONT, flags: u32) {
    unsafe {
        let old = SelectObject(dc, font as _);
        SetBkMode(dc, TRANSPARENT as _);
        SetTextColor(dc, color);
        DrawTextW(dc, wide(s).as_ptr(), -1, &mut r, flags | DT_NOPREFIX);
        SelectObject(dc, old);
    }
}

/// Draws `s` horizontally mirrored around the horizontal center of `r` (used to mirror the rotate-CW glyph for CCW).
unsafe fn draw_text_mirrored_x(dc: HDC, s: &str, r: RECT, color: u32, font: HFONT, flags: u32) {
    unsafe {
        let prev_mode = SetGraphicsMode(dc, GM_ADVANCED);
        let mut prev_xf: XFORM = std::mem::zeroed();
        GetWorldTransform(dc, &mut prev_xf);
        let xf = XFORM {
            eM11: -1.0,
            eM12: 0.0,
            eM21: 0.0,
            eM22: 1.0,
            eDx: (r.left + r.right) as f32,
            eDy: 0.0,
        };
        SetWorldTransform(dc, &xf);
        draw_text(dc, s, r, color, font, flags);
        SetWorldTransform(dc, &prev_xf);
        SetGraphicsMode(dc, prev_mode);
    }
}

unsafe fn draw_slider(g: *mut GpGraphics, r: RECT, frac: f64, dpi: i32, enabled: bool, hot: bool, centered_zero: bool) {
    let pad = sc(8, dpi);
    let x0 = (r.left + pad) as f32;
    let x1 = (r.right - pad).max(r.left + pad + 1) as f32;
    let cy = ((r.top + r.bottom) / 2) as f32;
    let th = sc(3, dpi).max(2) as f32;
    let t = frac.clamp(0.0, 1.0) as f32;
    let tx = x0 + (x1 - x0) * t;
    unsafe {
        // Track background
        fill_round(g, RECT { left: x0 as i32, top: (cy - th * 0.5) as i32, right: x1 as i32, bottom: (cy + th * 0.5 + 1.0) as i32 }, th * 0.5, 0xFF4A_4A52);
        // Active fill
        let fill_col = if enabled { ACCENT } else { 0xFF5A_5A60 };
        let (fl, fr) = if centered_zero {
            let mid = (x0 + x1) * 0.5;
            (mid.min(tx), mid.max(tx))
        } else {
            (x0, tx)
        };
        if fr > fl {
            fill_round(g, RECT { left: fl as i32, top: (cy - th * 0.5) as i32, right: fr as i32, bottom: (cy + th * 0.5 + 1.0) as i32 }, th * 0.5, fill_col);
        }
        // Center tick for straighten slider
        if centered_zero {
            let mid = ((x0 + x1) * 0.5) as i32;
            fill_rect(g, mid, (cy - sc(6, dpi) as f32) as i32, mid + 1, (cy + sc(6, dpi) as f32) as i32, 0x90FF_FFFF);
        }
        // Thumb circle
        let rad = sc(if hot { 7 } else { 6 }, dpi) as f32;
        let mut ring: *mut GpSolidFill = null_mut();
        if GdipCreateSolidFill(0xFF3A_3A40, &mut ring) == 0 && !ring.is_null() {
            GdipFillEllipse(g, ring as *mut GpBrush, tx - rad - 1.5, cy - rad - 1.5, (rad + 1.5) * 2.0, (rad + 1.5) * 2.0);
            GdipDeleteBrush(ring as *mut GpBrush);
        }
        let mut knob: *mut GpSolidFill = null_mut();
        if GdipCreateSolidFill(fill_col, &mut knob) == 0 && !knob.is_null() {
            GdipFillEllipse(g, knob as *mut GpBrush, tx - rad + 1.5, cy - rad + 1.5, (rad - 1.5) * 2.0, (rad - 1.5) * 2.0);
            GdipDeleteBrush(knob as *mut GpBrush);
        }
    }
}

/// Paints all chrome bars, edit overlays, file info drawer, edge navigation pills, and toast banners.
pub(crate) unsafe fn draw(hwnd: HWND, dc: HDC, cw: i32, ch: i32, fullscreen: bool) {
    let st = CHROME.get();
    let mut g: *mut GpGraphics = null_mut();
    unsafe {
        if GdipCreateFromHDC(dc, &mut g) != 0 || g.is_null() {
            return;
        }
        GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    }

    APP.with_borrow(|a| {
        let dpi = a.dpi.max(96);
        let px = |v: i32| sc(v, dpi);
        let editing = a.edit.is_some();
        let top_h = top_bar_h(dpi, editing, fullscreen);
        let bot_h = bot_bar_h(dpi, editing, fullscreen);
        let vp = viewport_rect(cw, ch, dpi, editing, fullscreen, a.info_open);

        let f_ui = unsafe { CreateFontW(-px(13), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide(sans_face()).as_ptr()) };
        let f_bold = unsafe { CreateFontW(-px(13), 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 5, 0, wide(sans_face()).as_ptr()) };
        let f_small = unsafe { CreateFontW(-px(12), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide(sans_face()).as_ptr()) };
        let f_ico = unsafe { CreateFontW(-px(15), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide(icon_face()).as_ptr()) };
        let f_ico_sm = unsafe { CreateFontW(-px(11), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide(icon_face()).as_ptr()) };

        // 1. Edit canvas overlays (Markup strokes + Crop frame) clipped strictly inside `vp`.
        if let Some(ed) = a.edit.as_ref() {
            if let Some((z, lx, ly)) = view(a, (vp.right - vp.left) as f64, (vp.bottom - vp.top) as f64) {
                let img_x = vp.left as f64 + lx;
                let img_y = vp.top as f64 + ly;
                let disp_w = ed.working.w as f64 * z;
                let disp_h = ed.working.h as f64 * z;
                unsafe {
                    GdipSetClipRectI(g, vp.left, vp.top, vp.right - vp.left, vp.bottom - vp.top, CombineModeReplace);
                    crate::edit::draw_strokes_gdip(g, &ed.strokes, img_x as f32, img_y as f32, disp_w as f32, disp_h as f32);
                    if ed.tab == EditTab::Crop {
                        let img_rect = RECT {
                            left: img_x.round() as i32,
                            top: img_y.round() as i32,
                            right: (img_x + disp_w).round() as i32,
                            bottom: (img_y + disp_h).round() as i32,
                        };
                        let crop_screen = RECT {
                            left: (img_x + ed.crop.l * disp_w).round() as i32,
                            top: (img_y + ed.crop.t * disp_h).round() as i32,
                            right: (img_x + ed.crop.r * disp_w).round() as i32,
                            bottom: (img_y + ed.crop.b * disp_h).round() as i32,
                        };
                        let (_, _, cw_px, ch_px) = ed.crop.pixel_rect(ed.working.w, ed.working.h);
                        crate::edit::draw_crop_overlay(dc, g, vp, img_rect, crop_screen, (cw_px, ch_px), ed.crop_drag.is_some(), dpi, f_small);
                    } else if !ed.crop.is_full() {
                        // In Markup tab, subtly dim outside an active crop so the kept area remains clear while drawing.
                        let ir = RECT {
                            left: img_x.round() as i32,
                            top: img_y.round() as i32,
                            right: (img_x + disp_w).round() as i32,
                            bottom: (img_y + disp_h).round() as i32,
                        };
                        let cr = RECT {
                            left: (img_x + ed.crop.l * disp_w).round() as i32,
                            top: (img_y + ed.crop.t * disp_h).round() as i32,
                            right: (img_x + ed.crop.r * disp_w).round() as i32,
                            bottom: (img_y + ed.crop.b * disp_h).round() as i32,
                        };
                        fill_rect(g, ir.left, ir.top, ir.right, cr.top, 0x7000_0000);
                        fill_rect(g, ir.left, cr.bottom, ir.right, ir.bottom, 0x7000_0000);
                        fill_rect(g, ir.left, cr.top, cr.left, cr.bottom, 0x7000_0000);
                        fill_rect(g, cr.right, cr.top, ir.right, cr.bottom, 0x7000_0000);
                        stroke_round(g, cr, 0.0, 1.0, 0x80FF_FFFF);
                    }
                    GdipResetClip(g);
                }
            }
        }

        // 2. View mode Edge Navigation arrows on left/right edge hover.
        if !editing && a.files.len() > 1 {
            let active_edge = match st.pressed.or(st.hot) {
                Some(UiId::EdgePrev) if a.idx > 0 => Some(UiId::EdgePrev),
                Some(UiId::EdgeNext) if a.idx + 1 < a.files.len() => Some(UiId::EdgeNext),
                _ => None,
            };
            if let Some(edge) = active_edge {
                let (bw, bh, m) = (px(34), px(58), px(14));
                let cy = (vp.top + vp.bottom - bh) / 2;
                let left = if edge == UiId::EdgePrev { vp.left + m } else { vp.right - m - bw };
                let r = RECT { left, top: cy, right: left + bw, bottom: cy + bh };
                let bg = if st.pressed == Some(edge) { 0xEB45_454B } else { 0xDB2C_2C30 };
                unsafe {
                    fill_round(g, r, px(8) as f32, bg);
                    stroke_round(g, r, px(8) as f32, 1.0, 0x55FF_FFFF);
                    draw_text(dc, if edge == UiId::EdgePrev { "\u{E76B}" } else { "\u{E76C}" }, r, TEXT_MAIN, f_ico, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }
            }
        }

        let items = layout_items(a, cw, ch, fullscreen);
        let find_item = |id: UiId| items.iter().find(|it| it.id == id).copied();

        // 3. Top bar background & hairline.
        if top_h > 0 {
            unsafe {
                fill_rect(g, 0, 0, cw, top_h, BAR_BG);
                fill_rect(g, 0, top_h - 1, cw, top_h, BAR_LINE);
            }
        }

        // 4. Bottom bar background & hairline.
        if bot_h > 0 {
            unsafe {
                fill_rect(g, 0, ch - bot_h, cw, ch, BAR_BG);
                fill_rect(g, 0, ch - bot_h, cw, ch - bot_h + 1, BAR_LINE);
            }
        }

        // Helper for drawing a button pill / icon button.
        let btn_bg = |it: HitItem, filled: bool, active: bool, accent: bool| -> Option<u32> {
            let hot = it.enabled && st.hot == Some(it.id);
            let pr = it.enabled && st.pressed == Some(it.id);
            if accent {
                return Some(if !it.enabled { BTN_IDLE } else if pr { 0xFF00_64B4 } else if hot { ACCENT_BTN_HOVER } else { ACCENT_BTN });
            }
            if it.id == UiId::WinClose {
                return (hot || pr).then_some(if pr { 0xFFA2_2317 } else { CLOSE_HOVER });
            }
            if pr {
                Some(BTN_PRESS)
            } else if hot {
                Some(BTN_HOVER)
            } else if active {
                Some(0xFF32_3238)
            } else if filled {
                Some(BTN_IDLE)
            } else {
                None
            }
        };

        // 5. Window controls (─ □ ×).
        let is_max = !hwnd.is_null() && unsafe { IsZoomed(hwnd) != 0 };
        for (id, glyph) in [
            (UiId::WinMin, "\u{E921}"),
            (UiId::WinMax, if is_max { "\u{E923}" } else { "\u{E922}" }),
            (UiId::WinClose, "\u{E8BB}"),
        ] {
            if let Some(it) = find_item(id) {
                unsafe {
                    if let Some(bg) = btn_bg(it, false, false, false) {
                        fill_rect(g, it.rect.left, it.rect.top, it.rect.right, it.rect.bottom, bg);
                    }
                    draw_text(dc, glyph, it.rect, TEXT_MAIN, f_ico_sm, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }
            }
        }

        // 6. Mode-specific Top & Bottom Bars.
        if let Some(ed) = a.edit.as_ref() {
            unsafe {
                draw_edit_bars(dc, g, ed, &items, st, dpi, f_ui, f_bold, f_small, f_ico, f_ico_sm, &btn_bg);
            }
        } else {
            unsafe {
                draw_view_bars(dc, g, a, cw, ch, vp, &items, st, dpi, f_ui, f_bold, f_small, f_ico, f_ico_sm, &btn_bg);
            }
        }

        // 7. Right-hand File Info drawer (View mode).
        if let Some(dr) = info_drawer_rect(cw, ch, dpi, editing, fullscreen, a.info_open) {
            unsafe {
                draw_info_drawer(dc, g, a, dr, &items, st, dpi, f_ui, f_bold, f_small, f_ico_sm, &btn_bg);
            }
        }

        // 8. Toolbar icon tooltip (never shown for EdgePrev/EdgeNext).
        if st.pressed.is_none() && st.slider_drag.is_none()
            && let Some(hid) = st.hot
            && let Some(tip) = toolbar_tooltip(hid)
            && let Some(it) = find_item(hid)
        {
            let tw = px(tip.chars().count() as i32 * 10 + 24).max(px(72));
            let th = px(26);
            let tx = ((it.rect.left + it.rect.right - tw) / 2).clamp(px(6), (cw - tw - px(6)).max(px(6)));
            let ty = if it.rect.top < ch / 2 { it.rect.bottom + px(6) } else { it.rect.top - th - px(6) };
            let tr = RECT { left: tx, top: ty, right: tx + tw, bottom: ty + th };
            unsafe {
                fill_round(g, tr, px(5) as f32, 0xF028_282C);
                stroke_round(g, tr, px(5) as f32, 1.0, 0x55FF_FFFF);
                draw_text(dc, tip, tr, TEXT_MAIN, f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
        }

        // 9. Transient Toast notification.
        if let Some(toast) = a.toast.as_deref() {
            let tw = (px(toast.chars().count() as i32 * 11 + 52)).clamp(px(160), (cw - px(40)).max(px(160)));
            let th = px(34);
            let tx = (cw - tw) / 2;
            let ty = (ch - bot_h - th - px(16)).max(top_h + px(12));
            let tr = RECT { left: tx, top: ty, right: tx + tw, bottom: ty + th };
            unsafe {
                fill_round(g, tr, px(8) as f32, 0xEC24_2428);
                stroke_round(g, tr, px(8) as f32, 1.0, 0x664C_C2FF);
                draw_text(dc, toast, tr, TEXT_MAIN, f_ui, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            }
        }

        unsafe {
            DeleteObject(f_ui as _);
            DeleteObject(f_bold as _);
            DeleteObject(f_small as _);
            DeleteObject(f_ico as _);
            DeleteObject(f_ico_sm as _);
        }
    });

    unsafe { GdipDeleteGraphics(g) };
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_view_bars(
    dc: HDC,
    g: *mut GpGraphics,
    a: &App,
    cw: i32,
    ch: i32,
    vp: RECT,
    items: &[HitItem],
    st: ChromeState,
    dpi: i32,
    f_ui: HFONT,
    f_bold: HFONT,
    f_small: HFONT,
    f_ico: HFONT,
    f_ico_sm: HFONT,
    btn_bg: &impl Fn(HitItem, bool, bool, bool) -> Option<u32>,
) {
    let px = |v: i32| sc(v, dpi);
    let find = |id: UiId| items.iter().find(|it| it.id == id).copied();
    let fg = |on: bool| if on { TEXT_MAIN } else { TEXT_OFF };
    let top_h = top_bar_h(dpi, false, full::on());
    let bot_h = bot_bar_h(dpi, false, full::on());

    // Top bar: Edit pill button
    if let Some(it) = find(UiId::Edit) {
        unsafe {
            if let Some(bg) = btn_bg(it, true, false, false) {
                fill_round(g, it.rect, px(5) as f32, bg);
            }
            let ir = RECT { left: it.rect.left + px(8), right: it.rect.left + px(28), ..it.rect };
            let tr = RECT { left: it.rect.left + px(28), right: it.rect.right - px(6), ..it.rect };
            draw_text(dc, "\u{E70F}", ir, fg(it.enabled), f_ico, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            draw_text(dc, t!("Изменить", "Edit", ja: "編集"), tr, fg(it.enabled), f_ui, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
    }

    // Top bar: icon buttons
    for (id, glyph) in [
        (UiId::RotateCw, "\u{E7AD}"),
        (UiId::Delete, "\u{E74D}"),
        (UiId::Print, "\u{E749}"),
        (UiId::Copy, "\u{E8C8}"),
        (UiId::MoreMenu, "\u{E712}"),
    ] {
        if let Some(it) = find(id) {
            unsafe {
                if let Some(bg) = btn_bg(it, false, false, false) {
                    fill_round(g, it.rect, px(5) as f32, bg);
                }
                draw_text(dc, glyph, it.rect, fg(it.enabled), f_ico, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
        }
    }

    // Top bar: "プログラムから開く ⌄"
    if let Some(it) = find(UiId::OpenWith) {
        unsafe {
            if let Some(bg) = btn_bg(it, true, false, false) {
                fill_round(g, it.rect, px(5) as f32, bg);
            }
            let tr = RECT { left: it.rect.left + px(8), right: it.rect.right - px(22), ..it.rect };
            let cr = RECT { left: it.rect.right - px(22), right: it.rect.right - px(6), ..it.rect };
            draw_text(dc, t!("Открыть с помощью", "Open with", ja: "プログラムから開く"), tr, fg(it.enabled), f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            draw_text(dc, "\u{E70D}", cr, fg(it.enabled), f_ico_sm, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
    }

    // Top bar: centered filename
    if top_h > 0 {
        let left_bound = find(UiId::MoreMenu).map_or(px(12), |it| it.rect.right + px(12));
        let right_bound = find(UiId::OpenWith)
            .or_else(|| find(UiId::WinMin))
            .map_or(cw - px(12), |it| it.rect.left - px(12));
        if right_bound > left_bound + px(40) {
            let name = a
                .files
                .get(a.idx)
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| t!("Просмотр фото", "Photo viewer", ja: "フォト ビューアー").into());
            let nr = RECT { left: left_bound, top: 0, right: right_bound, bottom: top_h };
            unsafe { draw_text(dc, &name, nr, TEXT_MAIN, f_bold, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS) };
        }
    }

    // Bottom bar
    if bot_h > 0 {
        let btop = ch - bot_h;
        // Left metadata: Format | W x H | Size | idx/total
        if let Some(inf) = a.info.as_ref() {
            let mut x = px(14);
            let mut put_meta = |text: &str, col: u32, w: i32| {
                let r = RECT { left: x, top: btop, right: x + w, bottom: ch };
                unsafe { draw_text(dc, text, r, col, f_small, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS) };
                x += w + px(8);
            };
            put_meta(&inf.format, TEXT_MAIN, px(44));
            if let Some(img) = a.img.as_ref() {
                let dims = format!("{} × {}", img.w, img.h);
                put_meta(&dims, TEXT_DIM, px(92));
            }
            if inf.file_size > 0 {
                let sz = info::format_bytes(inf.file_size);
                put_meta(&sz, TEXT_DIM, px(64));
            }
            if a.files.len() > 1 {
                let pos = format!("{} / {}", a.idx + 1, a.files.len());
                put_meta(&pos, TEXT_DIM, px(68));
            }
        }

        // Center Info button
        if let Some(it) = find(UiId::InfoToggle) {
            unsafe {
                if let Some(bg) = btn_bg(it, false, a.info_open, false) {
                    fill_round(g, it.rect, px(5) as f32, bg);
                }
                let col = if a.info_open { 0x00FF_C24C } else { fg(it.enabled) };
                draw_text(dc, "\u{E946}", it.rect, col, f_ico, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                if a.info_open {
                    fill_rect(g, it.rect.left + px(6), it.rect.bottom - px(2), it.rect.right - px(6), it.rect.bottom, ACCENT);
                }
            }
        }

        // Zoom percentage & slider
        let (cur_z, fit_z) = match (a.img.as_ref(), view(a, (vp.right - vp.left) as f64, (vp.bottom - vp.top) as f64)) {
            (Some(i), Some((z, _, _))) => {
                let fit = ((vp.right - vp.left) as f64 / i.w as f64).min((vp.bottom - vp.top) as f64 / i.h as f64).min(1.0);
                (z, fit)
            }
            _ => (1.0, 1.0),
        };
        if let Some(it) = find(UiId::FitToggle) {
            unsafe {
                if let Some(bg) = btn_bg(it, false, a.zoom.is_some(), false) {
                    fill_round(g, it.rect, px(5) as f32, bg);
                }
                draw_text(dc, if a.zoom.is_none() { "\u{E9A6}" } else { "\u{E73F}" }, it.rect, fg(it.enabled), f_ico, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
        }
        if let Some(it) = find(UiId::ZoomDrop) {
            unsafe {
                if let Some(bg) = btn_bg(it, true, false, false) {
                    fill_round(g, it.rect, px(4) as f32, bg);
                }
                let pct = format!("{}%", (cur_z * 100.0).round() as i32);
                let tr = RECT { left: it.rect.left + px(6), right: it.rect.right - px(18), ..it.rect };
                let cr = RECT { left: it.rect.right - px(18), right: it.rect.right - px(4), ..it.rect };
                draw_text(dc, &pct, tr, fg(it.enabled), f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                draw_text(dc, "\u{E70D}", cr, fg(it.enabled), f_ico_sm, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
        }
        for (id, glyph) in [(UiId::ZoomOut, "\u{E71F}"), (UiId::ZoomIn, "\u{E8A3}"), (UiId::Fullscreen, "\u{E740}")] {
            if let Some(it) = find(id) {
                unsafe {
                    if let Some(bg) = btn_bg(it, false, false, false) {
                        fill_round(g, it.rect, px(5) as f32, bg);
                    }
                    draw_text(dc, glyph, it.rect, fg(it.enabled), f_ico, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }
            }
        }
        if let Some(it) = find(UiId::ZoomSlider) {
            let frac = zoom_to_slider(cur_z, fit_z);
            let hot = st.hot == Some(UiId::ZoomSlider) || st.slider_drag == Some(UiId::ZoomSlider);
            unsafe { draw_slider(g, it.rect, frac, dpi, it.enabled, hot, false) };
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_edit_bars(
    dc: HDC,
    g: *mut GpGraphics,
    ed: &EditState,
    items: &[HitItem],
    st: ChromeState,
    dpi: i32,
    f_ui: HFONT,
    f_bold: HFONT,
    f_small: HFONT,
    f_ico: HFONT,
    f_ico_sm: HFONT,
    btn_bg: &impl Fn(HitItem, bool, bool, bool) -> Option<u32>,
) {
    let px = |v: i32| sc(v, dpi);
    let find = |id: UiId| items.iter().find(|it| it.id == id).copied();
    let fg = |on: bool| if on { TEXT_MAIN } else { TEXT_OFF };

    // Top left: Undo, Redo, Reset
    for (id, glyph) in [(UiId::EditUndo, "\u{E7A7}"), (UiId::EditRedo, "\u{E7A6}")] {
        if let Some(it) = find(id) {
            unsafe {
                if let Some(bg) = btn_bg(it, false, false, false) {
                    fill_round(g, it.rect, px(5) as f32, bg);
                }
                draw_text(dc, glyph, it.rect, fg(it.enabled), f_ico, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
        }
    }
    if let Some(it) = find(UiId::EditReset) {
        unsafe {
            if let Some(bg) = btn_bg(it, true, false, false) {
                fill_round(g, it.rect, px(5) as f32, bg);
            }
            draw_text(dc, t!("Сброс", "Reset", ja: "リセット"), it.rect, fg(it.enabled), f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
    }

    // Center mode tabs: Crop | Markup
    for (id, tab, glyph, label) in [
        (UiId::EditTabCrop, EditTab::Crop, "\u{E7A8}", t!("Обрезка", "Crop", ja: "トリミング")),
        (UiId::EditTabMarkup, EditTab::Markup, "\u{E70F}", t!("Разметка", "Markup", ja: "マークアップ")),
    ] {
        if let Some(it) = find(id) {
            let active = ed.tab == tab;
            unsafe {
                if let Some(bg) = btn_bg(it, false, active, false) {
                    fill_round(g, it.rect, px(5) as f32, bg);
                }
                let ir = RECT { left: it.rect.left + px(8), right: it.rect.left + px(28), ..it.rect };
                let tr = RECT { left: it.rect.left + px(28), right: it.rect.right - px(6), ..it.rect };
                draw_text(dc, glyph, ir, if active { 0x00FF_C24C } else { TEXT_MAIN }, f_ico, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                draw_text(dc, label, tr, TEXT_MAIN, if active { f_bold } else { f_ui }, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                if active {
                    fill_rect(g, it.rect.left + px(14), it.rect.bottom - px(2), it.rect.right - px(14), it.rect.bottom, ACCENT);
                }
            }
        }
    }

    // Top right: Copy, Save Options (primary accent), Cancel
    if let Some(it) = find(UiId::EditCopy) {
        unsafe {
            if let Some(bg) = btn_bg(it, true, false, false) {
                fill_round(g, it.rect, px(5) as f32, bg);
            }
            let ir = RECT { left: it.rect.left + px(8), right: it.rect.left + px(26), ..it.rect };
            let tr = RECT { left: it.rect.left + px(26), right: it.rect.right - px(6), ..it.rect };
            draw_text(dc, "\u{E8C8}", ir, TEXT_MAIN, f_ico_sm, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            draw_text(dc, t!("Копия", "Copy", ja: "コピー"), tr, TEXT_MAIN, f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
    }
    if let Some(it) = find(UiId::EditSaveOpts) {
        unsafe {
            if let Some(bg) = btn_bg(it, true, false, true) {
                fill_round(g, it.rect, px(5) as f32, bg);
            }
            let tr = RECT { left: it.rect.left + px(8), right: it.rect.right - px(20), ..it.rect };
            let cr = RECT { left: it.rect.right - px(20), right: it.rect.right - px(4), ..it.rect };
            draw_text(dc, t!("Сохранить", "Save options", ja: "保存オプション"), tr, 0x00FF_FFFF, f_bold, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            draw_text(dc, "\u{E70D}", cr, 0x00FF_FFFF, f_ico_sm, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
    }
    if let Some(it) = find(UiId::EditCancel) {
        unsafe {
            if let Some(bg) = btn_bg(it, true, false, false) {
                fill_round(g, it.rect, px(5) as f32, bg);
            }
            draw_text(dc, t!("Отмена", "Cancel", ja: "キャンセル"), it.rect, TEXT_MAIN, f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
    }

    // Bottom context bar
    match ed.tab {
        EditTab::Crop => {
            for (id, glyph, mirrored) in [
                (UiId::CropRotCcw, "\u{E7AD}", true),
                (UiId::CropRotCw, "\u{E7AD}", false),
                (UiId::CropFlipH, "\u{E8AB}", false),
                (UiId::CropFlipV, "\u{E8CB}", false),
            ] {
                if let Some(it) = find(id) {
                    unsafe {
                        if let Some(bg) = btn_bg(it, true, false, false) {
                            fill_round(g, it.rect, px(5) as f32, bg);
                        }
                        if mirrored {
                            draw_text_mirrored_x(dc, glyph, it.rect, TEXT_MAIN, f_ico, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                        } else {
                            draw_text(dc, glyph, it.rect, TEXT_MAIN, f_ico, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                        }
                    }
                }
            }
            if let Some(it) = find(UiId::CropAspectDrop) {
                unsafe {
                    if let Some(bg) = btn_bg(it, true, false, false) {
                        fill_round(g, it.rect, px(5) as f32, bg);
                    }
                    let lbl = ed.aspect.label(ed.portrait);
                    let tr = RECT { left: it.rect.left + px(8), right: it.rect.right - px(20), ..it.rect };
                    let cr = RECT { left: it.rect.right - px(20), right: it.rect.right - px(4), ..it.rect };
                    draw_text(dc, lbl, tr, TEXT_MAIN, f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                    draw_text(dc, "\u{E70D}", cr, TEXT_MAIN, f_ico_sm, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }
            }
            for (i, &asp) in QUICK_ASPECTS.iter().enumerate() {
                if let Some(it) = find(UiId::CropAspectQuick(i)) {
                    let active = ed.aspect == asp;
                    unsafe {
                        if let Some(bg) = btn_bg(it, false, active, false) {
                            fill_round(g, it.rect, px(5) as f32, bg);
                        }
                        if active {
                            stroke_round(g, it.rect, px(5) as f32, 1.2, ACCENT);
                        }
                        let txt = match asp {
                            AspectRatio::Square => "1:1",
                            _ => asp.label(ed.portrait),
                        };
                        draw_text(dc, txt, it.rect, if active { 0x00FF_C24C } else { TEXT_DIM }, f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    }
                }
            }
            if let Some(it) = find(UiId::CropOrientation) {
                unsafe {
                    if let Some(bg) = btn_bg(it, true, false, false) {
                        fill_round(g, it.rect, px(5) as f32, bg);
                    }
                    let txt = if ed.portrait {
                        t!("Верт.", "Port.", ja: "縦向き")
                    } else {
                        t!("Гориз.", "Land.", ja: "横向き")
                    };
                    draw_text(dc, txt, it.rect, fg(it.enabled), f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }
            }
            if let Some(it) = find(UiId::CropStraighten) {
                let frac = ((ed.straighten_deg + 45.0) / 90.0) as f64;
                let hot = st.hot == Some(UiId::CropStraighten) || st.slider_drag == Some(UiId::CropStraighten);
                unsafe {
                    draw_slider(g, it.rect, frac, dpi, true, hot, true);
                    let deg_lbl = format!("{:+.0}°", ed.straighten_deg);
                    let lr = RECT { left: it.rect.right + px(4), top: it.rect.top, right: it.rect.right + px(50), bottom: it.rect.bottom };
                    draw_text(dc, &deg_lbl, lr, TEXT_DIM, f_small, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                }
            }
        }
        EditTab::Markup => {
            for (id, tool, glyph, label) in [
                (UiId::MarkupPen, MarkupTool::Pen, "\u{EE56}", t!("Перо", "Pen", ja: "ペン")),
                (UiId::MarkupHighlighter, MarkupTool::Highlighter, "\u{E7E6}", t!("Маркер", "Marker", ja: "蛍光ペン")),
                (UiId::MarkupEraser, MarkupTool::Eraser, "\u{E75C}", t!("Ластик", "Eraser", ja: "消しゴム")),
            ] {
                if let Some(it) = find(id) {
                    let active = ed.tool == tool;
                    unsafe {
                        if let Some(bg) = btn_bg(it, true, active, false) {
                            fill_round(g, it.rect, px(5) as f32, bg);
                        }
                        if active {
                            stroke_round(g, it.rect, px(5) as f32, 1.5, ACCENT);
                        }
                        let ir = RECT { left: it.rect.left + px(6), right: it.rect.left + px(24), ..it.rect };
                        let tr = RECT { left: it.rect.left + px(24), right: it.rect.right - px(4), ..it.rect };
                        draw_text(dc, glyph, ir, if active { 0x00FF_C24C } else { TEXT_MAIN }, f_ico_sm, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                        draw_text(dc, label, tr, TEXT_MAIN, f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    }
                }
            }

            // 10 color swatches
            for (i, &rgb) in PALETTE.iter().enumerate() {
                if let Some(it) = find(UiId::MarkupColor(i)) {
                    let sel = ed.color_idx == i;
                    let hot = st.hot == Some(UiId::MarkupColor(i));
                    let argb = 0xFF00_0000 | (rgb & 0x00FF_FFFF);
                    let r = it.rect;
                    let (cx, cy) = (((r.left + r.right) / 2) as f32, ((r.top + r.bottom) / 2) as f32);
                    let rad = px(if sel || hot { 9 } else { 8 }) as f32;
                    unsafe {
                        if sel {
                            let mut ring: *mut GpPen = null_mut();
                            if GdipCreatePen1(0xFFFF_FFFF, 2.0, UnitPixel, &mut ring) == 0 && !ring.is_null() {
                                GdipDrawEllipse(g, ring, cx - rad - 2.0, cy - rad - 2.0, (rad + 2.0) * 2.0, (rad + 2.0) * 2.0);
                                GdipDeletePen(ring);
                            }
                        }
                        let mut br: *mut GpSolidFill = null_mut();
                        if GdipCreateSolidFill(argb, &mut br) == 0 && !br.is_null() {
                            GdipFillEllipse(g, br as *mut GpBrush, cx - rad, cy - rad, rad * 2.0, rad * 2.0);
                            GdipDeleteBrush(br as *mut GpBrush);
                        }
                    }
                }
            }

            // Size slider + numeric readout
            if let Some(it) = find(UiId::MarkupSizeSlider) {
                let sz = ed.current_size();
                let frac = ((sz - 2.0) / 46.0) as f64;
                let hot = st.hot == Some(UiId::MarkupSizeSlider) || st.slider_drag == Some(UiId::MarkupSizeSlider);
                unsafe {
                    draw_slider(g, it.rect, frac, dpi, true, hot, false);
                    let lbl = format!("{}px", sz.round() as i32);
                    let lr = RECT { left: it.rect.right + px(4), top: it.rect.top, right: it.rect.right + px(40), bottom: it.rect.bottom };
                    draw_text(dc, &lbl, lr, TEXT_DIM, f_small, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                }
            }

            if let Some(it) = find(UiId::MarkupClear) {
                unsafe {
                    if let Some(bg) = btn_bg(it, true, false, false) {
                        fill_round(g, it.rect, px(5) as f32, bg);
                    }
                    draw_text(dc, t!("Очистить", "Clear", ja: "全消去"), it.rect, fg(it.enabled), f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_info_drawer(
    dc: HDC,
    g: *mut GpGraphics,
    a: &App,
    dr: RECT,
    items: &[HitItem],
    _st: ChromeState,
    dpi: i32,
    f_ui: HFONT,
    f_bold: HFONT,
    f_small: HFONT,
    f_ico_sm: HFONT,
    btn_bg: &impl Fn(HitItem, bool, bool, bool) -> Option<u32>,
) {
    let px = |v: i32| sc(v, dpi);
    let find = |id: UiId| items.iter().find(|it| it.id == id).copied();
    unsafe {
        fill_rect(g, dr.left, dr.top, dr.right, dr.bottom, DRAWER_BG);
        fill_rect(g, dr.left, dr.top, dr.left + 1, dr.bottom, BAR_LINE);

        let title_r = RECT { left: dr.left + px(16), top: dr.top + px(12), right: dr.right - px(40), bottom: dr.top + px(36) };
        draw_text(dc, t!("Сведения о файле", "File info", ja: "ファイル情報"), title_r, TEXT_MAIN, f_bold, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

        if let Some(it) = find(UiId::InfoClose) {
            if let Some(bg) = btn_bg(it, false, false, false) {
                fill_round(g, it.rect, px(5) as f32, bg);
            }
            draw_text(dc, "\u{E8BB}", it.rect, TEXT_MAIN, f_ico_sm, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }

        let mut y = dr.top + px(48);
        let pad = px(16);
        let mut row = |label: &str, val: &str| {
            if val.is_empty() || y + px(40) > dr.bottom - px(52) {
                return;
            }
            let lr = RECT { left: dr.left + pad, top: y, right: dr.right - pad, bottom: y + px(16) };
            let vr = RECT { left: dr.left + pad, top: y + px(17), right: dr.right - pad, bottom: y + px(37) };
            draw_text(dc, label, lr, TEXT_DIM, f_small, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            draw_text(dc, val, vr, TEXT_MAIN, f_ui, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            y += px(44);
        };

        if let Some(inf) = a.info.as_ref() {
            row(t!("Имя файла", "Filename", ja: "ファイル名"), &inf.name);
            if let Some(img) = a.img.as_ref() {
                let mp = (img.w as f64 * img.h as f64) / 1_000_000.0;
                row(t!("Размеры", "Dimensions", ja: "サイズ"), &format!("{} × {} px ({:.1} MP)", img.w, img.h, mp));
            }
            if inf.file_size > 0 {
                row(t!("Размер файла", "File size", ja: "ファイルサイズ"), &format!("{} ({})", info::format_bytes(inf.file_size), inf.format));
            }
            if !inf.modified.is_empty() {
                row(t!("Изменён", "Modified", ja: "更新日時"), &inf.modified);
            }
            if let Some(dt) = inf.date_taken.as_deref() {
                row(t!("Дата съёмки", "Date taken", ja: "撮影日時"), dt);
            }
            if let Some(cam) = inf.camera.as_deref() {
                row(t!("Камера", "Camera", ja: "カメラ"), cam);
            }
            let shot: Vec<&str> = [inf.f_number.as_deref(), inf.exposure.as_deref(), inf.iso.as_deref(), inf.focal_len.as_deref()]
                .into_iter()
                .flatten()
                .collect();
            if !shot.is_empty() {
                row(t!("Параметры съёмки", "Exposure", ja: "撮影情報"), &shot.join(" · "));
            }
            row(t!("Папка", "Folder", ja: "フォルダー"), &inf.folder);
        }

        for (id, label) in [
            (UiId::InfoCopyPath, t!("Копировать путь", "Copy path", ja: "パスをコピー")),
            (UiId::InfoReveal, t!("Открыть папку", "Open folder", ja: "場所を開く")),
        ] {
            if let Some(it) = find(id) {
                if let Some(bg) = btn_bg(it, true, false, false) {
                    fill_round(g, it.rect, px(5) as f32, bg);
                }
                draw_text(dc, label, it.rect, TEXT_MAIN, f_small, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            }
        }
    }
}

fn toolbar_tooltip(id: UiId) -> Option<&'static str> {
    Some(match id {
        UiId::Edit => t!("Изменить (Ctrl+E)", "Edit (Ctrl+E)", ja: "編集 (Ctrl+E)"),
        UiId::RotateCw => t!("Повернуть вправо (R)", "Rotate right (R)", ja: "右に回転 (R)"),
        UiId::Delete => t!("Удалить (Del)", "Delete (Del)", ja: "削除 (Del)"),
        UiId::Print => t!("Печать (Ctrl+P)", "Print (Ctrl+P)", ja: "印刷 (Ctrl+P)"),
        UiId::Copy | UiId::EditCopy => t!("Копировать (Ctrl+C)", "Copy (Ctrl+C)", ja: "コピー (Ctrl+C)"),
        UiId::MoreMenu => t!("Ещё", "See more", ja: "もっと見る"),
        UiId::InfoToggle => t!("Сведения о файле (I)", "File info (I)", ja: "ファイル情報 (I)"),
        UiId::FitToggle => t!("По окну / 100% (F)", "Fit / 100% (F)", ja: "画面に合わせる / 100% (F)"),
        UiId::ZoomOut => t!("Уменьшить (-)", "Zoom out (-)", ja: "縮小 (-)"),
        UiId::ZoomIn => t!("Увеличить (+)", "Zoom in (+)", ja: "拡大 (+)"),
        UiId::Fullscreen => t!("Во весь экран (F11)", "Full screen (F11)", ja: "全画面表示 (F11)"),
        UiId::EditUndo => t!("Отменить (Ctrl+Z)", "Undo (Ctrl+Z)", ja: "元に戻す (Ctrl+Z)"),
        UiId::EditRedo => t!("Повторить (Ctrl+Y)", "Redo (Ctrl+Y)", ja: "やり直し (Ctrl+Y)"),
        UiId::CropRotCcw => t!("Повернуть влево", "Rotate left 90°", ja: "左に90°回転"),
        UiId::CropRotCw => t!("Повернуть вправо", "Rotate right 90°", ja: "右に90°回転"),
        UiId::CropFlipH => t!("Отразить по горизонтали", "Flip horizontal", ja: "左右反転"),
        UiId::CropFlipV => t!("Отразить по вертикали", "Flip vertical", ja: "上下反転"),
        _ => return None,
    })
}

// ---------- Dark Fluent discard-confirmation modal dialog ----------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DiscardChoice {
    SaveCopy,
    Discard,
    Cancel,
}

#[derive(Clone, Copy)]
struct ConfirmState {
    dpi: i32,
    hot: Option<usize>,
    pressed: Option<usize>,
    choice: DiscardChoice,
    done: bool,
}

thread_local! {
    static CONFIRM: Cell<ConfirmState> = const {
        Cell::new(ConfirmState { dpi: 96, hot: None, pressed: None, choice: DiscardChoice::Cancel, done: true })
    };
}

fn confirm_btn_rects(cw: i32, ch: i32, dpi: i32) -> [RECT; 3] {
    let px = |v: i32| sc(v, dpi);
    let pad = px(20);
    let gap = px(10);
    let bh = px(34);
    let by = ch - px(18) - bh;
    let total_w = cw - pad * 2;
    let w0 = (total_w * 42 / 100).max(px(120));
    let rem = (total_w - w0 - gap * 2).max(px(120));
    let w1 = rem / 2;
    [
        RECT { left: pad, top: by, right: pad + w0, bottom: by + bh },
        RECT { left: pad + w0 + gap, top: by, right: pad + w0 + gap + w1, bottom: by + bh },
        RECT { left: pad + w0 + gap + w1 + gap, top: by, right: cw - pad, bottom: by + bh },
    ]
}

fn confirm_hit(cw: i32, ch: i32, dpi: i32, pt: (i32, i32)) -> Option<usize> {
    confirm_btn_rects(cw, ch, dpi)
        .iter()
        .position(|r| pt.0 >= r.left && pt.0 < r.right && pt.1 >= r.top && pt.1 < r.bottom)
}

unsafe extern "system" fn confirm_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    const WM_MOUSELEAVE: u32 = 0x02A3;
    unsafe {
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut rc);
        let (cw, ch) = (rc.right, rc.bottom);
        let st = CONFIRM.get();
        match msg {
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let dc = BeginPaint(hwnd, &mut ps);
                let mem = CreateCompatibleDC(dc);
                let bmp = CreateCompatibleBitmap(dc, cw.max(1), ch.max(1));
                let old_bmp = SelectObject(mem, bmp as _);
                let mut g: *mut GpGraphics = null_mut();
                if GdipCreateFromHDC(mem, &mut g) == 0 && !g.is_null() {
                    GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
                    let dpi = st.dpi;
                    let px = |v: i32| sc(v, dpi);
                    let foot_h = px(70);
                    // Main card body + subtle darker footer + border
                    fill_rect(g, 0, 0, cw, ch - foot_h, 0xFF26_262A);
                    fill_rect(g, 0, ch - foot_h, cw, ch, 0xFF1E_1E22);
                    fill_rect(g, 0, ch - foot_h, cw, ch - foot_h + 1, 0xFF34_343A);
                    stroke_round(g, RECT { left: 0, top: 0, right: cw - 1, bottom: ch - 1 }, px(8) as f32, 1.0, 0xFF42_424A);

                    let f_title = CreateFontW(-px(18), 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 5, 0, wide(sans_face()).as_ptr());
                    let f_body = CreateFontW(-px(13), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide(sans_face()).as_ptr());
                    let f_btn = CreateFontW(-px(13), 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 5, 0, wide(sans_face()).as_ptr());

                    let pad = px(24);
                    let title_r = RECT { left: pad, top: px(22), right: cw - pad, bottom: px(50) };
                    let body_r = RECT { left: pad, top: px(56), right: cw - pad, bottom: ch - foot_h - px(10) };
                    draw_text(mem, t!("Сохранить изменения?", "Save your changes?", ja: "変更を保存しますか？"), title_r, TEXT_MAIN, f_title, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                    draw_text(
                        mem,
                        t!(
                            "У вас есть несохранённые правки. Сохранить копию или закрыть без сохранения?",
                            "You have unsaved edits. Save a copy before leaving, or discard your changes?",
                            ja: "保存されていない編集内容があります。コピーとして保存するか、変更を破棄して終了しますか？"
                        ),
                        body_r,
                        TEXT_DIM,
                        f_body,
                        DT_LEFT | DT_WORDBREAK,
                    );

                    let labels = [
                        t!("Сохранить копию", "Save a copy", ja: "コピーを保存"),
                        t!("Не сохранять", "Discard", ja: "破棄する"),
                        t!("Отмена", "Cancel", ja: "キャンセル"),
                    ];
                    let rects = confirm_btn_rects(cw, ch, dpi);
                    for (i, (&r, &lbl)) in rects.iter().zip(&labels).enumerate() {
                        let hot = st.hot == Some(i);
                        let pr = st.pressed == Some(i);
                        let bg = match i {
                            0 => if pr { 0xFF00_64B4 } else if hot { ACCENT_BTN_HOVER } else { ACCENT_BTN },
                            1 => if pr { 0xFF8C_2323 } else if hot { 0xFF4A_282A } else { BTN_IDLE },
                            _ => if pr { BTN_PRESS } else if hot { BTN_HOVER } else { BTN_IDLE },
                        };
                        fill_round(g, r, px(5) as f32, bg);
                        if i != 0 {
                            stroke_round(g, r, px(5) as f32, 1.0, if i == 1 && hot { 0xAAFF_6B6B } else { 0xFF42_424A });
                        }
                        let col = if i == 0 { 0x00FF_FFFF } else if i == 1 && hot { 0x00A8_A8FF } else { TEXT_MAIN };
                        draw_text(mem, lbl, r, col, if i == 0 { f_btn } else { f_body }, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    }

                    DeleteObject(f_title as _);
                    DeleteObject(f_body as _);
                    DeleteObject(f_btn as _);
                    GdipDeleteGraphics(g);
                }
                BitBlt(dc, 0, 0, cw, ch, mem, 0, 0, SRCCOPY);
                SelectObject(mem, old_bmp);
                DeleteObject(bmp as _);
                DeleteDC(mem);
                EndPaint(hwnd, &ps);
                0
            }
            WM_MOUSEMOVE => {
                let pt = ((lp & 0xFFFF) as i16 as i32, (lp >> 16) as i16 as i32);
                let h = confirm_hit(cw, ch, st.dpi, pt);
                if h != st.hot {
                    CONFIRM.set(ConfirmState { hot: h, ..st });
                    InvalidateRect(hwnd, null(), 0);
                }
                let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                TrackMouseEvent(&mut tme);
                0
            }
            WM_MOUSELEAVE => {
                if st.hot.is_some() {
                    CONFIRM.set(ConfirmState { hot: None, ..st });
                    InvalidateRect(hwnd, null(), 0);
                }
                0
            }
            WM_SETCURSOR if (lp & 0xFFFF) as u32 == HTCLIENT => {
                SetCursor(LoadCursorW(null_mut(), if st.hot.is_some() { IDC_HAND } else { IDC_ARROW }));
                1
            }
            WM_LBUTTONDOWN => {
                let pt = ((lp & 0xFFFF) as i16 as i32, (lp >> 16) as i16 as i32);
                if let Some(i) = confirm_hit(cw, ch, st.dpi, pt) {
                    SetCapture(hwnd);
                    CONFIRM.set(ConfirmState { hot: Some(i), pressed: Some(i), ..st });
                    InvalidateRect(hwnd, null(), 0);
                }
                0
            }
            WM_LBUTTONUP | WM_CAPTURECHANGED => {
                let is_up = msg == WM_LBUTTONUP;
                let pt = ((lp & 0xFFFF) as i16 as i32, (lp >> 16) as i16 as i32);
                let pressed = st.pressed;
                CONFIRM.set(ConfirmState { pressed: None, ..st });
                if is_up {
                    ReleaseCapture();
                }
                if is_up && let Some(i) = pressed && confirm_hit(cw, ch, st.dpi, pt) == Some(i) {
                    let choice = match i {
                        0 => DiscardChoice::SaveCopy,
                        1 => DiscardChoice::Discard,
                        _ => DiscardChoice::Cancel,
                    };
                    CONFIRM.set(ConfirmState { choice, done: true, pressed: None, ..st });
                    DestroyWindow(hwnd);
                } else {
                    InvalidateRect(hwnd, null(), 0);
                }
                0
            }
            WM_KEYDOWN => {
                match wp as u16 {
                    VK_ESCAPE => {
                        CONFIRM.set(ConfirmState { choice: DiscardChoice::Cancel, done: true, ..st });
                        DestroyWindow(hwnd);
                    }
                    VK_RETURN => {
                        CONFIRM.set(ConfirmState { choice: DiscardChoice::SaveCopy, done: true, ..st });
                        DestroyWindow(hwnd);
                    }
                    _ => {}
                }
                0
            }
            WM_CLOSE => {
                CONFIRM.set(ConfirmState { choice: DiscardChoice::Cancel, done: true, ..st });
                DestroyWindow(hwnd);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

/// Shows a Windows 11 dark Fluent modal confirmation dialog centered over `owner` when closing with unsaved edits.
pub(crate) fn confirm_discard_dialog(owner: HWND, dpi: i32) -> DiscardChoice {
    let dpi = dpi.max(96);
    let px = |v: i32| sc(v, dpi);
    unsafe {
        let inst = GetModuleHandleW(null());
        let cls = wide("WinRustPhotoConfirmDlg");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(confirm_proc),
            hInstance: inst,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: cls.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);

        let (dw, dh) = (px(430), px(188));
        let mut orc: RECT = std::mem::zeroed();
        GetWindowRect(owner, &mut orc);
        let x = orc.left + ((orc.right - orc.left) - dw) / 2;
        let y = orc.top + ((orc.bottom - orc.top) - dh) / 2;

        CONFIRM.set(ConfirmState { dpi, hot: None, pressed: None, choice: DiscardChoice::Cancel, done: false });
        let dlg = CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            cls.as_ptr(),
            wide("").as_ptr(),
            WS_POPUP | WS_VISIBLE,
            x,
            y,
            dw,
            dh,
            owner,
            null_mut(),
            inst,
            null(),
        );
        if dlg.is_null() {
            return DiscardChoice::Cancel;
        }
        let dark: i32 = 1;
        let round_pref = DWMWCP_ROUND as u32;
        DwmSetWindowAttribute(dlg, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, (&raw const dark).cast(), size_of::<i32>() as u32);
        DwmSetWindowAttribute(dlg, DWMWA_WINDOW_CORNER_PREFERENCE as u32, (&raw const round_pref).cast(), size_of::<u32>() as u32);

        EnableWindow(owner, 0);
        SetFocus(dlg);
        let mut m: MSG = std::mem::zeroed();
        while !CONFIRM.get().done && GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        EnableWindow(owner, 1);
        SetForegroundWindow(owner);
        CONFIRM.get().choice
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_slider_round_trips_smoothly() {
        for fit in [0.25_f64, 0.66, 1.0] {
            for z in [fit, 0.5_f64, 1.0, 2.0, 4.0, 8.0] {
                let z = z.max(fit.min(0.1));
                let t = zoom_to_slider(z, fit);
                let back = slider_to_zoom(t, fit);
                assert!((back - z).abs() / z < 1e-6, "roundtrip failed for z={z}, fit={fit}: got {back}");
            }
        }
    }

    #[test]
    fn viewport_excludes_bars_in_windowed_mode_and_is_fullbleed_in_fullscreen() {
        let vp = viewport_rect(1280, 800, 96, false, false, false);
        assert_eq!((vp.left, vp.top, vp.right, vp.bottom), (0, TOP_VIEW_DIP, 1280, 800 - BOT_VIEW_DIP));

        let vp_info = viewport_rect(1280, 800, 96, false, false, true);
        assert_eq!(vp_info.right, 1280 - INFO_W_DIP);

        let vp_fs = viewport_rect(1920, 1080, 96, false, true, true);
        assert_eq!((vp_fs.left, vp_fs.top, vp_fs.right, vp_fs.bottom), (0, 0, 1920, 1080));
    }

    #[test]
    fn caption_hit_test_allows_dragging_center_title_but_not_buttons() {
        let a = App { dpi: 96, ..Default::default() };
        assert!(is_caption_point(&a, 1280, 800, false, (640, 20)));
        assert!(!is_caption_point(&a, 1280, 800, false, (20, 20)), "Edit button must not be caption");
        assert!(!is_caption_point(&a, 1280, 800, false, (1270, 20)), "Close button must not be caption");
        assert!(!is_caption_point(&a, 1280, 800, false, (640, 200)), "Canvas must not be caption");
        assert!(!is_caption_point(&a, 1280, 800, true, (640, 20)), "Fullscreen has no caption");
    }
}
