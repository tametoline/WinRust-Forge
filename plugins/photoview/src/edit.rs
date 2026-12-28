//! Edit Mode engine matching Windows 11 Photos:
//! - Crop & Rotate (Free, Original, Square 1:1, 16:9, 16:10, 7:5, 5:4, 4:3, 3:2 + Landscape/Portrait swap,
//!   90° CW/CCW rotation, Horizontal/Vertical flip, fine Straighten -45°..+45°, 8 draggable handles + interior move)
//! - Markup (Pen, semi-transparent Highlighter, Stroke Eraser, 10-color palette, adjustable stroke size, smooth GDI+ curves)
//! - Unified Undo/Redo stack (`Ctrl+Z` / `Ctrl+Y`)
//! - Full-resolution export (`render_final`) shared by Copy to Clipboard (`Ctrl+C`), Save Copy (`Ctrl+S`), and Overwrite Save.
use crate::decode;
use std::{
    ptr::null_mut,
    sync::Arc,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{
        Gdi::*,
        GdiPlus::*,
    },
};
use winrust_common::t;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EditTab {
    Crop,
    Markup,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AspectRatio {
    Free,
    Original,
    Square,
    R16x9,
    R16x10,
    R7x5,
    R5x4,
    R4x3,
    R3x2,
}

pub(crate) const ALL_ASPECTS: [AspectRatio; 9] = [
    AspectRatio::Free,
    AspectRatio::Original,
    AspectRatio::Square,
    AspectRatio::R16x9,
    AspectRatio::R16x10,
    AspectRatio::R7x5,
    AspectRatio::R5x4,
    AspectRatio::R4x3,
    AspectRatio::R3x2,
];

impl AspectRatio {
    pub(crate) fn label(self, portrait: bool) -> &'static str {
        match self {
            Self::Free => t!("Свободно", "Free", ja: "自由"),
            Self::Original => t!("Исходное", "Original", ja: "オリジナル"),
            Self::Square => t!("Квадрат", "Square", ja: "正方形"),
            Self::R16x9 => if portrait { "9:16" } else { "16:9" },
            Self::R16x10 => if portrait { "10:16" } else { "16:10" },
            Self::R7x5 => if portrait { "5:7" } else { "7:5" },
            Self::R5x4 => if portrait { "4:5" } else { "5:4" },
            Self::R4x3 => if portrait { "3:4" } else { "4:3" },
            Self::R3x2 => if portrait { "2:3" } else { "3:2" },
        }
    }

    pub(crate) fn supports_orientation(self) -> bool {
        !matches!(self, Self::Free | Self::Original | Self::Square)
    }

    /// Target width/height ratio in pixel space (`None` for Free).
    pub(crate) fn ratio(self, img_w: f64, img_h: f64, portrait: bool) -> Option<f64> {
        let base = match self {
            Self::Free => return None,
            Self::Original => return (img_h > 0.0).then_some(img_w / img_h),
            Self::Square => return Some(1.0),
            Self::R16x9 => 16.0 / 9.0,
            Self::R16x10 => 16.0 / 10.0,
            Self::R7x5 => 7.0 / 5.0,
            Self::R5x4 => 5.0 / 4.0,
            Self::R4x3 => 4.0 / 3.0,
            Self::R3x2 => 3.0 / 2.0,
        };
        Some(if portrait { 1.0 / base } else { base })
    }
}

/// Normalized crop rectangle in `0.0..=1.0` over the transformed working image.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct CropRect {
    pub(crate) l: f64,
    pub(crate) t: f64,
    pub(crate) r: f64,
    pub(crate) b: f64,
}

impl Default for CropRect {
    fn default() -> Self {
        Self::FULL
    }
}

impl CropRect {
    pub(crate) const FULL: Self = Self { l: 0.0, t: 0.0, r: 1.0, b: 1.0 };

    pub(crate) fn is_full(self) -> bool {
        self.l <= 1e-4 && self.t <= 1e-4 && self.r >= 1.0 - 1e-4 && self.b >= 1.0 - 1e-4
    }

    pub(crate) fn pixel_rect(self, img_w: i32, img_h: i32) -> (i32, i32, i32, i32) {
        let w = img_w.max(1);
        let h = img_h.max(1);
        let x0 = (self.l * w as f64).round().clamp(0.0, (w - 1) as f64) as i32;
        let y0 = (self.t * h as f64).round().clamp(0.0, (h - 1) as f64) as i32;
        let x1 = (self.r * w as f64).round().clamp((x0 + 1) as f64, w as f64) as i32;
        let y1 = (self.b * h as f64).round().clamp((y0 + 1) as f64, h as f64) as i32;
        (x0, y0, (x1 - x0).max(1), (y1 - y0).max(1))
    }

    /// Adjusts `self` to a new aspect ratio `ratio` (`pw / ph`) while keeping roughly the same visual size (area)
    /// and center point. Only expands to full-image fit when `self` is already the full uncropped image.
    pub(crate) fn with_aspect_preserving_size(self, img_w: f64, img_h: f64, ratio: f64) -> Self {
        if img_w <= 0.0 || img_h <= 0.0 || ratio <= 0.0 {
            return Self::FULL;
        }
        let center = ((self.l + self.r) * 0.5, (self.t + self.b) * 0.5);
        if self.is_full() {
            return Self::fit_aspect(img_w, img_h, ratio, center);
        }
        let cur_w = ((self.r - self.l) * img_w).max(16.0);
        let cur_h = ((self.b - self.t) * img_h).max(16.0);
        let area = cur_w * cur_h;
        let mut new_w = (area * ratio).sqrt();
        let mut new_h = (area / ratio).sqrt();
        // Clamp proportionally inside image bounds while preserving the exact ratio.
        let scale_down = (img_w / new_w).min(img_h / new_h).min(1.0);
        new_w *= scale_down;
        new_h *= scale_down;
        // Enforce minimum 16px on the shorter side where image size allows.
        let min_side = 16.0_f64.min(img_w).min(img_h);
        if new_w < min_side || new_h < min_side {
            let scale_up = (min_side / new_w).max(min_side / new_h);
            let max_up = (img_w / new_w).min(img_h / new_h);
            let s = scale_up.min(max_up);
            new_w *= s;
            new_h *= s;
        }
        let nw = (new_w / img_w).clamp(0.0, 1.0);
        let nh = (new_h / img_h).clamp(0.0, 1.0);
        let cx = center.0.clamp(nw * 0.5, 1.0 - nw * 0.5);
        let cy = center.1.clamp(nh * 0.5, 1.0 - nh * 0.5);
        Self { l: cx - nw * 0.5, t: cy - nh * 0.5, r: cx + nw * 0.5, b: cy + nh * 0.5 }
    }

    /// Fits the largest rectangle of target aspect ratio `ratio` (`pw / ph`) centered at `(cx, cy)` inside `[0, 1]^2`.
    pub(crate) fn fit_aspect(img_w: f64, img_h: f64, ratio: f64, center: (f64, f64)) -> Self {
        if img_w <= 0.0 || img_h <= 0.0 || ratio <= 0.0 {
            return Self::FULL;
        }
        // In normalized coordinates, nw / nh = ratio * (img_h / img_w).
        let norm_r = ratio * img_h / img_w;
        let (nw, nh) = if norm_r >= 1.0 {
            (1.0, (1.0 / norm_r).min(1.0))
        } else {
            (norm_r.min(1.0), 1.0)
        };
        let cx = center.0.clamp(nw * 0.5, 1.0 - nw * 0.5);
        let cy = center.1.clamp(nh * 0.5, 1.0 - nh * 0.5);
        Self { l: cx - nw * 0.5, t: cy - nh * 0.5, r: cx + nw * 0.5, b: cy + nh * 0.5 }
    }

    /// Transforms normalized crop box under 90° CW (`cw=true`) or CCW rotation.
    pub(crate) fn rotated90(self, cw: bool) -> Self {
        if cw {
            Self { l: 1.0 - self.b, t: self.l, r: 1.0 - self.t, b: self.r }
        } else {
            Self { l: self.t, t: 1.0 - self.r, r: self.b, b: 1.0 - self.l }
        }
    }

    pub(crate) fn flipped_h(self) -> Self {
        Self { l: 1.0 - self.r, r: 1.0 - self.l, ..self }
    }

    pub(crate) fn flipped_v(self) -> Self {
        Self { t: 1.0 - self.b, b: 1.0 - self.t, ..self }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CropHandle {
    NW,
    N,
    NE,
    E,
    SE,
    S,
    SW,
    W,
    Move,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum MarkupTool {
    Pen,
    Highlighter,
    Eraser,
}

/// 10-color markup swatch palette (0x00RRGGBB).
pub(crate) const PALETTE: [u32; 10] = [
    0xE81123, // Red
    0xFF8C00, // Orange
    0xFFF100, // Yellow
    0x10B040, // Green
    0x00B7C3, // Cyan
    0x0078D4, // Blue
    0x9B4FDE, // Purple
    0xE3008C, // Pink
    0xFFFFFF, // White
    0x101010, // Black
];

#[derive(Clone, Debug)]
pub(crate) struct Stroke {
    pub(crate) tool: MarkupTool,
    pub(crate) rgb: u32,
    /// Stroke thickness as fraction of `min(img_w, img_h)` so strokes look identical across photo resolutions.
    pub(crate) width_frac: f32,
    /// Points in normalized `(0..=1, 0..=1)` coordinates of the transformed working image.
    pub(crate) pts: Vec<(f32, f32)>,
}

impl Stroke {
    fn alpha(&self) -> u8 {
        match self.tool {
            MarkupTool::Highlighter => 115,
            _ => 255,
        }
    }

    fn rotated90(&mut self, cw: bool) {
        for p in &mut self.pts {
            *p = if cw { (1.0 - p.1, p.0) } else { (p.1, 1.0 - p.0) };
        }
    }

    fn flipped_h(&mut self) {
        for p in &mut self.pts {
            p.0 = 1.0 - p.0;
        }
    }

    fn flipped_v(&mut self) {
        for p in &mut self.pts {
            p.1 = 1.0 - p.1;
        }
    }
}

#[derive(Clone)]
struct Snapshot {
    rot90: u8,
    flip_h: bool,
    flip_v: bool,
    straighten_deg: f32,
    crop: CropRect,
    aspect: AspectRatio,
    portrait: bool,
    strokes: Vec<Stroke>,
}

const MAX_UNDO: usize = 50;

pub(crate) struct EditState {
    pub(crate) source: Arc<decode::Img>,
    pub(crate) working: Arc<decode::Img>,
    pub(crate) tab: EditTab,
    pub(crate) rot90: u8,
    pub(crate) flip_h: bool,
    pub(crate) flip_v: bool,
    pub(crate) straighten_deg: f32,
    pub(crate) crop: CropRect,
    pub(crate) aspect: AspectRatio,
    pub(crate) portrait: bool,
    pub(crate) strokes: Vec<Stroke>,
    pub(crate) tool: MarkupTool,
    pub(crate) color_idx: usize,
    /// User-selected brush size slider value `1..=48`.
    pub(crate) pen_size: f32,
    pub(crate) highlighter_size: f32,
    /// Active drag state for Crop or Markup.
    pub(crate) crop_drag: Option<(CropHandle, (f64, f64), CropRect)>,
    pub(crate) drawing: bool,
    pub(crate) erasing: bool,
    pub(crate) erase_pushed_undo: bool,
    pub(crate) straighten_dragging: bool,
    undo_stack: Vec<Snapshot>,
    redo_stack: Vec<Snapshot>,
}

impl EditState {
    pub(crate) fn new(source: Arc<decode::Img>) -> Self {
        let working = Arc::clone(&source);
        Self {
            source,
            working,
            tab: EditTab::Crop,
            rot90: 0,
            flip_h: false,
            flip_v: false,
            straighten_deg: 0.0,
            crop: CropRect::FULL,
            aspect: AspectRatio::Free,
            portrait: false,
            strokes: Vec::new(),
            tool: MarkupTool::Pen,
            color_idx: 0, // Red by default (classic Windows Photos markup default!)
            pen_size: 8.0,
            highlighter_size: 24.0,
            crop_drag: None,
            drawing: false,
            erasing: false,
            erase_pushed_undo: false,
            straighten_dragging: false,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.rot90 != 0
            || self.flip_h
            || self.flip_v
            || self.straighten_deg.abs() > 0.05
            || !self.crop.is_full()
            || !self.strokes.is_empty()
    }

    pub(crate) fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub(crate) fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub(crate) fn current_size(&self) -> f32 {
        match self.tool {
            MarkupTool::Highlighter => self.highlighter_size,
            _ => self.pen_size,
        }
    }

    pub(crate) fn set_current_size(&mut self, sz: f32) {
        let sz = sz.clamp(2.0, 48.0);
        match self.tool {
            MarkupTool::Highlighter => self.highlighter_size = sz,
            _ => self.pen_size = sz,
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            rot90: self.rot90,
            flip_h: self.flip_h,
            flip_v: self.flip_v,
            straighten_deg: self.straighten_deg,
            crop: self.crop,
            aspect: self.aspect,
            portrait: self.portrait,
            strokes: self.strokes.clone(),
        }
    }

    pub(crate) fn push_undo(&mut self) {
        let snap = self.snapshot();
        if self.undo_stack.len() >= MAX_UNDO {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(snap);
        self.redo_stack.clear();
    }

    fn apply_snapshot(&mut self, s: Snapshot) {
        let geom_changed = self.rot90 != s.rot90
            || self.flip_h != s.flip_h
            || self.flip_v != s.flip_v
            || (self.straighten_deg - s.straighten_deg).abs() > 0.01;
        self.rot90 = s.rot90;
        self.flip_h = s.flip_h;
        self.flip_v = s.flip_v;
        self.straighten_deg = s.straighten_deg;
        self.crop = s.crop;
        self.aspect = s.aspect;
        self.portrait = s.portrait;
        self.strokes = s.strokes;
        if geom_changed {
            self.rebuild_working();
        }
    }

    pub(crate) fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop() else { return false };
        let cur = self.snapshot();
        self.redo_stack.push(cur);
        self.apply_snapshot(prev);
        true
    }

    pub(crate) fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else { return false };
        let cur = self.snapshot();
        self.undo_stack.push(cur);
        self.apply_snapshot(next);
        true
    }

    pub(crate) fn reset_all(&mut self) {
        if !self.is_dirty() {
            return;
        }
        self.push_undo();
        let geom_changed = self.rot90 != 0 || self.flip_h || self.flip_v || self.straighten_deg.abs() > 0.01;
        self.rot90 = 0;
        self.flip_h = false;
        self.flip_v = false;
        self.straighten_deg = 0.0;
        self.crop = CropRect::FULL;
        self.aspect = AspectRatio::Free;
        self.portrait = false;
        self.strokes.clear();
        if geom_changed {
            self.working = Arc::clone(&self.source);
        }
    }

    pub(crate) fn rotate90(&mut self, cw: bool) {
        self.push_undo();
        self.rot90 = (self.rot90 + if cw { 1 } else { 3 }) % 4;
        std::mem::swap(&mut self.flip_h, &mut self.flip_v);
        self.crop = self.crop.rotated90(cw);
        for st in &mut self.strokes {
            st.rotated90(cw);
        }
        if self.aspect.supports_orientation() {
            self.portrait = !self.portrait;
        }
        if self.straighten_deg.abs() > 0.05 {
            self.rebuild_working();
        } else {
            self.working = Arc::new(decode::turned(&self.working, cw));
        }
    }

    pub(crate) fn flip_horizontal(&mut self) {
        self.push_undo();
        self.flip_h = !self.flip_h;
        self.straighten_deg = -self.straighten_deg;
        self.crop = self.crop.flipped_h();
        for st in &mut self.strokes {
            st.flipped_h();
        }
        if self.straighten_deg.abs() > 0.05 {
            self.rebuild_working();
        } else {
            self.working = Arc::new(flip_img_h(&self.working));
        }
    }

    pub(crate) fn flip_vertical(&mut self) {
        self.push_undo();
        self.flip_v = !self.flip_v;
        self.straighten_deg = -self.straighten_deg;
        self.crop = self.crop.flipped_v();
        for st in &mut self.strokes {
            st.flipped_v();
        }
        if self.straighten_deg.abs() > 0.05 {
            self.rebuild_working();
        } else {
            self.working = Arc::new(flip_img_v(&self.working));
        }
    }

    pub(crate) fn set_straighten(&mut self, deg: f32) {
        let deg = deg.clamp(-45.0, 45.0);
        if (self.straighten_deg - deg).abs() < 0.05 {
            return;
        }
        self.straighten_deg = if deg.abs() < 0.4 { 0.0 } else { deg };
        self.rebuild_working();
        // Auto-inscribe crop inside rotated image when straight-rotating so no dark corners intrude.
        let inscribed = inscribed_rect_for_angle(self.working.w as f64, self.working.h as f64, self.straighten_deg as f64);
        if let Some(r) = self.aspect.ratio(self.working.w as f64, self.working.h as f64, self.portrait) {
            self.crop = fit_aspect_inside(inscribed, self.working.w as f64, self.working.h as f64, r);
        } else {
            self.crop = inscribed;
        }
    }

    pub(crate) fn set_aspect(&mut self, aspect: AspectRatio) {
        if self.aspect == aspect {
            return;
        }
        self.push_undo();
        self.aspect = aspect;
        if let Some(r) = self.aspect.ratio(self.working.w as f64, self.working.h as f64, self.portrait) {
            self.crop = self.crop.with_aspect_preserving_size(self.working.w as f64, self.working.h as f64, r);
        }
    }

    pub(crate) fn toggle_orientation(&mut self) {
        if !self.aspect.supports_orientation() {
            return;
        }
        self.push_undo();
        self.portrait = !self.portrait;
        if let Some(r) = self.aspect.ratio(self.working.w as f64, self.working.h as f64, self.portrait) {
            self.crop = self.crop.with_aspect_preserving_size(self.working.w as f64, self.working.h as f64, r);
        }
    }

    /// Rebuilds `working` from `source` using `rot90`, `flip_h`, `flip_v`, and `straighten_deg`.
    pub(crate) fn rebuild_working(&mut self) {
        let mut cur = decode::Img { w: self.source.w, h: self.source.h, bgra: self.source.bgra.clone() };
        for _ in 0..self.rot90 {
            cur = decode::turned(&cur, true);
        }
        if self.flip_h {
            cur = flip_img_h(&cur);
        }
        if self.flip_v {
            cur = flip_img_v(&cur);
        }
        if self.straighten_deg.abs() > 0.05 {
            cur = rotate_bilinear(&cur, self.straighten_deg as f64);
        }
        self.working = Arc::new(cur);
    }

    /// Computes crop drag update in normalized image space `(u, v)`.
    pub(crate) fn update_crop_drag(&mut self, u: f64, v: f64) {
        let Some((handle, start_pt, start_rect)) = self.crop_drag else { return };
        let ratio = self.aspect.ratio(self.working.w as f64, self.working.h as f64, self.portrait);
        self.crop = apply_crop_drag(
            start_rect,
            handle,
            start_pt,
            (u, v),
            self.working.w as f64,
            self.working.h as f64,
            ratio,
        );
    }

    /// Starts a markup stroke or erase gesture at normalized image coordinates `(u, v)`.
    pub(crate) fn begin_markup(&mut self, u: f64, v: f64) {
        if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
            return;
        }
        if self.tool == MarkupTool::Eraser {
            self.erasing = true;
            self.erase_pushed_undo = false;
            self.erase_at(u as f32, v as f32);
            return;
        }
        self.push_undo();
        self.drawing = true;
        let width_frac = self.current_size() / 720.0;
        let rgb = PALETTE[self.color_idx.min(PALETTE.len() - 1)];
        self.strokes.push(Stroke {
            tool: self.tool,
            rgb,
            width_frac,
            pts: vec![(u as f32, v as f32)],
        });
    }

    pub(crate) fn move_markup(&mut self, u: f64, v: f64) {
        let (ux, vy) = (u.clamp(0.0, 1.0) as f32, v.clamp(0.0, 1.0) as f32);
        if self.erasing {
            self.erase_at(ux, vy);
            return;
        }
        if !self.drawing {
            return;
        }
        if let Some(st) = self.strokes.last_mut() {
            if let Some(&(px, py)) = st.pts.last() {
                let dx = ux - px;
                let dy = vy - py;
                if dx * dx + dy * dy < 1e-6 {
                    return;
                }
            }
            st.pts.push((ux, vy));
        }
    }

    pub(crate) fn end_markup(&mut self) {
        self.drawing = false;
        self.erasing = false;
        self.erase_pushed_undo = false;
    }

    pub(crate) fn clear_markup(&mut self) {
        if self.strokes.is_empty() {
            return;
        }
        self.push_undo();
        self.strokes.clear();
    }

    /// Removes any stroke intersecting `(ux, vy)` in normalized image coordinates.
    fn erase_at(&mut self, ux: f32, vy: f32) {
        let (w, h) = (self.working.w.max(1) as f32, self.working.h.max(1) as f32);
        let min_dim = w.min(h);
        let hit_idx = self.strokes.iter().rposition(|st| {
            let rad = (st.width_frac * min_dim * 0.65).max(min_dim * 0.015);
            let rad2 = rad * rad;
            let px = ux * w;
            let py = vy * h;
            if st.pts.len() == 1 {
                let (ax, ay) = (st.pts[0].0 * w, st.pts[0].1 * h);
                return (px - ax) * (px - ax) + (py - ay) * (py - ay) <= rad2;
            }
            st.pts.windows(2).any(|seg| {
                dist_sq_point_segment(px, py, seg[0].0 * w, seg[0].1 * h, seg[1].0 * w, seg[1].1 * h) <= rad2
            })
        });
        if let Some(idx) = hit_idx {
            if !self.erase_pushed_undo {
                self.push_undo();
                self.erase_pushed_undo = true;
            }
            self.strokes.remove(idx);
        }
    }

    /// Renders the final edited image at full resolution (transforms + markup strokes + exact pixel crop).
    pub(crate) fn render_final(&self) -> decode::Img {
        let mut full = decode::Img {
            w: self.working.w,
            h: self.working.h,
            bgra: self.working.bgra.clone(),
        };
        if !self.strokes.is_empty() {
            rasterize_strokes_onto_img(&mut full, &self.strokes);
        }
        let (cx, cy, cw, ch) = self.crop.pixel_rect(full.w, full.h);
        if cx == 0 && cy == 0 && cw == full.w && ch == full.h {
            return full;
        }
        let mut cropped = Vec::new();
        decode::crop_bgra(&full.bgra, full.w, cx, cy, cw, ch, &mut cropped);
        decode::Img { w: cw, h: ch, bgra: cropped }
    }
}

/// Pure crop-drag math (unit tested) keeping the box inside `[0, 1]^2` and respecting optional aspect ratio `pw/ph`.
pub(crate) fn apply_crop_drag(
    start: CropRect,
    handle: CropHandle,
    start_pt: (f64, f64),
    cur_pt: (f64, f64),
    img_w: f64,
    img_h: f64,
    aspect_ratio: Option<f64>,
) -> CropRect {
    let min_w = (16.0 / img_w.max(16.0)).min(0.25);
    let min_h = (16.0 / img_h.max(16.0)).min(0.25);
    let dx = cur_pt.0 - start_pt.0;
    let dy = cur_pt.1 - start_pt.1;

    if handle == CropHandle::Move {
        let w = start.r - start.l;
        let h = start.b - start.t;
        let l = (start.l + dx).clamp(0.0, (1.0 - w).max(0.0));
        let t = (start.t + dy).clamp(0.0, (1.0 - h).max(0.0));
        return CropRect { l, t, r: l + w, b: t + h };
    }

    let Some(ratio) = aspect_ratio else {
        // Free crop: move only the dragged edges independently.
        let mut c = start;
        match handle {
            CropHandle::NW => { c.l = (start.l + dx).clamp(0.0, start.r - min_w); c.t = (start.t + dy).clamp(0.0, start.b - min_h); }
            CropHandle::NE => { c.r = (start.r + dx).clamp(start.l + min_w, 1.0); c.t = (start.t + dy).clamp(0.0, start.b - min_h); }
            CropHandle::SW => { c.l = (start.l + dx).clamp(0.0, start.r - min_w); c.b = (start.b + dy).clamp(start.t + min_h, 1.0); }
            CropHandle::SE => { c.r = (start.r + dx).clamp(start.l + min_w, 1.0); c.b = (start.b + dy).clamp(start.t + min_h, 1.0); }
            CropHandle::N => { c.t = (start.t + dy).clamp(0.0, start.b - min_h); }
            CropHandle::S => { c.b = (start.b + dy).clamp(start.t + min_h, 1.0); }
            CropHandle::W => { c.l = (start.l + dx).clamp(0.0, start.r - min_w); }
            CropHandle::E => { c.r = (start.r + dx).clamp(start.l + min_w, 1.0); }
            CropHandle::Move => {}
        }
        return c;
    };

    // Aspect-locked crop: `norm_r = nw / nh` in normalized coordinates.
    let norm_r = ratio * img_h / img_w.max(1.0);
    let min_h_eff = min_h.max(min_w / norm_r);
    match handle {
        CropHandle::NW | CropHandle::NE | CropHandle::SW | CropHandle::SE => {
            // Anchor opposite corner.
            let (ax, ay) = match handle {
                CropHandle::NW => (start.r, start.b),
                CropHandle::NE => (start.l, start.b),
                CropHandle::SW => (start.r, start.t),
                CropHandle::SE => (start.l, start.t),
                _ => unreachable!(),
            };
            let max_w = if matches!(handle, CropHandle::NW | CropHandle::SW) { ax } else { 1.0 - ax };
            let max_h = if matches!(handle, CropHandle::NW | CropHandle::NE) { ay } else { 1.0 - ay };
            let raw_w = match handle {
                CropHandle::NW | CropHandle::SW => (ax - (start.l + dx)).max(min_w),
                _ => ((start.r + dx) - ax).max(min_w),
            };
            let raw_h = match handle {
                CropHandle::NW | CropHandle::NE => (ay - (start.t + dy)).max(min_h_eff),
                _ => ((start.b + dy) - ay).max(min_h_eff),
            };
            // Choose the axis with larger visual pull.
            let mut nh = if (raw_w / norm_r) >= raw_h { raw_w / norm_r } else { raw_h };
            let max_nh = max_h.min(max_w / norm_r);
            nh = nh.clamp(min_h_eff.min(max_nh), max_nh);
            let nw = nh * norm_r;
            match handle {
                CropHandle::NW => CropRect { l: ax - nw, t: ay - nh, r: ax, b: ay },
                CropHandle::NE => CropRect { l: ax, t: ay - nh, r: ax + nw, b: ay },
                CropHandle::SW => CropRect { l: ax - nw, t: ay, r: ax, b: ay + nh },
                CropHandle::SE => CropRect { l: ax, t: ay, r: ax + nw, b: ay + nh },
                _ => unreachable!(),
            }
        }
        CropHandle::N | CropHandle::S => {
            let cx = (start.l + start.r) * 0.5;
            let max_half_w = cx.min(1.0 - cx);
            let max_h_from_x = (max_half_w * 2.0) / norm_r;
            let (anchor_y, raw_h, max_h_from_y) = if handle == CropHandle::N {
                (start.b, start.b - (start.t + dy), start.b)
            } else {
                (start.t, (start.b + dy) - start.t, 1.0 - start.t)
            };
            let max_nh = max_h_from_y.min(max_h_from_x);
            let nh = raw_h.clamp(min_h_eff.min(max_nh), max_nh);
            let nw = nh * norm_r;
            let (t, b) = if handle == CropHandle::N { (anchor_y - nh, anchor_y) } else { (anchor_y, anchor_y + nh) };
            CropRect { l: cx - nw * 0.5, t, r: cx + nw * 0.5, b }
        }
        CropHandle::W | CropHandle::E => {
            let cy = (start.t + start.b) * 0.5;
            let max_half_h = cy.min(1.0 - cy);
            let max_w_from_y = (max_half_h * 2.0) * norm_r;
            let (anchor_x, raw_w, max_w_from_x) = if handle == CropHandle::W {
                (start.r, start.r - (start.l + dx), start.r)
            } else {
                (start.l, (start.r + dx) - start.l, 1.0 - start.l)
            };
            let max_nw = max_w_from_x.min(max_w_from_y);
            let min_w_eff = min_w.max(min_h * norm_r);
            let nw = raw_w.clamp(min_w_eff.min(max_nw), max_nw);
            let nh = nw / norm_r;
            let (l, r) = if handle == CropHandle::W { (anchor_x - nw, anchor_x) } else { (anchor_x, anchor_x + nw) };
            CropRect { l, t: cy - nh * 0.5, r, b: cy + nh * 0.5 }
        }
        CropHandle::Move => unreachable!(),
    }
}

/// Hit-tests the 8 crop handles and interior box in client coordinates.
pub(crate) fn hit_crop_handle(crop_screen: RECT, pt: (i32, i32), dpi: i32) -> Option<CropHandle> {
    let rad = (14 * dpi / 96).max(10);
    let edge = (10 * dpi / 96).max(8);
    let (x, y) = pt;
    let (l, t, r, b) = (crop_screen.left, crop_screen.top, crop_screen.right, crop_screen.bottom);
    let near = |px: i32, py: i32| (x - px).abs() <= rad && (y - py).abs() <= rad;
    if near(l, t) { return Some(CropHandle::NW); }
    if near(r, t) { return Some(CropHandle::NE); }
    if near(l, b) { return Some(CropHandle::SW); }
    if near(r, b) { return Some(CropHandle::SE); }
    if (y - t).abs() <= edge && x >= l && x <= r { return Some(CropHandle::N); }
    if (y - b).abs() <= edge && x >= l && x <= r { return Some(CropHandle::S); }
    if (x - l).abs() <= edge && y >= t && y <= b { return Some(CropHandle::W); }
    if (x - r).abs() <= edge && y >= t && y <= b { return Some(CropHandle::E); }
    if x > l && x < r && y > t && y < b { return Some(CropHandle::Move); }
    None
}

/// Returns the appropriate Win32 cursor resource ID for a crop handle.
pub(crate) fn crop_cursor(h: CropHandle) -> *const u16 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE};
    match h {
        CropHandle::NW | CropHandle::SE => IDC_SIZENWSE,
        CropHandle::NE | CropHandle::SW => IDC_SIZENESW,
        CropHandle::N | CropHandle::S => IDC_SIZENS,
        CropHandle::W | CropHandle::E => IDC_SIZEWE,
        CropHandle::Move => IDC_SIZEALL,
    }
}

/// Draws all markup strokes onto a GDI+ `GpGraphics` mapped to image rect `(img_x, img_y, img_w_px, img_h_px)`.
pub(crate) unsafe fn draw_strokes_gdip(
    g: *mut GpGraphics,
    strokes: &[Stroke],
    img_x: f32,
    img_y: f32,
    disp_w: f32,
    disp_h: f32,
) {
    if strokes.is_empty() || disp_w <= 0.0 || disp_h <= 0.0 {
        return;
    }
    let min_disp = disp_w.min(disp_h);
    unsafe {
        GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
        for st in strokes {
            if st.pts.is_empty() {
                continue;
            }
            let argb = ((st.alpha() as u32) << 24) | (st.rgb & 0x00FF_FFFF);
            let width = (st.width_frac * min_disp).max(1.5);
            if st.pts.len() == 1 {
                let mut brush: *mut GpSolidFill = null_mut();
                if GdipCreateSolidFill(argb, &mut brush) == 0 && !brush.is_null() {
                    let cx = img_x + st.pts[0].0 * disp_w;
                    let cy = img_y + st.pts[0].1 * disp_h;
                    let r = width * 0.5;
                    GdipFillEllipse(g, brush as *mut GpBrush, cx - r, cy - r, width, width);
                    GdipDeleteBrush(brush as *mut GpBrush);
                }
                continue;
            }
            let mut pen: *mut GpPen = null_mut();
            if GdipCreatePen1(argb, width, UnitPixel, &mut pen) != 0 || pen.is_null() {
                continue;
            }
            GdipSetPenStartCap(pen, LineCapRound);
            GdipSetPenEndCap(pen, LineCapRound);
            GdipSetPenLineJoin(pen, LineJoinRound);
            let gpts: Vec<PointF> = st.pts.iter().map(|&(u, v)| PointF { X: img_x + u * disp_w, Y: img_y + v * disp_h }).collect();
            let mut path: *mut GpPath = null_mut();
            if GdipCreatePath(FillModeAlternate, &mut path) == 0 && !path.is_null() {
                if gpts.len() >= 3 {
                    GdipAddPathCurve2(path, gpts.as_ptr(), gpts.len() as i32, 0.35);
                } else {
                    GdipAddPathLine2(path, gpts.as_ptr(), gpts.len() as i32);
                }
                GdipDrawPath(g, pen, path);
                GdipDeletePath(path);
            }
            GdipDeletePen(pen);
        }
    }
}

/// Draws the crop overlay (translucent mask outside crop box, rule-of-thirds grid, white border, 8 L/bar handles, and live px badge).
pub(crate) unsafe fn draw_crop_overlay(
    dc: HDC,
    g: *mut GpGraphics,
    vp: RECT,
    img_rect: RECT,
    crop_screen: RECT,
    crop_px: (i32, i32),
    dragging: bool,
    dpi: i32,
    font: HFONT,
) {
    let sc = |v: i32| v * dpi / 96;
    unsafe {
        // Dark translucent veil outside the crop rectangle (covering the image area).
        let mut veil: *mut GpSolidFill = null_mut();
        if GdipCreateSolidFill(0x9600_0000, &mut veil) == 0 && !veil.is_null() {
            let fill_r = |l: i32, t: i32, r: i32, b: i32| {
                let (l, t, r, b) = (l.max(vp.left), t.max(vp.top), r.min(vp.right), b.min(vp.bottom));
                if r > l && b > t {
                    GdipFillRectangle(g, veil as *mut GpBrush, l as f32, t as f32, (r - l) as f32, (b - t) as f32);
                }
            };
            // Top, bottom, left, right bands around crop_screen inside img_rect.
            fill_r(img_rect.left, img_rect.top, img_rect.right, crop_screen.top);
            fill_r(img_rect.left, crop_screen.bottom, img_rect.right, img_rect.bottom);
            fill_r(img_rect.left, crop_screen.top, crop_screen.left, crop_screen.bottom);
            fill_r(crop_screen.right, crop_screen.top, img_rect.right, crop_screen.bottom);
            GdipDeleteBrush(veil as *mut GpBrush);
        }

        let (l, t, r, b) = (crop_screen.left as f32, crop_screen.top as f32, crop_screen.right as f32, crop_screen.bottom as f32);
        let (w, h) = ((r - l).max(1.0), (b - t).max(1.0));

        // Rule-of-thirds 3x3 grid lines.
        let grid_alpha = if dragging { 0x88u32 } else { 0x44u32 };
        let mut grid_pen: *mut GpPen = null_mut();
        if GdipCreatePen1((grid_alpha << 24) | 0x00FF_FFFF, 1.0, UnitPixel, &mut grid_pen) == 0 && !grid_pen.is_null() {
            for k in [1.0 / 3.0, 2.0 / 3.0] {
                GdipDrawLine(g, grid_pen, l + w * k, t, l + w * k, b);
                GdipDrawLine(g, grid_pen, l, t + h * k, r, t + h * k);
            }
            GdipDeletePen(grid_pen);
        }

        // Outer border.
        let mut border_pen: *mut GpPen = null_mut();
        if GdipCreatePen1(0xE8FF_FFFF, (sc(2).max(1)) as f32, UnitPixel, &mut border_pen) == 0 && !border_pen.is_null() {
            GdipDrawRectangle(g, border_pen, l, t, w, h);
            GdipDeletePen(border_pen);
        }

        // 4 corner L-brackets + 4 edge midpoint bars (Windows 11 Photos style).
        let arm = (sc(16) as f32).min(w * 0.35).min(h * 0.35).max(6.0);
        let bar = (sc(20) as f32).min(w * 0.35).min(h * 0.35).max(8.0);
        let mut h_pen: *mut GpPen = null_mut();
        if GdipCreatePen1(0xFFFF_FFFF, (sc(4).max(3)) as f32, UnitPixel, &mut h_pen) == 0 && !h_pen.is_null() {
            GdipSetPenStartCap(h_pen, LineCapRound);
            GdipSetPenEndCap(h_pen, LineCapRound);
            // Corners
            GdipDrawLine(g, h_pen, l, t, l + arm, t);
            GdipDrawLine(g, h_pen, l, t, l, t + arm);
            GdipDrawLine(g, h_pen, r - arm, t, r, t);
            GdipDrawLine(g, h_pen, r, t, r, t + arm);
            GdipDrawLine(g, h_pen, l, b, l + arm, b);
            GdipDrawLine(g, h_pen, l, b - arm, l, b);
            GdipDrawLine(g, h_pen, r - arm, b, r, b);
            GdipDrawLine(g, h_pen, r, b - arm, r, b);
            // Edge bars
            let (mx, my) = ((l + r) * 0.5, (t + b) * 0.5);
            GdipDrawLine(g, h_pen, mx - bar * 0.5, t, mx + bar * 0.5, t);
            GdipDrawLine(g, h_pen, mx - bar * 0.5, b, mx + bar * 0.5, b);
            GdipDrawLine(g, h_pen, l, my - bar * 0.5, l, my + bar * 0.5);
            GdipDrawLine(g, h_pen, r, my - bar * 0.5, r, my + bar * 0.5);
            GdipDeletePen(h_pen);
        }

        // Live pixel dimensions pill centered at top of crop rect.
        let label = format!("{} × {}", crop_px.0, crop_px.1);
        let bw = sc(96);
        let bh = sc(24);
        let bx = ((crop_screen.left + crop_screen.right - bw) / 2).clamp(vp.left + sc(6), (vp.right - bw - sc(6)).max(vp.left));
        let by = if crop_screen.top - bh - sc(8) >= vp.top + sc(4) {
            crop_screen.top - bh - sc(8)
        } else {
            crop_screen.top + sc(8)
        };
        let mut pill_bg: *mut GpSolidFill = null_mut();
        if GdipCreateSolidFill(0xCC1C_1C1E, &mut pill_bg) == 0 && !pill_bg.is_null() {
            GdipFillRectangle(g, pill_bg as *mut GpBrush, bx as f32, by as f32, bw as f32, bh as f32);
            GdipDeleteBrush(pill_bg as *mut GpBrush);
        }
        let old = SelectObject(dc, font as _);
        SetBkMode(dc, TRANSPARENT as _);
        SetTextColor(dc, 0x00F5_F5F5);
        let mut tr = RECT { left: bx, top: by, right: bx + bw, bottom: by + bh };
        DrawTextW(dc, crate::wide(&label).as_ptr(), -1, &mut tr, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
        SelectObject(dc, old);
    }
}

/// Rasterizes all markup strokes directly onto a full-res `Img` (top-down 32bpp BGRA) using GDI+ anti-aliasing.
fn rasterize_strokes_onto_img(img: &mut decode::Img, strokes: &[Stroke]) {
    if strokes.is_empty() || img.w <= 0 || img.h <= 0 {
        return;
    }
    unsafe {
        let scr = GetDC(null_mut());
        let dc = CreateCompatibleDC(scr);
        ReleaseDC(null_mut(), scr);
        if dc.is_null() {
            return;
        }
        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: img.w,
            biHeight: -img.h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits: *mut core::ffi::c_void = null_mut();
        let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bmp.is_null() || bits.is_null() {
            DeleteDC(dc);
            return;
        }
        let old = SelectObject(dc, bmp as _);
        let len = (img.w as usize) * (img.h as usize) * 4;
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, len);
        dst.copy_from_slice(&img.bgra[..len]);

        let mut g: *mut GpGraphics = null_mut();
        if GdipCreateFromHDC(dc, &mut g) == 0 && !g.is_null() {
            draw_strokes_gdip(g, strokes, 0.0, 0.0, img.w as f32, img.h as f32);
            GdipDeleteGraphics(g);
        }
        // Keep alpha opaque on output BGRA buffer so WIC encoders write crisp opaque colors.
        for px in dst.chunks_exact_mut(4) {
            px[3] = 255;
        }
        img.bgra[..len].copy_from_slice(dst);
        SelectObject(dc, old);
        DeleteObject(bmp as _);
        DeleteDC(dc);
    }
}

fn flip_img_h(img: &decode::Img) -> decode::Img {
    let (w, h) = (img.w as usize, img.h as usize);
    let mut out = vec![0u8; img.bgra.len()];
    let src = img.bgra.as_chunks::<4>().0;
    let dst = out.as_chunks_mut::<4>().0;
    for y in 0..h {
        let sr = &src[y * w..(y + 1) * w];
        let dr = &mut dst[y * w..(y + 1) * w];
        for x in 0..w {
            dr[w - 1 - x] = sr[x];
        }
    }
    decode::Img { w: img.w, h: img.h, bgra: out }
}

fn flip_img_v(img: &decode::Img) -> decode::Img {
    let (w, h) = (img.w as usize, img.h as usize);
    let stride = w * 4;
    let mut out = vec![0u8; img.bgra.len()];
    for y in 0..h {
        let s = (h - 1 - y) * stride;
        let d = y * stride;
        out[d..d + stride].copy_from_slice(&img.bgra[s..s + stride]);
    }
    decode::Img { w: img.w, h: img.h, bgra: out }
}

/// Bilinear rotation around the center keeping the same dimensions `(w, h)` (for fine Straighten -45°..+45°).
fn rotate_bilinear(img: &decode::Img, deg: f64) -> decode::Img {
    let (w, h) = (img.w as usize, img.h as usize);
    let mut out = vec![0u8; img.bgra.len()];
    let rad = deg.to_radians();
    let (cos, sin) = (rad.cos(), rad.sin());
    let (cx, cy) = ((w as f64 - 1.0) * 0.5, (h as f64 - 1.0) * 0.5);
    let src = &img.bgra;
    for y in 0..h {
        let dy = y as f64 - cy;
        for x in 0..w {
            let dx = x as f64 - cx;
            let sx = dx * cos + dy * sin + cx;
            let sy = -dx * sin + dy * cos + cy;
            let o = (y * w + x) * 4;
            if sx < 0.0 || sy < 0.0 || sx >= (w - 1) as f64 || sy >= (h - 1) as f64 {
                out[o..o + 4].copy_from_slice(&[24, 22, 22, 255]);
                continue;
            }
            let (x0, y0) = (sx as usize, sy as usize);
            let (fx, fy) = (sx - x0 as f64, sy - y0 as f64);
            let i00 = (y0 * w + x0) * 4;
            let i10 = i00 + 4;
            let i01 = i00 + w * 4;
            let i11 = i01 + 4;
            let w00 = (1.0 - fx) * (1.0 - fy);
            let w10 = fx * (1.0 - fy);
            let w01 = (1.0 - fx) * fy;
            let w11 = fx * fy;
            for c in 0..3 {
                let v = src[i00 + c] as f64 * w00
                    + src[i10 + c] as f64 * w10
                    + src[i01 + c] as f64 * w01
                    + src[i11 + c] as f64 * w11;
                out[o + c] = v.round().clamp(0.0, 255.0) as u8;
            }
            out[o + 3] = 255;
        }
    }
    decode::Img { w: img.w, h: img.h, bgra: out }
}

/// Computes the largest axis-aligned rectangle inscribed inside a rotated `w × h` image (normalized `CropRect`).
pub(crate) fn inscribed_rect_for_angle(w: f64, h: f64, deg: f64) -> CropRect {
    let a = deg.abs().to_radians();
    if a < 1e-4 || w <= 0.0 || h <= 0.0 {
        return CropRect::FULL;
    }
    let (sa, ca) = (a.sin(), a.cos());
    let (long, short) = if w >= h { (w, h) } else { (h, w) };
    let sin2 = (2.0 * a).sin();
    let (rw, rh) = if short <= 2.0 * sa * ca * long || (a - std::f64::consts::FRAC_PI_4).abs() < 1e-4 {
        let x = 0.5 * short;
        if w >= h { (x / sa, x / ca) } else { (x / ca, x / sa) }
    } else {
        let cos2 = ca * ca - sa * sa;
        ((w * ca - h * sa) / cos2, (h * ca - w * sa) / cos2)
    };
    let _ = sin2;
    let nw = (rw / w).clamp(0.1, 1.0);
    let nh = (rh / h).clamp(0.1, 1.0);
    CropRect { l: (1.0 - nw) * 0.5, t: (1.0 - nh) * 0.5, r: (1.0 + nw) * 0.5, b: (1.0 + nh) * 0.5 }
}

fn fit_aspect_inside(bounds: CropRect, img_w: f64, img_h: f64, ratio: f64) -> CropRect {
    let bw = (bounds.r - bounds.l) * img_w;
    let bh = (bounds.b - bounds.t) * img_h;
    if bw <= 0.0 || bh <= 0.0 {
        return bounds;
    }
    let (tw, th) = if bw / bh >= ratio { (bh * ratio, bh) } else { (bw, bw / ratio) };
    let nw = (tw / img_w).min(bounds.r - bounds.l);
    let nh = (th / img_h).min(bounds.b - bounds.t);
    let cx = (bounds.l + bounds.r) * 0.5;
    let cy = (bounds.t + bounds.b) * 0.5;
    CropRect { l: cx - nw * 0.5, t: cy - nh * 0.5, r: cx + nw * 0.5, b: cy + nh * 0.5 }
}

fn dist_sq_point_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let vx = bx - ax;
    let vy = by - ay;
    let len2 = vx * vx + vy * vy;
    if len2 <= 1e-6 {
        return (px - ax) * (px - ax) + (py - ay) * (py - ay);
    }
    let t = (((px - ax) * vx + (py - ay) * vy) / len2).clamp(0.0, 1.0);
    let cx = ax + t * vx;
    let cy = ay + t * vy;
    (px - cx) * (px - cx) + (py - cy) * (py - cy)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_img(w: i32, h: i32) -> Arc<decode::Img> {
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let o = ((y * w + x) * 4) as usize;
                bgra[o..o + 4].copy_from_slice(&[(x % 256) as u8, (y % 256) as u8, 128, 255]);
            }
        }
        Arc::new(decode::Img { w, h, bgra })
    }

    #[test]
    fn aspect_ratio_presets_match_expected_proportions_and_orientation_toggle() {
        let r = CropRect::fit_aspect(1000.0, 1000.0, 16.0 / 9.0, (0.5, 0.5));
        let (_, _, cw, ch) = r.pixel_rect(1000, 1000);
        assert!(((cw as f64 / ch as f64) - (16.0 / 9.0)).abs() < 0.01);

        let p = CropRect::fit_aspect(1000.0, 1000.0, 9.0 / 16.0, (0.5, 0.5));
        let (_, _, pw, ph) = p.pixel_rect(1000, 1000);
        assert!(((pw as f64 / ph as f64) - (9.0 / 16.0)).abs() < 0.01);

        let sq = CropRect::fit_aspect(1920.0, 1080.0, 1.0, (0.5, 0.5));
        let (_, _, sw, sh) = sq.pixel_rect(1920, 1080);
        assert_eq!(sw, sh);

        // Changing aspect ratio on an already-small crop keeps similar area and center instead of resetting to full image.
        let small = CropRect { l: 0.4, t: 0.4, r: 0.6, b: 0.6 }; // 400x200 on 2000x1000 => area 80,000
        let switched = small.with_aspect_preserving_size(2000.0, 1000.0, 16.0 / 9.0);
        let (_, _, nw, nh) = switched.pixel_rect(2000, 1000);
        assert!(((nw as f64 / nh as f64) - (16.0 / 9.0)).abs() < 0.02);
        let area_ratio = (nw as f64 * nh as f64) / (400.0 * 200.0);
        assert!((area_ratio - 1.0).abs() < 0.05, "small crop must keep similar visual size: {nw}x{nh}");
        assert!((((switched.l + switched.r) * 0.5) - 0.5).abs() < 0.01);
        assert!((((switched.t + switched.b) * 0.5) - 0.5).abs() < 0.01);
    }

    #[test]
    fn crop_drag_respects_aspect_ratio_and_bounds_and_move_keeps_size() {
        let start = CropRect::fit_aspect(1600.0, 900.0, 1.0, (0.5, 0.5));
        // Drag SE corner inward under 1:1 lock
        let dragged = apply_crop_drag(start, CropHandle::SE, (start.r, start.b), (start.r - 0.1, start.b - 0.1), 1600.0, 900.0, Some(1.0));
        let (_, _, dw, dh) = dragged.pixel_rect(1600, 900);
        assert!((dw - dh).abs() <= 1, "1:1 ratio must stay locked: {dw}x{dh}");
        assert!(dragged.l >= 0.0 && dragged.t >= 0.0 && dragged.r <= 1.0 && dragged.b <= 1.0);

        // Move past right edge clamps cleanly without shrinking
        let moved = apply_crop_drag(dragged, CropHandle::Move, (0.5, 0.5), (5.0, 5.0), 1600.0, 900.0, Some(1.0));
        assert!((moved.r - 1.0).abs() < 1e-6);
        assert!((moved.b - 1.0).abs() < 1e-6);
        assert!(((moved.r - moved.l) - (dragged.r - dragged.l)).abs() < 1e-6);
    }

    #[test]
    fn undo_redo_restores_crop_transforms_and_markup() {
        let mut st = EditState::new(test_img(200, 100));
        assert!(!st.is_dirty());
        st.set_aspect(AspectRatio::Square);
        assert!(st.is_dirty());
        assert_eq!(st.crop.pixel_rect(200, 100).2, 100);
        st.rotate90(true);
        assert_eq!((st.working.w, st.working.h), (100, 200));
        st.begin_markup(0.2, 0.2);
        st.move_markup(0.8, 0.8);
        st.end_markup();
        assert_eq!(st.strokes.len(), 1);

        assert!(st.undo());
        assert!(st.strokes.is_empty());
        assert!(st.undo());
        assert_eq!((st.working.w, st.working.h), (200, 100));
        assert!(st.undo());
        assert!(!st.is_dirty());

        assert!(st.redo());
        assert_eq!(st.aspect, AspectRatio::Square);
        assert!(st.redo());
        assert_eq!((st.working.w, st.working.h), (100, 200));
    }

    #[test]
    fn render_final_produces_cropped_dimensions_and_applies_strokes() {
        let mut tok = 0usize;
        let mut inp: GdiplusStartupInput = unsafe { std::mem::zeroed() };
        inp.GdiplusVersion = 1;
        unsafe { GdiplusStartup(&mut tok, &inp, null_mut()) };

        let img = Arc::new(decode::Img { w: 100, h: 100, bgra: [0u8, 0, 0, 255].repeat(100 * 100) });
        let mut st = EditState::new(img);
        st.crop = CropRect { l: 0.25, t: 0.25, r: 0.75, b: 0.75 };
        st.color_idx = 0; // Red 0xE81123
        st.pen_size = 30.0;
        st.begin_markup(0.5, 0.5);
        st.end_markup();
        let out = st.render_final();
        assert_eq!((out.w, out.h), (50, 50));
        let center = ((25 * 50 + 25) * 4) as usize;
        assert!(out.bgra[center + 2] > 200, "center pixel should contain red pen stroke: {:?}", &out.bgra[center..center + 4]);

        unsafe { GdiplusShutdown(tok) };
    }

    #[test]
    fn incremental_rotations_and_flips_match_full_rebuild_exactly() {
        let mut st = EditState::new(test_img(19, 11));
        st.flip_horizontal();
        st.rotate90(true);
        st.flip_vertical();
        st.rotate90(false);
        st.flip_horizontal();
        st.rotate90(true);
        let inc_w = st.working.w;
        let inc_h = st.working.h;
        let inc_px = st.working.bgra.clone();
        st.rebuild_working();
        assert_eq!((st.working.w, st.working.h), (inc_w, inc_h));
        assert_eq!(st.working.bgra, inc_px, "dihedral transform state must match rebuild_working");
    }
}
