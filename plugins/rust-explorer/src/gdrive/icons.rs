//! Native Google Drive overlay icon loading, caching, and cropped menu bitmap generation.
#![allow(unsafe_op_in_unsafe_fn)]
use super::{GDriveState, overlay_clsids};
use crate::{desk_icons, w};
use std::cell::RefCell;
use std::collections::HashMap;
use std::mem::size_of;
use std::ptr;
use std::sync::Mutex;
use windows::core::GUID;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Graphics::GdiPlus::*;
use windows_sys::Win32::UI::Shell::SHDefExtractIconW;
use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, HICON};
use winrust_common::reg;

struct CachedOverlay {
    gp: *mut GpBitmap,
    _buf: Box<[u32]>,
}

impl Drop for CachedOverlay {
    fn drop(&mut self) {
        if !self.gp.is_null() {
            unsafe { GdipDisposeImage(self.gp as *mut GpImage); }
        }
    }
}

static SOURCES: Mutex<Option<HashMap<GDriveState, (String, i32)>>> = Mutex::new(None);

thread_local! {
    static OVERLAYS: RefCell<HashMap<(GDriveState, i32), CachedOverlay>> = RefCell::new(HashMap::new());
}

/// Records the `(icon_file, icon_index)` returned by `IShellIconOverlayIdentifier::GetOverlayInfo`.
pub(crate) fn register_icon_source(state: GDriveState, file: String, index: i32) {
    let mut g = SOURCES.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(HashMap::new).insert(state, (file, index));
}

fn guid_brace_string(g: GUID) -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        g.data1, g.data2, g.data3,
        g.data4[0], g.data4[1], g.data4[2], g.data4[3],
        g.data4[4], g.data4[5], g.data4[6], g.data4[7],
    )
}

/// Resolves `(icon_file, icon_index)` for `state`, using `GetOverlayInfo` first and falling back to
/// the registered `drivefsext.dll` `InprocServer32` path with DriveFS's standard resource indices (0=Offline, 1=Cloud, 2=Syncing, 4=Blacklisted).
fn icon_source(state: GDriveState) -> Option<(String, i32)> {
    if let Some(hit) = SOURCES.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&state).cloned()) {
        return Some(hit);
    }
    let ids = overlay_clsids();
    let (guid, default_idx) = match state {
        GDriveState::Offline => (ids.pinned?, 0),
        GDriveState::Cloud => (ids.cloud?, 1),
        GDriveState::Syncing => (ids.progress?, 2),
        GDriveState::Blacklisted => (ids.blacklisted?, 4),
        GDriveState::Unknown | GDriveState::None => return None,
    };
    let key = format!(r"HKLM\SOFTWARE\Classes\CLSID\{}\InprocServer32", guid_brace_string(guid));
    let dll = reg::get_text(&key, "")?;
    if dll.is_empty() { return None; }
    register_icon_source(state, dll.clone(), default_idx);
    Some((dll, default_idx))
}

unsafe fn extract_raw(file: &str, index: i32, px: i32) -> Option<(i32, i32, Vec<u32>)> {
    let mut hi: HICON = ptr::null_mut();
    let want = px.clamp(16, 256) as u32;
    if SHDefExtractIconW(w(file).as_ptr(), index, 0, &mut hi, ptr::null_mut(), want & 0xFFFF) != 0 || hi.is_null() {
        return None;
    }
    let ext = desk_icons::hicon_pixels(hi);
    DestroyIcon(hi);
    ext
}

unsafe fn ensure_overlay(state: GDriveState, px: i32) -> *mut GpBitmap {
    if px <= 0 || !state.has_badge() { return ptr::null_mut(); }
    if let Some(gp) = OVERLAYS.with_borrow(|m| m.get(&(state, px)).map(|c| c.gp)) {
        return gp;
    }
    let Some((file, idx)) = icon_source(state) else { return ptr::null_mut(); };
    let Some((sw, sh, src)) = extract_raw(&file, idx, px) else { return ptr::null_mut(); };
    let Some((buf, gp)) = desk_icons::scale_to_px(sw, sh, src, px) else { return ptr::null_mut(); };
    OVERLAYS.with_borrow_mut(|m| { m.insert((state, px), CachedOverlay { gp, _buf: buf }); });
    gp
}

/// Draws the native Google Drive overlay over the icon square `(x, y, px, px)` on `dc`.
pub(crate) unsafe fn draw_overlay(dc: HDC, x: i32, y: i32, px: i32, state: GDriveState) {
    if px <= 0 || !state.has_badge() { return; }
    let gp = ensure_overlay(state, px);
    if gp.is_null() { return; }
    let mut g: *mut GpGraphics = ptr::null_mut();
    if GdipCreateFromHDC(dc, &mut g) == 0 && !g.is_null() {
        GdipDrawImageRectI(g, gp as *mut GpImage, x, y, px, px);
        GdipDeleteGraphics(g);
    }
}

/// Crops `src` (`sw × sh` ARGB) tightly to its opaque bounding box and returns a centered square ARGB buffer.
pub(crate) fn crop_to_square(sw: i32, sh: i32, src: &[u32]) -> Option<(i32, Vec<u32>)> {
    if sw <= 0 || sh <= 0 || src.len() < (sw * sh) as usize { return None; }
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (sw, sh, -1, -1);
    for y in 0..sh {
        let row = (y * sw) as usize;
        for x in 0..sw {
            if (src[row + x as usize] >> 24) > 12 {
                if x < min_x { min_x = x; }
                if x > max_x { max_x = x; }
                if y < min_y { min_y = y; }
                if y > max_y { max_y = y; }
            }
        }
    }
    if max_x < min_x || max_y < min_y { return None; }
    let (bw, bh) = (max_x - min_x + 1, max_y - min_y + 1);
    let side = bw.max(bh) + 2; // 1px margin around the cropped badge
    let ox = (side - bw) / 2;
    let oy = (side - bh) / 2;
    let mut out = vec![0u32; (side * side) as usize];
    for y in 0..bh {
        let src_row = ((min_y + y) * sw) as usize;
        let dst_row = ((oy + y) * side) as usize;
        for x in 0..bw {
            out[dst_row + (ox + x) as usize] = src[src_row + (min_x + x) as usize];
        }
    }
    Some((side, out))
}

/// Builds a crisp 32-bit premultiplied `HBITMAP` of the cropped Google Drive badge (Offline green check / Cloud icon)
/// sized to `px × px` for use in WinRust's owner-drawn quick menu. Caller deletes the returned `HBITMAP`.
pub(crate) unsafe fn menu_bitmap(state: GDriveState, px: i32) -> HBITMAP {
    if px <= 0 || !state.has_badge() { return ptr::null_mut(); }
    let Some((file, idx)) = icon_source(state) else { return ptr::null_mut(); };
    // Extract at 96px so the bottom-left badge itself is ~44-55px before downscaling cleanly to 16-24px.
    let Some((sw, sh, src)) = extract_raw(&file, idx, 96) else { return ptr::null_mut(); };
    let Some((side, cropped)) = crop_to_square(sw, sh, &src) else { return ptr::null_mut(); };
    let Some((buf, gp)) = desk_icons::scale_to_px(side, side, cropped, px) else { return ptr::null_mut(); };
    GdipDisposeImage(gp as *mut GpImage);

    let mut bi: BITMAPINFO = std::mem::zeroed();
    bi.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: px,
        biHeight: -px,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..std::mem::zeroed()
    };
    let mut bits: *mut std::ffi::c_void = ptr::null_mut();
    let scr = GetDC(ptr::null_mut() as HWND);
    let hbmp = CreateDIBSection(scr, &bi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
    ReleaseDC(ptr::null_mut(), scr);
    if hbmp.is_null() || bits.is_null() {
        if !hbmp.is_null() { DeleteObject(hbmp as HGDIOBJ); }
        return ptr::null_mut();
    }
    // `scale_to_px` produces premultiplied ARGB (`PX_PARGB`), which matches Win32 `AlphaBlend(AC_SRC_ALPHA)` directly.
    ptr::copy_nonoverlapping(buf.as_ptr(), bits as *mut u32, (px * px) as usize);
    hbmp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_to_square_centers_bottom_left_badge() {
        let mut src = vec![0u32; 16 * 16];
        // Put a 4x2 opaque rectangle in the bottom-left corner (x=0..4, y=14..16).
        for y in 14..16 {
            for x in 0..4 {
                src[y * 16 + x] = 0xFF00_FF00;
            }
        }
        let (side, out) = crop_to_square(16, 16, &src).unwrap();
        assert_eq!(side, 6); // max(4, 2) + 2
        // Centered horizontally at x=1..5, vertically at y=2..4.
        assert_eq!(out[2 * 6 + 1], 0xFF00_FF00);
        assert_eq!(out[3 * 6 + 4], 0xFF00_FF00);
        assert_eq!(out[0], 0);
    }

    #[test]
    fn crop_to_square_rejects_empty_image() {
        assert!(crop_to_square(16, 16, &vec![0u32; 256]).is_none());
    }
}
