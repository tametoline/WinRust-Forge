//! The shell's shortcut arrow overlay: %SystemRoot%\System32\imageres.dll icon 163 (the blue arrow in a
//! white rounded square that Explorer puts at the bottom-left of .lnk and .url icons), cached per icon size.
//! Windows' own setting for another arrow, or none (a blank icon), comes first: "Shell Icons" value 29 (#3778).
#![allow(unsafe_op_in_unsafe_fn)]
use std::{cell::RefCell, collections::HashMap, ptr};
use windows_sys::Win32::{Foundation::*, Graphics::{Gdi::HDC, GdiPlus::*}, System::LibraryLoader::*, UI::{Shell::SHDefExtractIconW, WindowsAndMessaging::*}};
use crate::{desk_icons, w};

struct CachedArrow { gp: *mut GpBitmap, _buf: Box<[u32]> }
impl Drop for CachedArrow {
    fn drop(&mut self) { if !self.gp.is_null() { unsafe { GdipDisposeImage(self.gp as *mut GpImage); } } }
}

thread_local! {
    static ARROW: RefCell<HashMap<i32, CachedArrow>> = RefCell::new(HashMap::new());
    static JUNCTION_ARROW: RefCell<HashMap<i32, CachedArrow>> = RefCell::new(HashMap::new());
}

/// Linearly remaps Windows' blue shortcut arrow pixels in `src` (non-premultiplied `0xAARRGGBB`)
/// to a vivid Fluent emerald green while leaving the white rounded square, neutral border, and shadows untouched.
pub(crate) fn recolor_blue_to_green(src: &mut [u32]) {
    for px in src.iter_mut() {
        let a = (*px >> 24) & 0xFF;
        if a == 0 {
            continue;
        }
        let r = (*px >> 16) & 0xFF;
        let b = *px & 0xFF;
        if b > r + 6 {
            let chroma = (b - r) as f32;
            let nr = r;
            let ng = (r as f32 + chroma * 0.90).round().clamp(0.0, 255.0) as u32;
            let nb = (r as f32 + chroma * 0.28).round().clamp(0.0, 255.0) as u32;
            *px = (a << 24) | (nr << 16) | (ng << 8) | nb;
        }
    }
}

/// True for the file types Windows draws the shortcut arrow on.
pub(crate) fn is_shortcut_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".lnk") || lower.ends_with(".url")
}

/// "file,index" as the registry holds it; the index may be missing or negative (a resource id).
fn icon_location(text: &str) -> Option<(String, i32)> {
    let (file, index) = text.rsplit_once(',').and_then(|(f, i)| Some((f, i.trim().parse().ok()?))).unwrap_or((text, 0));
    let file = crate::newfile::expand_env(file.trim().trim_matches('"'));
    (!file.is_empty()).then_some((file, index))
}

/// The icon Windows is told to use instead of its arrow, scaled to `px`; None when nothing is set or it cannot be read.
unsafe fn load_custom(px: i32) -> Option<(Box<[u32]>, *mut GpBitmap)> {
    let text = winrust_common::reg::get_text(r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\Shell Icons", "29")?;
    let (file, index) = icon_location(&text)?;
    load_file(&file, index, px)
}

/// Effective overlay square size drawn at bottom-left `(0, px - draw_px)` of a `px x px` icon canvas.
/// Keeps small 16-24 px icons readable while scaling sub-linearly on Medium / Large / Extra Large icons so the
/// shortcut arrow matches stock Windows 11 Explorer (~14 px at 48, ~22 px at 96, ~44 px at 256) instead of
/// growing into a giant 100x100 block on 256 px thumbnails.
pub(crate) fn overlay_draw_px(px: i32) -> i32 {
    if px <= 24 {
        px.max(1)
    } else if px <= 48 {
        24 + (px - 24) / 2
    } else if px <= 96 {
        36 + ((px - 48) * 20) / 48
    } else {
        (56 + ((px - 96) * 56) / 160).min(px)
    }
}

/// Renders `src_px` (`sw x sh`, non-premultiplied ARGB) scaled to `overlay_draw_px(px)` anchored at the bottom-left
/// corner of a `px x px` premultiplied GDI+ bitmap.
unsafe fn scale_bottom_left(sw: i32, sh: i32, mut src_px: Vec<u32>, px: i32) -> Option<(Box<[u32]>, *mut GpBitmap)> {
    let px = px.max(1);
    let draw_px = overlay_draw_px(px).clamp(1, px);
    let (mut src, mut dst) = (ptr::null_mut(), ptr::null_mut());
    if GdipCreateBitmapFromScan0(sw, sh, sw * 4, desk_icons::PX_ARGB, src_px.as_mut_ptr() as *mut u8, &mut src) != 0 || src.is_null() {
        return None;
    }
    let mut out = vec![0u32; (px * px) as usize].into_boxed_slice();
    if GdipCreateBitmapFromScan0(px, px, px * 4, desk_icons::PX_PARGB, out.as_mut_ptr() as *mut u8, &mut dst) != 0 || dst.is_null() {
        GdipDisposeImage(src as *mut GpImage);
        return None;
    }
    let mut g: *mut GpGraphics = ptr::null_mut();
    if GdipGetImageGraphicsContext(dst as *mut GpImage, &mut g) == 0 && !g.is_null() {
        GdipSetInterpolationMode(g, InterpolationModeHighQualityBicubic);
        GdipSetSmoothingMode(g, SmoothingModeHighQuality);
        GdipSetPixelOffsetMode(g, PixelOffsetModeHighQuality);
        GdipDrawImageRectI(g, src as *mut GpImage, 0, px - draw_px, draw_px, draw_px);
        GdipDeleteGraphics(g);
    }
    GdipDisposeImage(src as *mut GpImage);
    Some((out, dst))
}

unsafe fn load_file(file: &str, index: i32, px: i32) -> Option<(Box<[u32]>, *mut GpBitmap)> {
    let mut hi: HICON = ptr::null_mut();
    if SHDefExtractIconW(w(file).as_ptr(), index, 0, &mut hi, ptr::null_mut(), px as u32 & 0xFFFF) != 0 || hi.is_null() { return None; }
    let ext = desk_icons::hicon_pixels(hi);
    DestroyIcon(hi);
    let (sw, sh, src) = ext?;
    scale_bottom_left(sw, sh, src, px)
}

/// Loads the raw 256 px arrow icon pixels from imageres.dll (RT_GROUP_ICON 163).
unsafe fn extract_imageres_arrow() -> Option<(i32, i32, Vec<u32>)> {
    let root = std::env::var_os("SystemRoot").map_or_else(|| r"C:\Windows".into(), std::path::PathBuf::from);
    let dll = root.join(r"System32\imageres.dll");
    let hmod = LoadLibraryExW(w(&dll.to_string_lossy()).as_ptr(), ptr::null_mut(), LOAD_LIBRARY_AS_DATAFILE);
    if hmod.is_null() { return None; }
    let hi = (|| {
        let (rt_group, rt_icon) = (14usize as *const u16, 3usize as *const u16); // RT_GROUP_ICON, RT_ICON
        let grp = FindResourceW(hmod, 163usize as *const u16, rt_group);
        if grp.is_null() { return None; }
        let g = LockResource(LoadResource(hmod, grp)) as *const u8;
        if g.is_null() { return None; }
        let count = *(g.add(4) as *const u16) as usize;
        let (mut best_w, mut best_id) = (0u16, 0u16);
        for i in 0..count {
            let e = g.add(6 + i * 14);
            let width = if *e == 0 { 256 } else { *e as u16 };
            if width > best_w { best_w = width; best_id = *(e.add(12) as *const u16); }
        }
        if best_id == 0 { return None; }
        let res = FindResourceW(hmod, best_id as usize as *const u16, rt_icon);
        if res.is_null() { return None; }
        let size = SizeofResource(hmod, res);
        let bits = LockResource(LoadResource(hmod, res));
        if bits.is_null() || size == 0 { return None; }
        let hicon = CreateIconFromResourceEx(bits as *const u8, size, 1, 0x0003_0000, 0, 0, 0);
        if hicon.is_null() { None } else { Some(hicon) }
    })();
    FreeLibrary(hmod);
    let hi = hi?;
    let ext = desk_icons::hicon_pixels(hi);
    DestroyIcon(hi);
    ext
}

/// Loads the arrow from imageres.dll (RT_GROUP_ICON 163, its largest RT_ICON = 256 px) and scales it to `px`.
unsafe fn load_arrow(px: i32) -> Option<(Box<[u32]>, *mut GpBitmap)> {
    let (sw, sh, src) = extract_imageres_arrow()?;
    scale_bottom_left(sw, sh, src, px)
}

/// Loads the green NTFS junction arrow (same sleek Windows 11 proportions as the shortcut arrow, recolored vivid emerald green).
unsafe fn load_junction_arrow(px: i32) -> Option<(Box<[u32]>, *mut GpBitmap)> {
    let (sw, sh, mut src) = extract_imageres_arrow()?;
    recolor_blue_to_green(&mut src);
    scale_bottom_left(sw, sh, src, px)
}

/// Cache-only lookup: callers holding a surface borrow call `ensure` before painting.
pub(crate) fn get(px: i32) -> *mut GpBitmap {
    ARROW.with_borrow(|m| m.get(&px).map_or(ptr::null_mut(), |c| c.gp))
}

/// Cache-only lookup for the green junction arrow bitmap.
pub(crate) fn get_junction(px: i32) -> *mut GpBitmap {
    JUNCTION_ARROW.with_borrow(|m| m.get(&px).map_or(ptr::null_mut(), |c| c.gp))
}

/// The arrow bitmap for `px`, built once (never call inside a `SURFACE` borrow).
pub(crate) unsafe fn ensure(px: i32) -> *mut GpBitmap {
    if px <= 0 { return ptr::null_mut(); }
    let hit = get(px);
    if !hit.is_null() { return hit; }
    let Some((buf, gp)) = load_custom(px).or_else(|| load_arrow(px)) else { return ptr::null_mut(); };
    ARROW.with_borrow_mut(|m| { m.insert(px, CachedArrow { gp, _buf: buf }); });
    gp
}

/// The green junction arrow bitmap for `px`, built once (never call inside a `SURFACE` borrow).
pub(crate) unsafe fn ensure_junction(px: i32) -> *mut GpBitmap {
    if px <= 0 { return ptr::null_mut(); }
    let hit = get_junction(px);
    if !hit.is_null() { return hit; }
    let Some((buf, gp)) = load_junction_arrow(px) else { return ptr::null_mut(); };
    JUNCTION_ARROW.with_borrow_mut(|m| { m.insert(px, CachedArrow { gp, _buf: buf }); });
    gp
}

/// Draws the blue shortcut arrow over the square icon area at `(x, y, px)` on a GDI DC.
pub(crate) unsafe fn draw_overlay(dc: HDC, x: i32, y: i32, px: i32) {
    if px <= 0 { return; }
    let gp = ensure(px);
    if gp.is_null() { return; }
    let mut g: *mut GpGraphics = ptr::null_mut();
    if GdipCreateFromHDC(dc, &mut g) == 0 && !g.is_null() {
        GdipDrawImageRectI(g, gp as *mut GpImage, x, y, px, px);
        GdipDeleteGraphics(g);
    }
}

/// Draws the green NTFS junction arrow over the square icon area at `(x, y, px)` on a GDI DC.
pub(crate) unsafe fn draw_junction_overlay(dc: HDC, x: i32, y: i32, px: i32) {
    if px <= 0 { return; }
    let gp = ensure_junction(px);
    if gp.is_null() { return; }
    let mut g: *mut GpGraphics = ptr::null_mut();
    if GdipCreateFromHDC(dc, &mut g) == 0 && !g.is_null() {
        GdipDrawImageRectI(g, gp as *mut GpImage, x, y, px, px);
        GdipDeleteGraphics(g);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_extensions_are_recognized_case_insensitively() {
        assert!(is_shortcut_name("Chrome.LNK"));
        assert!(is_shortcut_name(r"C:\Users\Public\Desktop\video.url"));
        assert!(!is_shortcut_name("notes.txt"));
        assert!(!is_shortcut_name("shortcut.lnk.txt"));
    }

    #[test]
    fn the_registry_names_a_file_and_an_icon_in_it() {
        let windir = std::env::var("windir").unwrap();
        assert_eq!(icon_location(r"%windir%\System32\shell32.dll,-50"), Some((format!(r"{windir}\System32\shell32.dll"), -50)));
        assert_eq!(icon_location(r#""C:\a, b\blank.ico", 0"#), Some((r"C:\a, b\blank.ico".into(), 0)));
        assert_eq!(icon_location(r"C:\a, b\blank.ico"), Some((r"C:\a, b\blank.ico".into(), 0)));
        assert_eq!(icon_location(" "), None);
    }

    fn ensure_gdip() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| unsafe {
            let (mut tok, mut inp): (usize, GdiplusStartupInput) = (0, std::mem::zeroed());
            inp.GdiplusVersion = 1;
            assert_eq!(GdiplusStartup(&mut tok, &inp, ptr::null_mut()), 0);
        });
    }

    /// The usual way to hide the arrow: it must draw nothing, not fall back to the stock arrow or a black square.
    #[test]
    fn a_blank_icon_draws_nothing() {
        let mut ico: Vec<u8> = vec![0, 0, 1, 0, 1, 0, 16, 16, 0, 0, 1, 0, 32, 0];
        for v in [40u32 + 1024 + 64, 22, 40, 16, 32, 1 | 32 << 16, 0, 0, 0, 0, 0, 0] { ico.extend(v.to_le_bytes()); }
        ico.extend([0; 1024]); // clear pixels
        ico.extend([0xFF; 64]); // and a mask that hides all of them
        let file = std::env::temp_dir().join(format!("rx-blank-{}.ico", std::process::id()));
        std::fs::write(&file, ico).unwrap();
        ensure_gdip();
        unsafe {
            let loaded = load_file(&file.to_string_lossy(), 0, 48).map(|(buf, gp)| { GdipDisposeImage(gp as *mut GpImage); buf });
            let _ = std::fs::remove_file(&file);
            assert!(loaded.expect("the icon loads").iter().all(|&p| p == 0));
        }
    }

    #[test]
    fn arrow_loads_from_imageres_and_sits_in_the_bottom_left() {
        ensure_gdip();
        unsafe {
            let _ = ensure(48);
            let ok = ARROW.with_borrow(|m| {
                let Some(c) = m.get(&48) else { return false; };
                if c._buf.len() != 48 * 48 { return false; }
                let (mut top, mut bottom_right, mut any) = (0usize, 0usize, 0usize);
                for y in 0..48 { for x in 0..48 {
                    if c._buf[y * 48 + x] >> 24 > 8 { any += 1; if y < 24 { top += 1; } else if x >= 24 { bottom_right += 1; } }
                }}
                any > 100 && top == 0 && bottom_right == 0
            });
            assert!(ok, "the arrow should be opaque only in the bottom-left quadrant");
        }
    }

    #[test]
    fn green_junction_arrow_recolors_blue_to_green_and_keeps_white_frame() {
        let mut sample = [0xFF00_78D4u32, 0xFFFF_FFFF, 0xFFB4_B4B4, 0x0000_0000];
        recolor_blue_to_green(&mut sample);
        let (r, g, b) = ((sample[0] >> 16) & 0xFF, (sample[0] >> 8) & 0xFF, sample[0] & 0xFF);
        assert!(g > 150 && g > b + 80 && r == 0, "blue becomes vivid emerald green: rgb=({r},{g},{b})");
        assert_eq!(sample[1], 0xFFFF_FFFF, "white stays pure white");
        assert_eq!(sample[2], 0xFFB4_B4B4, "neutral gray stays neutral gray");
        assert_eq!(sample[3], 0x0000_0000, "transparent stays transparent");

        ensure_gdip();
        unsafe {
            let gp = ensure_junction(48);
            assert!(!gp.is_null());
            let has_green = JUNCTION_ARROW.with_borrow(|m| {
                let c = m.get(&48).unwrap();
                c._buf.iter().any(|&p| {
                    let a = (p >> 24) & 0xFF;
                    let r = (p >> 16) & 0xFF;
                    let g = (p >> 8) & 0xFF;
                    let b = p & 0xFF;
                    a > 128 && g > r + 40 && g > b + 30
                })
            });
            assert!(has_green, "rendered junction arrow must contain green arrow pixels");
        }
    }

    #[test]
    fn overlay_scales_sublinearly_for_large_icons() {
        assert_eq!(overlay_draw_px(16), 16);
        assert_eq!(overlay_draw_px(24), 24);
        assert_eq!(overlay_draw_px(48), 36);
        assert_eq!(overlay_draw_px(96), 56);
        assert_eq!(overlay_draw_px(256), 112);
        // Monotonically non-decreasing across all realistic sizes.
        let sizes = [16, 20, 24, 32, 48, 64, 96, 128, 192, 256, 384, 512];
        for pair in sizes.windows(2) {
            assert!(overlay_draw_px(pair[0]) <= overlay_draw_px(pair[1]));
        }
        ensure_gdip();
        unsafe {
            for (px, max_badge) in [(48, 16), (96, 24), (256, 48)] {
                let _ = ensure(px);
                let (bw, bh) = ARROW.with_borrow(|m| {
                    let c = m.get(&px).expect("cached arrow");
                    let (mut min_x, mut min_y, mut max_x, mut max_y) = (px, px, -1, -1);
                    for y in 0..px {
                        for x in 0..px {
                            if c._buf[(y * px + x) as usize] >> 24 > 16 {
                                min_x = min_x.min(x);
                                max_x = max_x.max(x);
                                min_y = min_y.min(y);
                                max_y = max_y.max(y);
                            }
                        }
                    }
                    assert_eq!(min_x, 0, "px={px}: flush left");
                    assert_eq!(max_y, px - 1, "px={px}: flush bottom");
                    (max_x - min_x + 1, max_y - min_y + 1)
                });
                assert!(bw <= max_badge && bh <= max_badge, "px={px}: badge {bw}x{bh} exceeded {max_badge}");
                assert!(bw >= 12 && bh >= 12, "px={px}: badge {bw}x{bh} too small");
            }
        }
    }
}