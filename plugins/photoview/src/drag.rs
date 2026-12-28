//! Outbound OLE drag-and-drop from PhotoView to Explorer and other apps (always copy, never move).
use crate::{chrome, decode};
use std::path::Path;
use windows::{
    Win32::{
        Foundation::{COLORREF, GlobalFree, HWND, POINT, SIZE},
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC,
            DeleteObject, HALFTONE, HBITMAP, SRCCOPY, SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchDIBits,
        },
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL},
            DataExchange::RegisterClipboardFormatW,
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
            Ole::{DROPEFFECT_COPY, ReleaseStgMedium},
        },
        UI::Shell::{BHID_DataObject, CLSID_DragDropHelper, IDragSourceHelper, IShellItem, SHCreateItemFromParsingName, SHDRAGIMAGE, SHDoDragDrop},
    },
    core::{HSTRING, Result, w},
};

/// Minimum pointer movement (physical pixels) before a left-press on a fitted image starts an OLE drag.
pub(crate) fn drag_threshold(dpi: i32) -> i32 {
    let sys = unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(windows_sys::Win32::UI::WindowsAndMessaging::SM_CXDRAG)
            .max(windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(windows_sys::Win32::UI::WindowsAndMessaging::SM_CYDRAG))
    };
    chrome::sc(6, dpi.max(96)).max(sys)
}

pub(crate) fn drag_exceeded(start: (i32, i32), cur: (i32, i32), threshold: i32) -> bool {
    let dx = (cur.0 - start.0) as i64;
    let dy = (cur.1 - start.1) as i64;
    let t = threshold.max(1) as i64;
    dx * dx + dy * dy >= t * t
}

/// Computes preview thumbnail dimensions preserving aspect ratio within `max_side x max_side`.
pub(crate) fn thumb_size(sw: i32, sh: i32, max_side: i32) -> Option<(i32, i32)> {
    if sw <= 0 || sh <= 0 || max_side <= 0 {
        return None;
    }
    let scale = (max_side as f64 / sw as f64).min(max_side as f64 / sh as f64).min(1.0);
    let tw = (sw as f64 * scale).round().max(1.0) as i32;
    let th = (sh as f64 * scale).round().max(1.0) as i32;
    Some((tw, th))
}

fn set_copy_preference(data: &IDataObject) {
    unsafe {
        let fmt = FORMATETC {
            cfFormat: RegisterClipboardFormatW(w!("Preferred DropEffect")) as u16,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        let Ok(hg) = GlobalAlloc(GMEM_MOVEABLE, size_of::<u32>()) else { return };
        let ptr = GlobalLock(hg) as *mut u32;
        if ptr.is_null() {
            let _ = GlobalFree(Some(hg));
            return;
        }
        *ptr = DROPEFFECT_COPY.0;
        let _ = GlobalUnlock(hg);
        let mut med = STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: hg },
            pUnkForRelease: std::mem::ManuallyDrop::new(None),
        };
        if data.SetData(&fmt, &med, true).is_err() {
            ReleaseStgMedium(&mut med);
        }
    }
}

/// Builds a Shell `IDataObject` for `path` with `Preferred DropEffect = DROPEFFECT_COPY`.
pub(crate) fn build_file_data_object(path: &Path) -> Result<IDataObject> {
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path), None)?;
        let data: IDataObject = item.BindToHandler(None, &BHID_DataObject)?;
        set_copy_preference(&data);
        Ok(data)
    }
}

/// Builds a 32-bit opaque DIB thumbnail of `img` for `IDragSourceHelper::InitializeFromBitmap`.
unsafe fn make_drag_bitmap(img: &decode::Img, max_side: i32) -> Option<(HBITMAP, i32, i32)> {
    let (tw, th) = thumb_size(img.w, img.h, max_side)?;
    let need = (img.w as usize).checked_mul(img.h as usize)?.checked_mul(4)?;
    if img.bgra.len() < need {
        return None;
    }
    let mut dst_bi: BITMAPINFO = unsafe { std::mem::zeroed() };
    dst_bi.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: tw,
        biHeight: -th,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let hbmp = unsafe { CreateDIBSection(None, &dst_bi, DIB_RGB_COLORS, &mut bits, None, 0).ok()? };
    if hbmp.is_invalid() || bits.is_null() {
        if !hbmp.is_invalid() {
            unsafe { let _ = DeleteObject(hbmp.into()); }
        }
        return None;
    }
    let dc = unsafe { CreateCompatibleDC(None) };
    if dc.is_invalid() {
        unsafe { let _ = DeleteObject(hbmp.into()); }
        return None;
    }
    let old = unsafe { SelectObject(dc, hbmp.into()) };
    let mut src_bi: BITMAPINFO = unsafe { std::mem::zeroed() };
    src_bi.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: img.w,
        biHeight: -img.h,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };
    unsafe {
        SetStretchBltMode(dc, HALFTONE);
        let _ = SetBrushOrgEx(dc, 0, 0, None);
        StretchDIBits(dc, 0, 0, tw, th, 0, 0, img.w, img.h, Some(img.bgra.as_ptr() as _), &src_bi, DIB_RGB_COLORS, SRCCOPY);
        SelectObject(dc, old);
        let _ = DeleteDC(dc);
    }
    // GDI StretchDIBits clears the alpha byte on 32bpp DIBs; mark every pixel opaque so the shell drag ghost is visible.
    let len = (tw as usize).saturating_mul(th as usize).saturating_mul(4);
    let px = unsafe { std::slice::from_raw_parts_mut(bits as *mut u8, len) };
    for chunk in px.chunks_exact_mut(4) {
        chunk[3] = 255;
    }
    Some((hbmp, tw, th))
}

unsafe fn attach_drag_preview(data: &IDataObject, img: &decode::Img, dpi: i32) {
    let Ok(helper) = (unsafe { CoCreateInstance::<_, IDragSourceHelper>(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER) }) else {
        return;
    };
    let max_side = chrome::sc(128, dpi.max(96));
    let Some((hbmp, tw, th)) = (unsafe { make_drag_bitmap(img, max_side) }) else {
        return;
    };
    let sdi = SHDRAGIMAGE {
        sizeDragImage: SIZE { cx: tw, cy: th },
        ptOffset: POINT { x: tw / 2, y: th / 2 },
        hbmpDragImage: hbmp,
        crColorKey: COLORREF(0xFFFF_FFFF), // CLR_NONE: no transparent color key on 32-bit DIB
    };
    if unsafe { helper.InitializeFromBitmap(&sdi, data) }.is_err() {
        unsafe { let _ = DeleteObject(hbmp.into()); }
    }
}

struct RestoreAcceptFiles(windows_sys::Win32::Foundation::HWND);
impl Drop for RestoreAcceptFiles {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { windows_sys::Win32::UI::Shell::DragAcceptFiles(self.0, 1); }
        }
    }
}

/// Starts a copy-only OLE drag of `path` so dropping into Explorer (stock or Rust Explorer) copies the file
/// directly without prompting unless a file with the same name already exists in the destination.
pub(crate) fn start_file_drag(
    hwnd: windows_sys::Win32::Foundation::HWND,
    path: &Path,
    img: Option<&decode::Img>,
    dpi: i32,
) -> bool {
    if !path.is_file() {
        return false;
    }
    let Ok(data) = build_file_data_object(path) else {
        return false;
    };
    unsafe {
        if let Some(i) = img {
            attach_drag_preview(&data, i, dpi);
        }
        // Temporarily disable WM_DROPFILES on our own window so dropping back on PhotoView cancels cleanly.
        if !hwnd.is_null() {
            windows_sys::Win32::UI::Shell::DragAcceptFiles(hwnd, 0);
        }
        let _restore = RestoreAcceptFiles(hwnd);
        let owner = (!hwnd.is_null()).then_some(HWND(hwnd));
        SHDoDragDrop(owner, &data, None, DROPEFFECT_COPY).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use windows::Win32::{
        Foundation::POINTL,
        System::{
            Ole::{CF_HDROP, DROPEFFECT_COPY, IDropTarget, OleInitialize, OleUninitialize},
            SystemServices::MODIFIERKEYS_FLAGS,
        },
        UI::Shell::{BHID_SFObject, DragQueryFileW, HDROP, IShellFolder},
    };

    #[test]
    fn drag_exceeded_uses_euclidean_threshold() {
        assert!(!drag_exceeded((100, 100), (100, 100), 6));
        assert!(!drag_exceeded((100, 100), (104, 104), 6)); // ~5.66
        assert!(drag_exceeded((100, 100), (106, 100), 6));
        assert!(drag_exceeded((100, 100), (95, 95), 6)); // ~7.07
    }

    #[test]
    fn thumb_size_preserves_aspect_ratio_and_clamps_to_max_side() {
        assert_eq!(thumb_size(1920, 1080, 128), Some((128, 72)));
        assert_eq!(thumb_size(600, 1200, 128), Some((64, 128)));
        assert_eq!(thumb_size(80, 50, 128), Some((80, 50)));
        assert_eq!(thumb_size(0, 100, 128), None);
    }

    #[test]
    fn file_data_object_provides_hdrop_copy_preference_and_shell_copies_cleanly() {
        unsafe { OleInitialize(None).unwrap() };
        let base = std::env::temp_dir().join(format!("pv-drag-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src_dir = base.join("src");
        let dst_dir = base.join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();
        let src_file = src_dir.join("テスト 画像.png");
        let payload = b"photoview-drag-payload-123";
        std::fs::write(&src_file, payload).unwrap();

        {
            let data = build_file_data_object(&src_file).expect("build_file_data_object");

            // Verify CF_HDROP contains the exact file path.
            let hdrop_fmt = FORMATETC {
                cfFormat: CF_HDROP.0,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            let mut med = unsafe { data.GetData(&hdrop_fmt).expect("CF_HDROP") };
            let hd = HDROP(unsafe { med.u.hGlobal.0 });
            let count = unsafe { DragQueryFileW(hd, u32::MAX, None) };
            assert_eq!(count, 1);
            let len = unsafe { DragQueryFileW(hd, 0, None) } as usize;
            let mut buf = vec![0u16; len + 1];
            let n = unsafe { DragQueryFileW(hd, 0, Some(&mut buf)) } as usize;
            let got = PathBuf::from(String::from_utf16_lossy(&buf[..n]));
            unsafe { ReleaseStgMedium(&mut med) };
            assert_eq!(got.canonicalize().unwrap(), src_file.canonicalize().unwrap());

            // Verify Preferred DropEffect is DROPEFFECT_COPY.
            let pref_fmt = FORMATETC {
                cfFormat: unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) as u16 },
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            let mut pmed = unsafe { data.GetData(&pref_fmt).expect("Preferred DropEffect") };
            let eff = unsafe {
                let p = GlobalLock(pmed.u.hGlobal) as *const u32;
                let v = *p;
                let _ = GlobalUnlock(pmed.u.hGlobal);
                ReleaseStgMedium(&mut pmed);
                v
            };
            assert_eq!(eff, DROPEFFECT_COPY.0);

            // Verify thumbnail preview attaches cleanly to the data object.
            let sample = decode::Img { w: 4, h: 2, bgra: [10u8, 20, 30, 0].repeat(8) };
            unsafe { attach_drag_preview(&data, &sample, 96) };

            // Verify dropping onto a real Windows Shell folder target with DROPEFFECT_COPY copies silently and keeps source.
            unsafe {
                let dst_item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(dst_dir.as_path()), None).unwrap();
                let folder: IShellFolder = dst_item.BindToHandler(None, &BHID_SFObject).unwrap();
                let target: IDropTarget = folder.CreateViewObject(HWND::default()).unwrap();
                let mut effect = DROPEFFECT_COPY;
                let pt = POINTL { x: 0, y: 0 };
                target.DragEnter(&data, MODIFIERKEYS_FLAGS(0), pt, &mut effect).unwrap();
                assert_eq!(effect, DROPEFFECT_COPY);
                let mut drop_eff = DROPEFFECT_COPY;
                target.Drop(&data, MODIFIERKEYS_FLAGS(0), pt, &mut drop_eff).unwrap();
            }
        }

        let copied = dst_dir.join("テスト 画像.png");
        assert!(src_file.is_file(), "source file must remain untouched (copy, not move)");
        assert_eq!(std::fs::read(&copied).expect("copied file must exist"), payload);

        let _ = std::fs::remove_dir_all(&base);
        unsafe { OleUninitialize() };
    }
}
