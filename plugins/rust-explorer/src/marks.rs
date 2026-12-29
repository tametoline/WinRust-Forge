//! rust-explorer: clickable top-right blue diamond (◆) quick-markers for folders and files.
//!
//! Completely independent from Favorites circular color labels (`labels.rs`):
//! - Applies to BOTH folders and files in every view (Details, Icons/Thumbnails, Small Icons, List, Grouped, Columns).
//! - Stored in `%APPDATA%\rust-explorer\item-marks.txt` (one path per line) with multi-window broadcast sync.
//! - Toggleable ON/OFF in the View menu (`%APPDATA%\rust-explorer\item-marks-enabled`, on by default).
//! - Drawn strictly smaller than the existing circular color dots so the two markers never confuse each other.
//! - Supports per-folder sorting (`col = 4`) so marked folders and files rise to the top of any folder.
#![allow(unsafe_op_in_unsafe_fn)]

use std::{
    cell::Cell,
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    ptr,
    sync::{
        OnceLock, RwLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{HDC, InvalidateRect},
    UI::{
        Controls::{LVHITTESTINFO, LVIR_BOUNDS, LVM_GETITEMRECT, LVM_HITTEST},
        Input::KeyboardAndMouse::SetFocus,
        WindowsAndMessaging::{GetClientRect, GetParent, HWND_BROADCAST, PostMessageW, RegisterWindowMessageW, SendMessageW},
    },
};

use crate::*;

const MARKS_FILE: &str = "item-marks.txt";
const ENABLED_FILE: &str = "item-marks-enabled";

/// Sort column index for "Marked (◆)" in `listing::sort_rows_in`, `folders.txt`, and `sort-dirs.txt`.
pub(crate) const SORT_COL_MARK: usize = 4;

struct MarkStore {
    /// Normalized lowercase path (without trailing slash) -> original display path.
    items: HashMap<String, String>,
    loaded: bool,
}

static STORE: OnceLock<RwLock<MarkStore>> = OnceLock::new();
static ENABLED: AtomicBool = AtomicBool::new(true);
static HAS_ITEMS: AtomicBool = AtomicBool::new(false);
static LOADED: AtomicBool = AtomicBool::new(false);
#[cfg(not(test))]
static ENABLED_INIT: OnceLock<()> = OnceLock::new();

thread_local! {
    /// Currently hovered mark hit-zone in a ListView: `(list_hwnd_as_isize, row_index)`.
    static HOT_MARK: Cell<(isize, isize)> = const { Cell::new((0, -1)) };
}

fn store() -> &'static RwLock<MarkStore> {
    STORE.get_or_init(|| {
        RwLock::new(MarkStore {
            items: HashMap::new(),
            loaded: false,
        })
    })
}

#[cfg(not(test))]
fn app_dir() -> PathBuf {
    PathBuf::from(env::var_os("APPDATA").unwrap_or_default()).join("rust-explorer")
}

#[cfg(not(test))]
fn marks_file() -> PathBuf {
    app_dir().join(MARKS_FILE)
}

#[cfg(not(test))]
fn enabled_file() -> PathBuf {
    app_dir().join(ENABLED_FILE)
}

pub(crate) fn norm_key(path: &Path) -> String {
    path.to_string_lossy()
        .trim()
        .trim_end_matches(['\\', '/'])
        .to_lowercase()
}

fn parse_marks(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = norm_key(Path::new(trimmed));
        if !key.is_empty() {
            map.entry(key).or_insert_with(|| trimmed.to_string());
        }
    }
    map
}

fn format_marks(map: &HashMap<String, String>) -> String {
    let mut paths: Vec<&str> = map.values().map(String::as_str).collect();
    paths.sort_unstable();
    let mut out = String::new();
    for p in paths {
        out.push_str(p);
        out.push_str("\r\n");
    }
    out
}

fn read_marks_in(path: &Path) -> std::io::Result<HashMap<String, String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(parse_marks(&text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(e) => Err(e),
    }
}

fn write_marks_in(path: &Path, map: &HashMap<String, String>) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        fs::create_dir_all(d)?;
    }
    let tmp = path.with_file_name(format!("item-marks.{}.tmp", std::process::id()));
    fs::write(&tmp, format_marks(map))
        .and_then(|_| fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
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

/// Registered broadcast window message synchronizing mark toggles and ON/OFF state across Explorer windows.
pub(crate) fn changed_msg() -> u32 {
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(crate::w("WinRustItemMarksChanged").as_ptr()) })
}

fn broadcast(from: HWND) {
    let msg = changed_msg();
    if msg != 0 {
        unsafe {
            PostMessageW(HWND_BROADCAST, msg, from as usize, 0);
        }
    }
}

/// Whether blue diamond quick-markers are currently enabled.
pub(crate) fn on() -> bool {
    #[cfg(not(test))]
    ENABLED_INIT.get_or_init(|| ENABLED.store(load_enabled_in(&enabled_file()), Relaxed));
    ENABLED.load(Relaxed)
}

/// Reloads both the enabled flag and the marked-items set from disk.
pub(crate) fn reload() {
    #[cfg(not(test))]
    {
        ENABLED.store(load_enabled_in(&enabled_file()), Relaxed);
        if let Ok(fresh) = read_marks_in(&marks_file()) {
            let any = !fresh.is_empty();
            if let Ok(mut g) = store().write() {
                g.items = fresh;
                g.loaded = true;
            }
            HAS_ITEMS.store(any, Relaxed);
            LOADED.store(true, Relaxed);
        }
    }
}

fn ensure_loaded() {
    #[cfg(not(test))]
    {
        if !LOADED.load(Relaxed) {
            reload();
        }
    }
}

/// Fast lock-free check: `true` when blue diamond markers are enabled AND at least one item is marked.
pub(crate) fn has_any() -> bool {
    if !on() {
        return false;
    }
    ensure_loaded();
    HAS_ITEMS.load(Relaxed)
}

/// View menu toggle label for blue diamond markers.
pub(crate) fn toggle_label() -> &'static str {
    t!(
        "Синие метки (◆)",
        "Blue diamond markers (◆)",
        ja: "青色マーカー (◆)",
        zh: "蓝色菱形标记 (◆)",
        tw: "藍色菱形標記 (◆)",
        ko: "파란색 마커 (◆)",
        de: "Blaue Rauten-Markierungen (◆)",
        fr: "Marqueurs losange bleu (◆)",
        es: "Marcadores de rombo azul (◆)",
        pt: "Marcadores de losango azul (◆)",
        tr: "Mavi elmas işaretleri (◆)",
        ar: "علامات المعين الأزرق (◆)",
        uk: "Сині мітки (◆)",
        pl: "Niebieskie znaczniki (◆)"
    )
}

/// Sort menu & status bar label for sorting by blue diamond marks.
pub(crate) fn sort_label() -> &'static str {
    t!(
        "Метка (◆)",
        "Marked (◆)",
        ja: "マーク (◆)",
        zh: "标记 (◆)",
        tw: "標記 (◆)",
        ko: "마크 (◆)",
        de: "Markiert (◆)",
        fr: "Marqué (◆)",
        es: "Marcado (◆)",
        pt: "Marcado (◆)",
        tr: "İşaretli (◆)",
        ar: "معلّم (◆)",
        uk: "Мітка (◆)",
        pl: "Oznaczone (◆)"
    )
}

/// Compact Column View header sort chip name (e.g. `"マーク ↑"`).
pub(crate) fn sort_chip_name() -> &'static str {
    t!(
        "Метка",
        "Marked",
        ja: "マーク",
        zh: "标记",
        tw: "標記",
        ko: "마크",
        de: "Mark.",
        fr: "Marq.",
        es: "Marca",
        pt: "Marca",
        tr: "İşaret",
        ar: "معلّم",
        uk: "Мітка",
        pl: "Znacz."
    )
}

/// True when `path` currently has a blue diamond mark (always `false` when the feature is turned off).
pub(crate) fn is_marked(path: &Path) -> bool {
    if !has_any() {
        return false;
    }
    let Ok(g) = store().read() else { return false };
    if g.items.is_empty() {
        return false;
    }
    let key = norm_key(path);
    g.items.contains_key(&key)
}

/// Fast row lookup used during sorting; handles both relative row names (`dir = Some`) and absolute rows (`dir = None`).
pub(crate) fn is_row_marked(dir: Option<&Path>, name: &str) -> bool {
    if !has_any() {
        return false;
    }
    let Ok(g) = store().read() else { return false };
    if g.items.is_empty() {
        return false;
    }
    let p = Path::new(name);
    let key = match dir {
        Some(d) if !p.is_absolute() => norm_key(&crate::exact::row_path(d, name)),
        _ => norm_key(p),
    };
    g.items.contains_key(&key)
}

/// Toggles the blue diamond mark on `path`, persists to disk with cross-process lock, and broadcasts to other windows.
/// Returns the new marked state (`true` = now marked, `false` = now unmarked).
pub(crate) fn toggle_path(owner: HWND, path: &Path) -> bool {
    let key = norm_key(path);
    if key.is_empty() {
        return false;
    }
    #[cfg(not(test))]
    let now_marked = {
        let _guard = pins::EditLock::acquire().ok();
        let mut map = read_marks_in(&marks_file()).unwrap_or_else(|_| {
            store().read().map(|g| g.items.clone()).unwrap_or_default()
        });
        let added = if map.remove(&key).is_some() {
            false
        } else {
            map.insert(key, path.to_string_lossy().into_owned());
            true
        };
        let _ = write_marks_in(&marks_file(), &map);
        let any = !map.is_empty();
        if let Ok(mut g) = store().write() {
            g.items = map;
            g.loaded = true;
        }
        HAS_ITEMS.store(any, Relaxed);
        LOADED.store(true, Relaxed);
        added
    };
    #[cfg(test)]
    let now_marked = {
        let mut g = store().write().unwrap_or_else(|e| e.into_inner());
        g.loaded = true;
        let added = if g.items.remove(&key).is_some() {
            false
        } else {
            g.items.insert(key, path.to_string_lossy().into_owned());
            true
        };
        HAS_ITEMS.store(!g.items.is_empty(), Relaxed);
        LOADED.store(true, Relaxed);
        added
    };
    if !owner.is_null() {
        broadcast(owner);
    }
    now_marked
}

/// Repaints all folder surfaces (lists, Column View, partner dual-pane) after a mark or setting change.
pub(crate) unsafe fn repaint_all(h: HWND) {
    let (main, grouped) = ST.with(|c| {
        c.try_borrow()
            .map_or((ptr::null_mut(), ptr::null_mut()), |st| (st.main_list, st.glist))
    });
    for l in [main, grouped] {
        if !l.is_null() {
            InvalidateRect(l, ptr::null(), 0);
        }
    }
    columns::repaint();
    dual::invalidate_partner_list();
    let fbar = filter::window();
    if !fbar.is_null() {
        InvalidateRect(fbar, ptr::null(), 0);
    }
    if !h.is_null() {
        ui::status_dirty(h);
    }
}

/// Toggles the blue diamond markers feature ON/OFF from the View menu.
pub(crate) fn toggle_enabled(h: HWND) {
    let next = !on();
    ENABLED.store(next, Relaxed);
    #[cfg(not(test))]
    save_enabled_in(&enabled_file(), next);
    if !next {
        clear_hover();
    }
    broadcast(h);
    unsafe {
        if SORT_COL.load(Relaxed) == SORT_COL_MARK {
            if !next {
                // Turning markers off while sorted by Mark gracefully falls back to Name sort for this view.
                let asc = true;
                if columns::is_visible() {
                    columns::sort_active_column(h, 0, asc);
                } else {
                    let list = ST.with_borrow(|st| st.list);
                    if !list.is_null() {
                        listing::sort_column(h, list, 0, asc);
                    }
                }
            } else if columns::is_visible() {
                columns::resort_active(SORT_COL_MARK, SORT_ASC.load(Relaxed));
            } else {
                let list = ST.with_borrow(|st| st.list);
                if !list.is_null() {
                    listing::sort_column(h, list, SORT_COL_MARK, SORT_ASC.load(Relaxed));
                }
            }
        }
        filter::on_marks_toggled(h);
        repaint_all(h);
    }
}

/// Handles `changed_msg()` broadcast from another Explorer window.
pub(crate) unsafe fn on_remote_change(h: HWND) {
    reload();
    if SORT_COL.load(Relaxed) == SORT_COL_MARK {
        if columns::is_visible() {
            columns::resort_active(SORT_COL_MARK, SORT_ASC.load(Relaxed));
        } else if !ui::searching() {
            let list = ST.with_borrow(|st| st.list);
            if !list.is_null() {
                listing::sort_column(h, list, SORT_COL_MARK, SORT_ASC.load(Relaxed));
            }
        }
    }
    filter::on_marks_toggled(h);
    repaint_all(h);
}

// ---------- pure geometry (strictly smaller than circular color dots) ----------

#[derive(Clone, Copy)]
pub(crate) struct MarkGeom {
    pub(crate) cx: f32,
    pub(crate) cy: f32,
    /// Half-diagonal (center to each vertex) in physical pixels. Full width/height = `2 * radius`.
    pub(crate) radius: f32,
    /// Clickable hit rectangle in client coordinates.
    pub(crate) hit: RECT,
}

impl MarkGeom {
    /// Tight integer bounding box of the diamond itself (excluding halo).
    pub(crate) fn bounds(&self) -> RECT {
        let r = self.radius.ceil() as i32;
        ui::rc(
            self.cx.floor() as i32 - r,
            self.cy.floor() as i32 - r,
            self.cx.ceil() as i32 + r,
            self.cy.ceil() as i32 + r,
        )
    }
}

fn scaled_f(dip: f32) -> f32 {
    (dip * (ui::sc(100).max(50) as f32 / 100.0)).max(2.0)
}

/// Top-left blue diamond geometry for a Details view row `pill`.
/// Diameter = 8 DIP (`radius = 4.0`, ~36% smaller visual area than an 8 DIP filled circle).
/// Sits in the top-left lane strictly to the left of both item check boxes (`r.left + 24`) and the file icon (`r.left + 26`).
pub(crate) fn details_mark_geometry(pill: RECT) -> MarkGeom {
    let radius = scaled_f(4.0);
    let cx = (pill.left + ui::sc(7)) as f32;
    let cy = (pill.top + ui::sc(6)) as f32;
    let hit_w = ui::sc(18);
    let hit_h = ui::sc(16).min((pill.bottom - pill.top).max(1));
    let hit = ui::rc(pill.left, pill.top, (pill.left + hit_w).min(pill.right), pill.top + hit_h);
    MarkGeom { cx, cy, radius, hit }
}

/// Top-left blue diamond geometry for a Column View row `row_rect`.
/// Diameter = 8 DIP (`radius = 4.0`), placed in the top-left lane clear of the file icon (which shifts right when marks are on)
/// and completely opposite the right-side folder chevron and Favorites color dot.
pub(crate) fn column_mark_geometry(row_rect: RECT) -> MarkGeom {
    let radius = scaled_f(4.0);
    let cx = (row_rect.left + ui::sc(6)) as f32;
    let cy = (row_rect.top + ui::sc(6)) as f32;
    let hit_w = ui::sc(15);
    let hit_h = ui::sc(16).min((row_rect.bottom - row_rect.top).max(1));
    let hit = ui::rc(
        row_rect.left,
        row_rect.top,
        (row_rect.left + hit_w).min(row_rect.right),
        row_rect.top + hit_h,
    );
    MarkGeom { cx, cy, radius, hit }
}

/// Top-left blue diamond geometry for Icon / Thumbnail / Small Icons / List items.
/// Sized comfortably for instant visibility while staying smaller than the top-right circular color dots (`20 / 14 / 10` DIP):
/// - Extra Large (`px >= 160`): 18 DIP diamond (`r = 9.0`)
/// - Large (`px >= 72`): 13 DIP diamond (`r = 6.5`)
/// - Medium (`px >= 36`): 9 DIP diamond (`r = 4.5`)
/// - Small / List (`px < 36`): 7 DIP diamond (`r = 3.5`) at the top-left of the item
/// When Item Check Boxes are enabled, shifts cleanly to the right of the top-left checkbox so both stay clickable.
pub(crate) fn icon_mark_geometry(bounds: RECT, icon: RECT, px: i32, checks_on: bool) -> MarkGeom {
    if px < ui::sc(36) {
        // Small icons / List view: top-left corner of the item (opposite the top-right color dot and bottom-left link arrow).
        let radius = scaled_f(3.5);
        let cx = (bounds.left + ui::sc(4)) as f32;
        let cy = (bounds.top + ui::sc(4)) as f32;
        let hit_w = ui::sc(12);
        let hit_h = ui::sc(12).min((bounds.bottom - bounds.top).max(1));
        let hit = ui::rc(
            bounds.left,
            bounds.top,
            (bounds.left + hit_w).min(bounds.right),
            bounds.top + hit_h,
        );
        return MarkGeom { cx, cy, radius, hit };
    }

    let radius = if px >= ui::sc(160) {
        scaled_f(9.0) // 18 DIP vs 20 DIP circle
    } else if px >= ui::sc(72) {
        scaled_f(6.5) // 13 DIP vs 14 DIP circle
    } else {
        scaled_f(4.5) // 9 DIP vs 10 DIP circle
    };
    let (cx, cy) = if checks_on {
        let check_right = icon.left + ui::sc(ui::GRID_CARD_X) + ui::sc(16);
        let gap = if px >= ui::sc(72) { ui::sc(4) } else { ui::sc(2) };
        let cx = (check_right + gap) as f32 + radius;
        let cy = (icon.top + ui::sc(ui::GRID_CARD_TOP) + ui::sc(8)) as f32;
        (cx, cy)
    } else {
        let pad = if px >= ui::sc(72) { ui::sc(5) } else { ui::sc(2) };
        ((icon.left + pad) as f32 + radius, (icon.top + pad) as f32 + radius)
    };

    let extra = if px >= ui::sc(72) { ui::sc(7) } else { ui::sc(5) };
    let hit = if checks_on {
        let half = radius.ceil() as i32 + ui::sc(4);
        ui::rc(
            (cx.round() as i32 - half).max(icon.left + ui::sc(ui::GRID_CARD_X) + ui::sc(16) + 1),
            (cy.round() as i32 - half).max(icon.top),
            (cx.round() as i32 + half).min(icon.right),
            (cy.round() as i32 + half).min(icon.top + px / 2),
        )
    } else {
        ui::rc(
            icon.left.min(bounds.left.max(icon.left - ui::sc(2))),
            icon.top,
            (cx.ceil() as i32 + radius.ceil() as i32 + extra).min(icon.left + px / 2),
            (cy.ceil() as i32 + radius.ceil() as i32 + extra).min(icon.top + px / 2),
        )
    };
    MarkGeom { cx, cy, radius, hit }
}

#[inline]
pub(crate) fn pt_in_rect(r: RECT, pt: POINT) -> bool {
    pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom
}

// ---------- anti-aliased GDI+ blue diamond renderer ----------

fn colorref_to_argb(c: u32, alpha: u8) -> u32 {
    ((alpha as u32) << 24) | ((c & 0xFF) << 16) | (c & 0xFF00) | ((c >> 16) & 0xFF)
}

fn color_distance_sq(a: u32, b: u32) -> i32 {
    let dr = (a & 0xFF) as i32 - (b & 0xFF) as i32;
    let dg = ((a >> 8) & 0xFF) as i32 - ((b >> 8) & 0xFF) as i32;
    let db = ((a >> 16) & 0xFF) as i32 - ((b >> 16) & 0xFF) as i32;
    dr * dr + dg * dg + db * db
}

/// Crisp Fluent blue fill color (0x00BBGGRR) for dark and light themes.
fn blue_fill(light: bool, hot: bool) -> u32 {
    use winrust_common::style::{mix, rgb};
    let base = if light { rgb(0, 112, 224) } else { rgb(56, 160, 255) };
    if hot {
        mix(base, rgb(255, 255, 255), if light { 0.16 } else { 0.22 })
    } else {
        base
    }
}

/// Draws an anti-aliased blue diamond `◆` (when `marked`) or subtle blue hover outline `◇` (when unmarked).
pub(crate) unsafe fn draw_diamond(dc: HDC, cx: f32, cy: f32, radius: f32, marked: bool, over_mark: bool, halo_bg: u32) {
    use windows_sys::Win32::Graphics::GdiPlus::*;
    if radius < 1.5 {
        return;
    }
    let mut g: *mut GpGraphics = ptr::null_mut();
    if GdipCreateFromHDC(dc, &mut g) != 0 || g.is_null() {
        return;
    }
    GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    GdipSetPixelOffsetMode(g, PixelOffsetModeHalf);

    let light = winrust_common::style::style().light();
    let blue = blue_fill(light, over_mark);

    let poly = |r: f32| -> [PointF; 4] {
        [
            PointF { X: cx, Y: cy - r },
            PointF { X: cx + r, Y: cy },
            PointF { X: cx, Y: cy + r },
            PointF { X: cx - r, Y: cy },
        ]
    };

    if marked {
        let r_draw = if over_mark { radius + scaled_f(0.45) } else { radius };
        let halo_pad = scaled_f(1.35).max(1.2);
        let halo_pts = poly(r_draw + halo_pad);
        // If halo_bg is very close to our blue fill (e.g. blue-accent selected row in Column View), use a crisp white halo.
        let halo_argb = if color_distance_sq(halo_bg, blue) < 7000 {
            0xEEFF_FFFF
        } else {
            colorref_to_argb(halo_bg, 0xE6)
        };
        let mut hbr: *mut GpSolidFill = ptr::null_mut();
        if GdipCreateSolidFill(halo_argb, &mut hbr) == 0 && !hbr.is_null() {
            GdipFillPolygon(g, hbr as *mut GpBrush, halo_pts.as_ptr(), 4, FillModeAlternate);
            GdipDeleteBrush(hbr as *mut GpBrush);
        }
        let pts = poly(r_draw);
        let mut br: *mut GpSolidFill = ptr::null_mut();
        if GdipCreateSolidFill(colorref_to_argb(blue, 0xFF), &mut br) == 0 && !br.is_null() {
            GdipFillPolygon(g, br as *mut GpBrush, pts.as_ptr(), 4, FillModeAlternate);
            GdipDeleteBrush(br as *mut GpBrush);
        }
    } else {
        // Subtle ghost diamond outline ◇ on hover so the clickable top-right zone is discoverable without visual noise.
        let r_ghost = (radius - 0.35).max(1.8);
        let pts = poly(r_ghost);
        if over_mark {
            let mut fbr: *mut GpSolidFill = ptr::null_mut();
            if GdipCreateSolidFill(colorref_to_argb(blue, 0x42), &mut fbr) == 0 && !fbr.is_null() {
                GdipFillPolygon(g, fbr as *mut GpBrush, pts.as_ptr(), 4, FillModeAlternate);
                GdipDeleteBrush(fbr as *mut GpBrush);
            }
        }
        let closed = [pts[0], pts[1], pts[2], pts[3], pts[0]];
        let stroke_alpha = if over_mark { 0xE0 } else { 0x7A };
        let stroke_w = scaled_f(if over_mark { 1.25 } else { 1.0 }).max(1.0);
        let mut pen: *mut GpPen = ptr::null_mut();
        if GdipCreatePen1(colorref_to_argb(blue, stroke_alpha), stroke_w, UnitPixel, &mut pen) == 0 && !pen.is_null() {
            GdipDrawLines(g, pen, closed.as_ptr(), 5);
            GdipDeletePen(pen);
        }
    }

    GdipDeleteGraphics(g);
}

// ---------- ListView hover, paint, and click integration ----------

/// Returns the full path if row `i` in the current list can carry a blue diamond mark.
fn row_mark_target(i: usize) -> Option<PathBuf> {
    ST.with(|c| {
        let st = c.try_borrow().ok()?;
        if this_pc(&st.dir) && !ui::searching() {
            return None;
        }
        let r = st.rows.get(i)?;
        if r.hdr || is_special_row(&r.name) {
            return None;
        }
        Some(crate::exact::row_path(&st.dir, &r.name))
    })
}

/// Computes `MarkGeom` for item `i` of `list` (in either Details or Icon/Thumbnail/Small/List/Grouped view).
unsafe fn list_item_geometry(list: HWND, i: usize, cr: RECT) -> Option<MarkGeom> {
    if ui::custom_rows(list) {
        let mut r = RECT { left: LVIR_BOUNDS as i32, ..std::mem::zeroed() };
        if SendMessageW(list, LVM_GETITEMRECT, i, &mut r as *mut _ as isize) == 0 {
            return None;
        }
        let pill = ui::card_rect(r, ui::fitted::rows_right(list, cr.right));
        return Some(details_mark_geometry(pill));
    }
    let mut bounds = RECT { left: LVIR_BOUNDS as i32, ..std::mem::zeroed() };
    if SendMessageW(list, LVM_GETITEMRECT, i, &mut bounds as *mut _ as isize) == 0 {
        return None;
    }
    let icon = ui::picture(list, i, cr)?;
    let px = (icon.right - icon.left).min(icon.bottom - icon.top);
    if px <= 0 {
        return None;
    }
    Some(icon_mark_geometry(bounds, icon, px, ui::checks::on()))
}

/// True when the mouse cursor is currently inside item `i`'s top-right mark zone on `list`.
pub(crate) fn is_hot_mark(list: HWND, i: usize) -> bool {
    HOT_MARK.get() == (list as isize, i as isize)
}

/// True when the mouse cursor is currently over ANY item's top-right mark zone on `list`.
pub(crate) fn is_hovering_mark_on(list: HWND) -> bool {
    if desk() || !on() {
        return false;
    }
    let (h, row) = HOT_MARK.get();
    h == list as isize && row >= 0
}

pub(crate) fn clear_hover() {
    HOT_MARK.set((0, -1));
}

/// Updates hover state for the top-right mark zone of `list` during `WM_MOUSEMOVE`.
/// Returns `true` if hover state changed on the same row (caller should repaint that row).
pub(crate) unsafe fn update_hover(list: HWND, row: isize, pt: POINT) -> bool {
    if desk() || !on() || row < 0 {
        let prev = HOT_MARK.replace((0, -1));
        return prev.0 == list as isize && prev.1 >= 0 && prev.1 == row;
    }
    let i = row as usize;
    let over = row_mark_target(i).is_some_and(|_| {
        let mut cr: RECT = std::mem::zeroed();
        GetClientRect(list, &mut cr);
        list_item_geometry(list, i, cr).is_some_and(|g| pt_in_rect(g.hit, pt))
    });
    let next = if over { (list as isize, row) } else { (0, -1) };
    let prev = HOT_MARK.replace(next);
    prev != next
}

/// Paints blue diamond markers (and subtle hover ghosts) over painted icon/thumbnail/small/list items intersecting `clip`.
pub(crate) unsafe fn draw_icon_for_items(list: HWND, dc: HDC, cr: RECT, clip: RECT, items: &[usize]) {
    if desk() || !on() || items.is_empty() || !ui::non_empty_rect(clip) {
        return;
    }
    let hot_row = ui::row_hot();
    let bg = ui::listbg();
    let any_marked = has_any();
    for &i in items {
        let is_hot = hot_row == i as isize;
        if !any_marked && !is_hot {
            continue;
        }
        let Some(path) = row_mark_target(i) else { continue };
        let marked = any_marked && is_marked(&path);
        if !marked && !is_hot {
            continue;
        }
        let Some(geom) = list_item_geometry(list, i, cr) else { continue };
        if !ui::rects_intersect(geom.hit, clip) && !ui::rects_intersect(geom.bounds(), clip) {
            continue;
        }
        let over_mark = is_hot && is_hot_mark(list, i);
        draw_diamond(dc, geom.cx, geom.cy, geom.radius, marked, over_mark, bg);
    }
}

/// Read-only hit test: true when `pt` lies on any item's top-left blue diamond mark zone in `list`.
pub(crate) unsafe fn hits(list: HWND, pt: POINT) -> bool {
    if desk() || !on() {
        return false;
    }
    let mut ht: LVHITTESTINFO = std::mem::zeroed();
    ht.pt = pt;
    let Ok(i) = usize::try_from(SendMessageW(list, LVM_HITTEST, 0, &mut ht as *mut _ as isize)) else {
        return false;
    };
    if row_mark_target(i).is_none() {
        return false;
    }
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(list, &mut cr);
    list_item_geometry(list, i, cr).is_some_and(|geom| pt_in_rect(geom.hit, pt))
}

/// Intercepts a left click / double-click on the top-left mark corner of any ListView item.
/// Returns `true` when the click toggled a mark (suppressing selection change / item open).
pub(crate) unsafe fn press(list: HWND, pt: POINT) -> bool {
    if desk() || !on() {
        return false;
    }
    let mut ht: LVHITTESTINFO = std::mem::zeroed();
    ht.pt = pt;
    let Ok(i) = usize::try_from(SendMessageW(list, LVM_HITTEST, 0, &mut ht as *mut _ as isize)) else {
        return false;
    };
    let Some(path) = row_mark_target(i) else { return false };
    let mut cr: RECT = std::mem::zeroed();
    GetClientRect(list, &mut cr);
    let Some(geom) = list_item_geometry(list, i, cr) else { return false };
    if !pt_in_rect(geom.hit, pt) {
        return false;
    }
    SetFocus(list);
    let parent = GetParent(list);
    toggle_path(parent, &path);
    if filter::marked_only() {
        filter::reapply(parent);
    } else if SORT_COL.load(Relaxed) == SORT_COL_MARK {
        listing::sort_column(parent, list, SORT_COL_MARK, SORT_ASC.load(Relaxed));
    } else {
        ui::redraw_row(list, i as isize);
    }
    dual::invalidate_partner_list();
    true
}

#[cfg(test)]
pub(crate) struct TestGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev_enabled: bool,
    prev_items: HashMap<String, String>,
    prev_loaded: bool,
}

#[cfg(test)]
impl Drop for TestGuard {
    fn drop(&mut self) {
        ENABLED.store(self.prev_enabled, Relaxed);
        let any = !self.prev_items.is_empty();
        if let Ok(mut g) = store().write() {
            g.items = std::mem::take(&mut self.prev_items);
            g.loaded = self.prev_loaded;
        }
        HAS_ITEMS.store(any, Relaxed);
        LOADED.store(self.prev_loaded, Relaxed);
    }
}

#[cfg(test)]
pub(crate) fn test_scope(enabled: bool, marked_paths: &[&str]) -> TestGuard {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev_enabled = ENABLED.swap(enabled, Relaxed);
    let (prev_items, prev_loaded) = {
        let mut g = store().write().unwrap_or_else(|e| e.into_inner());
        let old = (std::mem::take(&mut g.items), g.loaded);
        g.loaded = true;
        for &p in marked_paths {
            g.items.insert(norm_key(Path::new(p)), p.to_string());
        }
        HAS_ITEMS.store(!g.items.is_empty(), Relaxed);
        LOADED.store(true, Relaxed);
        old
    };
    TestGuard {
        _lock: lock,
        prev_enabled,
        prev_items,
        prev_loaded,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_storage_round_trips_and_is_case_insensitive() {
        let tmp = std::env::temp_dir().join(format!("winrust-marks-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let file = tmp.join(MARKS_FILE);
        let en = tmp.join(ENABLED_FILE);

        assert!(load_enabled_in(&en), "enabled by default when file is absent");
        save_enabled_in(&en, false);
        assert!(!load_enabled_in(&en));
        save_enabled_in(&en, true);
        assert!(load_enabled_in(&en));

        let mut map = HashMap::new();
        map.insert(norm_key(Path::new(r"C:\Work\Alpha\")), r"C:\Work\Alpha".into());
        map.insert(norm_key(Path::new(r"D:\Photos\shot.png")), r"D:\Photos\shot.png".into());
        write_marks_in(&file, &map).unwrap();

        let loaded = read_marks_in(&file).unwrap();
        assert_eq!(loaded.len(), 2);
        assert!(loaded.contains_key(&norm_key(Path::new(r"c:\work\alpha"))));
        assert!(loaded.contains_key(&norm_key(Path::new(r"d:\PHOTOS\SHOT.PNG"))));

        let parsed = parse_marks("\u{feff}C:\\A\\b.txt\r\nc:\\a\\b.txt\r\n\r\nD:\\Folder\\\r\n");
        assert_eq!(parsed.len(), 2, "duplicate paths differing only in case collapse to one");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn diamond_sits_top_left_without_overlapping_dots_checks_or_icons() {
        ui::set_dpi(96);

        // Details view: top-left lane strictly to the left of both item check boxes (24) and icon (26).
        let pill = ui::rc(ui::sc(6), 0, ui::sc(500), ui::sc(30));
        let det = details_mark_geometry(pill);
        assert!(det.bounds().left >= pill.left && det.bounds().right <= ui::sc(24));
        assert!(det.hit.left == pill.left && det.hit.right <= ui::sc(24));

        // Column view: top-left corner of row_rect.
        let col_rect = ui::rc(5, 30, 215, 56);
        let col_g = column_mark_geometry(col_rect);
        assert!(col_g.bounds().left >= col_rect.left && col_g.bounds().right < col_rect.left + ui::sc(14));

        // Icon views: top-left corner, smaller than top-right circular color dots on Medium/Large/XL, zero overlap with color dot or checks.
        for px in [viewmode::SMALL, 48, 96, 256] {
            let icon = ui::rc(10, 20, 10 + px, 20 + px);
            let bounds = if px < 36 {
                ui::rc(10, 20, 170, 40)
            } else {
                ui::rc(4, 16, 16 + px, 56 + px)
            };
            let dot = ui::label_dot_rect(icon, px);
            let dot_d = (dot.right - dot.left).min(dot.bottom - dot.top) as f32;

            let g_plain = icon_mark_geometry(bounds, icon, px, false);
            let db = g_plain.bounds();
            assert!(
                !ui::rects_intersect(db, dot),
                "px={px}: top-left diamond ({},{},{},{}) must not overlap top-right color dot ({},{},{},{})",
                db.left, db.top, db.right, db.bottom, dot.left, dot.top, dot.right, dot.bottom
            );
            if px >= 36 {
                assert!(
                    g_plain.radius * 2.0 < dot_d,
                    "px={px}: diamond ({}) must stay smaller than circular color dot ({dot_d})",
                    g_plain.radius * 2.0
                );
                // When check boxes are enabled, diamond shifts cleanly beside the checkbox without overlapping check or color dot.
                let g_chk = icon_mark_geometry(bounds, icon, px, true);
                let db_chk = g_chk.bounds();
                let check = ui::rc(
                    icon.left + ui::sc(ui::GRID_CARD_X),
                    icon.top + ui::sc(ui::GRID_CARD_TOP),
                    icon.left + ui::sc(ui::GRID_CARD_X) + ui::sc(16),
                    icon.top + ui::sc(ui::GRID_CARD_TOP) + ui::sc(16),
                );
                assert!(
                    !ui::rects_intersect(db_chk, check),
                    "px={px}: diamond ({},{},{},{}) must not overlap check box ({},{},{},{})",
                    db_chk.left, db_chk.top, db_chk.right, db_chk.bottom, check.left, check.top, check.right, check.bottom
                );
                assert!(
                    !ui::rects_intersect(db_chk, dot),
                    "px={px}: diamond ({},{},{},{}) must not overlap color dot ({},{},{},{})",
                    db_chk.left, db_chk.top, db_chk.right, db_chk.bottom, dot.left, dot.top, dot.right, dot.bottom
                );
            }
        }
    }

    #[test]
    fn toggle_and_disable_control_marked_lookup() {
        let _g = test_scope(true, &[]);
        let p = Path::new(r"C:\Test\notes.txt");
        assert!(!is_marked(p));
        assert!(toggle_path(ptr::null_mut(), p));
        assert!(is_marked(p));
        assert!(is_row_marked(Some(Path::new(r"C:\Test")), "notes.txt"));

        // Disabling hides all marks without destroying saved entries.
        ENABLED.store(false, Relaxed);
        assert!(!is_marked(p));
        assert!(!is_row_marked(Some(Path::new(r"C:\Test")), "notes.txt"));

        // Re-enabling restores the mark immediately.
        ENABLED.store(true, Relaxed);
        assert!(is_marked(p));

        // Toggling again removes the mark.
        assert!(!toggle_path(ptr::null_mut(), p));
        assert!(!is_marked(p));
    }

    #[test]
    fn sort_rows_in_places_marked_folders_and_files_first() {
        let _g = test_scope(true, &[r"C:\Work\zeta", r"C:\Work\z.txt"]);
        let dir = Path::new(r"C:\Work");
        let mk = |name: &str, is_dir: bool| Row {
            display_date: None,
            name: name.into(),
            dir: is_dir,
            size: 10,
            time: 100,
            icon: -1,
            thumb: -2,
            hdr: false,
            grp: -1,
        };
        let mut rows = vec![
            mk("alpha", true),
            mk("zeta", true),
            mk("a.txt", false),
            mk("z.txt", false),
        ];

        listing::sort_rows_in(&mut rows, Some(dir), SORT_COL_MARK, true, None);
        let asc_names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(asc_names, ["zeta", "z.txt", "alpha", "a.txt"]);

        listing::sort_rows_in(&mut rows, Some(dir), SORT_COL_MARK, false, None);
        let desc_names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(desc_names, ["alpha", "a.txt", "zeta", "z.txt"]);

        // When feature is disabled, col 4 cleanly falls back to Name sort.
        ENABLED.store(false, Relaxed);
        listing::sort_rows_in(&mut rows, Some(dir), SORT_COL_MARK, true, None);
        let off_names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(off_names, ["alpha", "zeta", "a.txt", "z.txt"]);
    }
}
