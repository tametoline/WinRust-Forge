//! WIC image saving (PNG / JPEG / BMP / TIFF / GIF), Save As dialog, high-quality resize, and dark Resize dialog.
use crate::{decode, wide};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use windows::{
    Win32::{
        Foundation::GENERIC_WRITE,
        Graphics::Imaging::*,
        System::{Com::StructuredStorage::PROPBAG2, Variant::VARIANT},
    },
    core::{GUID, HSTRING, PWSTR},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{
        Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
        Gdi::*,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Controls::Dialogs::{GetSaveFileNameW, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW},
        Input::KeyboardAndMouse::{EnableWindow, VK_ESCAPE},
        WindowsAndMessaging::*,
    },
};
use winrust_common::t;

/// Output container formats supported natively by WIC encoders.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SaveFormat {
    Png,
    Jpeg,
    Bmp,
    Tiff,
    Gif,
}

impl SaveFormat {
    pub(crate) fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "png" => Some(Self::Png),
            "jpg" | "jpeg" | "jpe" => Some(Self::Jpeg),
            "bmp" => Some(Self::Bmp),
            "tif" | "tiff" => Some(Self::Tiff),
            "gif" => Some(Self::Gif),
            _ => None,
        }
    }

    pub(crate) fn from_filter_index(idx: u32) -> Self {
        match idx {
            2 => Self::Jpeg,
            3 => Self::Bmp,
            4 => Self::Tiff,
            _ => Self::Png,
        }
    }

    pub(crate) fn filter_index(self) -> u32 {
        match self {
            Self::Png => 1,
            Self::Jpeg => 2,
            Self::Bmp => 3,
            Self::Tiff => 4,
            Self::Gif => 1,
        }
    }

    pub(crate) fn ext(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Bmp => "bmp",
            Self::Tiff => "tif",
            Self::Gif => "gif",
        }
    }

    fn guid(self) -> GUID {
        match self {
            Self::Png => GUID_ContainerFormatPng,
            Self::Jpeg => GUID_ContainerFormatJpeg,
            Self::Bmp => GUID_ContainerFormatBmp,
            Self::Tiff => GUID_ContainerFormatTiff,
            Self::Gif => GUID_ContainerFormatGif,
        }
    }
}

/// Returns `true` if `path` uses a format WIC can safely overwrite in place (RAW formats like DNG return `false`).
pub(crate) fn is_overwritable(path: &Path) -> bool {
    matches!(SaveFormat::from_path(path), Some(SaveFormat::Png | SaveFormat::Jpeg | SaveFormat::Bmp | SaveFormat::Tiff))
}

/// Saves `img` (top-down 32bpp BGRA) to `path` via WIC atomically (write temp file in same dir, then replace).
/// `jpeg_quality` is `0.01..=1.0` (used only for JPEG).
pub(crate) fn save_img(path: &Path, img: &decode::Img, jpeg_quality: f32) -> Result<(), String> {
    if img.w <= 0 || img.h <= 0 {
        return Err("Invalid image dimensions".into());
    }
    let fmt = SaveFormat::from_path(path).unwrap_or(SaveFormat::Png);
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let stem = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "image".into());
    let tmp = parent.join(format!(".{stem}.winrust-tmp-{}.{}", std::process::id(), fmt.ext()));

    let res = encode_to_path(&tmp, img, fmt, jpeg_quality);
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // Atomic replacement on the same volume via MoveFileExW(MOVEFILE_REPLACE_EXISTING).
    let src_w = wide(&tmp.to_string_lossy());
    let dst_w = wide(&path.to_string_lossy());
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    if unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) } == 0 {
        let err = std::io::Error::last_os_error();
        let _ = std::fs::remove_file(&tmp);
        return Err(err.to_string());
    }
    Ok(())
}

fn encode_to_path(path: &Path, img: &decode::Img, fmt: SaveFormat, jpeg_quality: f32) -> Result<(), String> {
    unsafe {
        let f = decode::create_factory().map_err(|e| e.to_string())?;
        let stream = f.CreateStream().map_err(|e| e.to_string())?;
        stream
            .InitializeFromFilename(&HSTRING::from(path.as_os_str()), GENERIC_WRITE.0)
            .map_err(|e| e.to_string())?;
        let encoder = f.CreateEncoder(&fmt.guid(), null()).map_err(|e| e.to_string())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache).map_err(|e| e.to_string())?;
        let mut frame: Option<IWICBitmapFrameEncode> = None;
        let mut props = None;
        encoder.CreateNewFrame(&mut frame, &mut props).map_err(|e| e.to_string())?;
        let frame = frame.ok_or_else(|| "WIC CreateNewFrame returned null".to_string())?;
        if fmt == SaveFormat::Jpeg
            && let Some(bag) = props.as_ref()
        {
            let mut key = wide("ImageQuality");
            let opt = PROPBAG2 { pstrName: PWSTR(key.as_mut_ptr()), ..Default::default() };
            let val = VARIANT::from(jpeg_quality.clamp(0.1, 1.0));
            let _ = bag.Write(1, &opt, &val);
        }
        frame.Initialize(props.as_ref()).map_err(|e| e.to_string())?;
        frame.SetSize(img.w as u32, img.h as u32).map_err(|e| e.to_string())?;
        let mut pix_fmt = if fmt == SaveFormat::Jpeg || fmt == SaveFormat::Bmp {
            GUID_WICPixelFormat24bppBGR
        } else {
            GUID_WICPixelFormat32bppBGRA
        };
        frame.SetPixelFormat(&mut pix_fmt).map_err(|e| e.to_string())?;
        let src_bmp = f
            .CreateBitmapFromMemory(
                img.w as u32,
                img.h as u32,
                &GUID_WICPixelFormat32bppBGRA,
                img.w as u32 * 4,
                &img.bgra,
            )
            .map_err(|e| e.to_string())?;
        if pix_fmt == GUID_WICPixelFormat32bppBGRA {
            frame.WriteSource(&src_bmp, null()).map_err(|e| e.to_string())?;
        } else {
            let conv = f.CreateFormatConverter().map_err(|e| e.to_string())?;
            conv.Initialize(&src_bmp, &pix_fmt, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeMedianCut)
                .map_err(|e| e.to_string())?;
            frame.WriteSource(&conv, null()).map_err(|e| e.to_string())?;
        }
        frame.Commit().map_err(|e| e.to_string())?;
        encoder.Commit().map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// Resizes `img` to `(new_w, new_h)` using WIC's high-quality cubic scaler.
pub(crate) fn resize_img(img: &decode::Img, new_w: i32, new_h: i32) -> Result<decode::Img, String> {
    if new_w <= 0 || new_h <= 0 || (new_w as u64) * (new_h as u64) > decode::MAX_PIXELS {
        return Err("Invalid resize dimensions".into());
    }
    if new_w == img.w && new_h == img.h {
        return Ok(decode::Img { w: img.w, h: img.h, bgra: img.bgra.clone() });
    }
    let f = decode::create_factory().map_err(|e| e.to_string())?;
    let bgra = decode::scaled_rect_with_factory(&f, img, 0, 0, img.w, img.h, new_w, new_h)
        .ok_or_else(|| "WIC resize failed".to_string())?;
    Ok(decode::Img { w: new_w, h: new_h, bgra })
}

/// Suggests a default Save As path derived from `orig` (e.g. `photo_edited.png` or `photo.png`).
pub(crate) fn suggested_copy_path(orig: &Path, suffix: &str, force_fmt: Option<SaveFormat>) -> PathBuf {
    let fmt = force_fmt.or_else(|| SaveFormat::from_path(orig)).unwrap_or(SaveFormat::Png);
    let stem = orig.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "image".into());
    let parent = orig.parent().unwrap_or_else(|| Path::new(""));
    parent.join(format!("{stem}{suffix}.{}", fmt.ext()))
}

/// Opens the native Windows Save As dialog prefilled with `suggested`, returning `(chosen_path, chosen_format)`.
pub(crate) fn save_as_dialog(hwnd: HWND, suggested: &Path) -> Option<(PathBuf, SaveFormat)> {
    let default_fmt = SaveFormat::from_path(suggested).unwrap_or(SaveFormat::Png);
    let filter_str = "PNG (*.png)\0*.png\0JPEG (*.jpg;*.jpeg)\0*.jpg;*.jpeg\0BMP (*.bmp)\0*.bmp\0TIFF (*.tif;*.tiff)\0*.tif;*.tiff\0\0";
    let filter: Vec<u16> = filter_str.encode_utf16().collect();
    let mut file_buf = [0u16; 1024];
    let fname = suggested.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "image.png".into());
    for (dst, src) in file_buf.iter_mut().zip(fname.encode_utf16()) {
        *dst = src;
    }
    let init_dir = suggested.parent().filter(|p| p.is_dir()).map(|p| wide(&p.to_string_lossy()));
    let def_ext = wide(default_fmt.ext());
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = hwnd;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.nFilterIndex = default_fmt.filter_index();
    ofn.lpstrFile = file_buf.as_mut_ptr();
    ofn.nMaxFile = file_buf.len() as u32;
    ofn.lpstrInitialDir = init_dir.as_ref().map_or(null(), |d| d.as_ptr());
    ofn.lpstrDefExt = def_ext.as_ptr();
    ofn.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    if unsafe { GetSaveFileNameW(&mut ofn) } == 0 {
        return None;
    }
    let len = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
    let mut path = PathBuf::from(String::from_utf16_lossy(&file_buf[..len]));
    let fmt = SaveFormat::from_path(&path).unwrap_or_else(|| {
        let f = SaveFormat::from_filter_index(ofn.nFilterIndex);
        path.set_extension(f.ext());
        f
    });
    Some((path, fmt))
}

/// Outcome of the dark "Resize Image" modal dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResizeAction {
    SaveCopy { w: i32, h: i32, fmt: SaveFormat, quality: u8 },
    CopyClipboard { w: i32, h: i32 },
}

const ID_UNIT_PX: i32 = 101;
const ID_UNIT_PCT: i32 = 102;
const ID_EDIT_W: i32 = 103;
const ID_EDIT_H: i32 = 104;
const ID_CHK_LOCK: i32 = 105;
const ID_FMT_COMBO: i32 = 106;
const ID_EDIT_QUAL: i32 = 107;
const ID_BTN_SAVE: i32 = 108;
const ID_BTN_COPY: i32 = 109;
const ID_BTN_CANCEL: i32 = 110;

struct ResizeDlg {
    orig_w: i32,
    orig_h: i32,
    by_percent: bool,
    lock_aspect: bool,
    updating: bool,
    result: Option<ResizeAction>,
    bg_brush: HBRUSH,
    edit_brush: HBRUSH,
    done: bool,
}

thread_local! {
    static RESIZE_DLG: RefCell<Option<ResizeDlg>> = const { RefCell::new(None) };
}

fn read_edit_i32(hwnd: HWND, id: i32) -> Option<i32> {
    let mut buf = [0u16; 32];
    let n = unsafe { GetDlgItemTextW(hwnd, id, buf.as_mut_ptr(), buf.len() as i32) } as usize;
    String::from_utf16_lossy(&buf[..n]).trim().parse::<i32>().ok()
}

fn write_edit_i32(hwnd: HWND, id: i32, val: i32) {
    unsafe { SetDlgItemTextW(hwnd, id, wide(&val.to_string()).as_ptr()) };
}

fn current_dims(hwnd: HWND, d: &ResizeDlg) -> Option<(i32, i32)> {
    let wv = read_edit_i32(hwnd, ID_EDIT_W)?;
    let hv = read_edit_i32(hwnd, ID_EDIT_H)?;
    if wv <= 0 || hv <= 0 {
        return None;
    }
    let (w, h) = if d.by_percent {
        (((d.orig_w as f64 * wv as f64 / 100.0).round() as i32).max(1), ((d.orig_h as f64 * hv as f64 / 100.0).round() as i32).max(1))
    } else {
        (wv, hv)
    };
    ((w as u64) * (h as u64) <= decode::MAX_PIXELS).then_some((w, h))
}

unsafe extern "system" fn resize_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    const BG: u32 = 0x0024_2222;
    const EDIT_BG: u32 = 0x0034_3232;
    const FG: u32 = 0x00F2_F2F2;
    unsafe {
        match msg {
            WM_CTLCOLORSTATIC | WM_CTLCOLORDLG => {
                SetTextColor(wp as HDC, FG);
                SetBkColor(wp as HDC, BG);
                return RESIZE_DLG.with_borrow(|d| d.as_ref().map_or(null_mut(), |s| s.bg_brush)) as LRESULT;
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
                SetTextColor(wp as HDC, FG);
                SetBkColor(wp as HDC, EDIT_BG);
                return RESIZE_DLG.with_borrow(|d| d.as_ref().map_or(null_mut(), |s| s.edit_brush)) as LRESULT;
            }
            WM_COMMAND => {
                let id = (wp & 0xFFFF) as i32;
                let code = ((wp >> 16) & 0xFFFF) as u32;
                match (id, code) {
                    (ID_UNIT_PX, BN_CLICKED) | (ID_UNIT_PCT, BN_CLICKED) => {
                        RESIZE_DLG.with_borrow_mut(|slot| {
                            let Some(d) = slot.as_mut() else { return };
                            let want_pct = id == ID_UNIT_PCT;
                            if d.by_percent == want_pct { return; }
                            let cur = current_dims(hwnd, d).unwrap_or((d.orig_w, d.orig_h));
                            d.by_percent = want_pct;
                            d.updating = true;
                            if want_pct {
                                write_edit_i32(hwnd, ID_EDIT_W, ((cur.0 as f64 * 100.0 / d.orig_w as f64).round() as i32).max(1));
                                write_edit_i32(hwnd, ID_EDIT_H, ((cur.1 as f64 * 100.0 / d.orig_h as f64).round() as i32).max(1));
                            } else {
                                write_edit_i32(hwnd, ID_EDIT_W, cur.0);
                                write_edit_i32(hwnd, ID_EDIT_H, cur.1);
                            }
                            d.updating = false;
                        });
                    }
                    (ID_CHK_LOCK, BN_CLICKED) => {
                        let checked = SendDlgItemMessageW(hwnd, ID_CHK_LOCK, BM_GETCHECK, 0, 0) != 0;
                        RESIZE_DLG.with_borrow_mut(|slot| {
                            let Some(d) = slot.as_mut() else { return };
                            d.lock_aspect = checked;
                            if checked && let Some(wv) = read_edit_i32(hwnd, ID_EDIT_W) && wv > 0 {
                                d.updating = true;
                                let hv = if d.by_percent { wv } else { ((wv as f64 * d.orig_h as f64 / d.orig_w as f64).round() as i32).max(1) };
                                write_edit_i32(hwnd, ID_EDIT_H, hv);
                                d.updating = false;
                            }
                        });
                    }
                    (ID_EDIT_W, EN_CHANGE) | (ID_EDIT_H, EN_CHANGE) => {
                        RESIZE_DLG.with_borrow_mut(|slot| {
                            let Some(d) = slot.as_mut() else { return };
                            if d.updating || !d.lock_aspect { return; }
                            d.updating = true;
                            if id == ID_EDIT_W {
                                if let Some(wv) = read_edit_i32(hwnd, ID_EDIT_W) && wv > 0 {
                                    let hv = if d.by_percent { wv } else { ((wv as f64 * d.orig_h as f64 / d.orig_w as f64).round() as i32).max(1) };
                                    write_edit_i32(hwnd, ID_EDIT_H, hv);
                                }
                            } else if let Some(hv) = read_edit_i32(hwnd, ID_EDIT_H) && hv > 0 {
                                let wv = if d.by_percent { hv } else { ((hv as f64 * d.orig_w as f64 / d.orig_h as f64).round() as i32).max(1) };
                                write_edit_i32(hwnd, ID_EDIT_W, wv);
                            }
                            d.updating = false;
                        });
                    }
                    (ID_BTN_SAVE, BN_CLICKED) | (ID_BTN_COPY, BN_CLICKED) => {
                        let sel = SendDlgItemMessageW(hwnd, ID_FMT_COMBO, CB_GETCURSEL, 0, 0) as i32;
                        let fmt = match sel {
                            1 => SaveFormat::Jpeg,
                            2 => SaveFormat::Bmp,
                            3 => SaveFormat::Tiff,
                            _ => SaveFormat::Png,
                        };
                        let qual = read_edit_i32(hwnd, ID_EDIT_QUAL).unwrap_or(92).clamp(10, 100) as u8;
                        let ok = RESIZE_DLG.with_borrow_mut(|slot| {
                            let Some(d) = slot.as_mut() else { return false };
                            let Some((w, h)) = current_dims(hwnd, d) else { return false };
                            d.result = Some(if id == ID_BTN_COPY {
                                ResizeAction::CopyClipboard { w, h }
                            } else {
                                ResizeAction::SaveCopy { w, h, fmt, quality: qual }
                            });
                            d.done = true;
                            true
                        });
                        if ok {
                            DestroyWindow(hwnd);
                        } else {
                            let msg = t!("Введите корректный размер (в пикселях > 0).", "Enter valid dimensions (> 0).", ja: "正しい幅・高さを入力してください。");
                            MessageBoxW(hwnd, wide(msg).as_ptr(), wide("PhotoView").as_ptr(), MB_OK | MB_ICONWARNING);
                        }
                    }
                    (ID_BTN_CANCEL, BN_CLICKED) => {
                        RESIZE_DLG.with_borrow_mut(|slot| if let Some(d) = slot.as_mut() { d.done = true; });
                        DestroyWindow(hwnd);
                    }
                    _ => {}
                }
                return 0;
            }
            WM_CLOSE => {
                RESIZE_DLG.with_borrow_mut(|slot| if let Some(d) = slot.as_mut() { d.done = true; });
                DestroyWindow(hwnd);
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

/// Shows the dark "画像のサイズ変更" modal dialog centered over `owner`.
pub(crate) fn resize_dialog(owner: HWND, orig_w: i32, orig_h: i32, default_fmt: SaveFormat, dpi: i32) -> Option<ResizeAction> {
    let sc = |v: i32| v * dpi.max(96) / 96;
    unsafe {
        let inst = GetModuleHandleW(null());
        let cls = wide("WinRustPhotoResizeDlg");
        let bg_brush = CreateSolidBrush(0x0024_2222);
        let edit_brush = CreateSolidBrush(0x0034_3232);
        let font = CreateFontW(-sc(14), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide(winrust_common::style::sans_face()).as_ptr());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(resize_proc),
            hInstance: inst,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: bg_brush,
            lpszClassName: cls.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);

        RESIZE_DLG.replace(Some(ResizeDlg {
            orig_w,
            orig_h,
            by_percent: false,
            lock_aspect: true,
            updating: true,
            result: None,
            bg_brush,
            edit_brush,
            done: false,
        }));

        let (dw, dh) = (sc(380), sc(310));
        let mut orc: RECT = std::mem::zeroed();
        GetWindowRect(owner, &mut orc);
        let x = orc.left + ((orc.right - orc.left) - dw) / 2;
        let y = orc.top + ((orc.bottom - orc.top) - dh) / 2;
        let title = t!("Изменение размера изображения", "Resize image", ja: "画像のサイズ変更");
        let dlg = CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            cls.as_ptr(),
            wide(title).as_ptr(),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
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
            RESIZE_DLG.replace(None);
            DeleteObject(bg_brush as _);
            DeleteObject(edit_brush as _);
            DeleteObject(font as _);
            return None;
        }
        let dark: i32 = 1;
        DwmSetWindowAttribute(dlg, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, (&raw const dark).cast(), size_of::<i32>() as u32);

        let add = |class: &str, text: &str, style: u32, ex: u32, x: i32, y: i32, w: i32, h: i32, id: i32| -> HWND {
            let ctrl = CreateWindowExW(ex, wide(class).as_ptr(), wide(text).as_ptr(), WS_CHILD | WS_VISIBLE | style, sc(x), sc(y), sc(w), sc(h), dlg, id as isize as HMENU, inst, null());
            SendMessageW(ctrl, WM_SETFONT, font as usize, 1);
            ctrl
        };

        let unit_lbl = t!("Единицы:", "Define by:", ja: "単位:");
        add("STATIC", unit_lbl, 0, 0, 20, 18, 90, 22, 0);
        let r_px = add("BUTTON", t!("Пиксели", "Pixels", ja: "ピクセル"), BS_AUTORADIOBUTTON as u32 | WS_GROUP, 0, 120, 16, 100, 24, ID_UNIT_PX);
        add("BUTTON", t!("Проценты", "Percentage", ja: "パーセント"), BS_AUTORADIOBUTTON as u32, 0, 230, 16, 110, 24, ID_UNIT_PCT);
        SendMessageW(r_px, BM_SETCHECK, 1, 0);

        add("STATIC", t!("Ширина:", "Width:", ja: "幅:"), 0, 0, 20, 56, 90, 22, 0);
        add("EDIT", &orig_w.to_string(), ES_NUMBER as u32 | WS_TABSTOP | WS_BORDER, 0, 120, 52, 110, 26, ID_EDIT_W);
        add("STATIC", &format!("({orig_w})"), 0, 0, 240, 56, 100, 22, 0);

        add("STATIC", t!("Высота:", "Height:", ja: "高さ:"), 0, 0, 20, 94, 90, 22, 0);
        add("EDIT", &orig_h.to_string(), ES_NUMBER as u32 | WS_TABSTOP | WS_BORDER, 0, 120, 90, 110, 26, ID_EDIT_H);
        add("STATIC", &format!("({orig_h})"), 0, 0, 240, 94, 100, 22, 0);

        let chk = add("BUTTON", t!("Сохранять пропорции", "Maintain aspect ratio", ja: "縦横比を維持する"), BS_AUTOCHECKBOX as u32 | WS_TABSTOP, 0, 120, 126, 220, 24, ID_CHK_LOCK);
        SendMessageW(chk, BM_SETCHECK, 1, 0);

        add("STATIC", t!("Формат:", "File type:", ja: "ファイル形式:"), 0, 0, 20, 162, 95, 22, 0);
        let combo = add("COMBOBOX", "", CBS_DROPDOWNLIST as u32 | WS_TABSTOP, 0, 120, 158, 110, 120, ID_FMT_COMBO);
        for item in ["PNG", "JPEG", "BMP", "TIFF"] {
            SendMessageW(combo, CB_ADDSTRING, 0, wide(item).as_ptr() as isize);
        }
        let fmt_idx = match default_fmt {
            SaveFormat::Jpeg => 1,
            SaveFormat::Bmp => 2,
            SaveFormat::Tiff => 3,
            _ => 0,
        };
        SendMessageW(combo, CB_SETCURSEL, fmt_idx, 0);

        add("STATIC", t!("Качество JPG:", "JPG quality:", ja: "JPG 品質:"), 0, 0, 20, 198, 95, 22, 0);
        add("EDIT", "92", ES_NUMBER as u32 | WS_TABSTOP | WS_BORDER, 0, 120, 194, 60, 26, ID_EDIT_QUAL);
        add("STATIC", "% (10-100)", 0, 0, 188, 198, 120, 22, 0);

        add("BUTTON", t!("Сохранить…", "Save…", ja: "保存…"), BS_DEFPUSHBUTTON as u32 | WS_TABSTOP, 0, 20, 236, 108, 30, ID_BTN_SAVE);
        add("BUTTON", t!("Копировать", "Copy", ja: "コピー"), BS_PUSHBUTTON as u32 | WS_TABSTOP, 0, 136, 236, 108, 30, ID_BTN_COPY);
        add("BUTTON", t!("Отмена", "Cancel", ja: "キャンセル"), BS_PUSHBUTTON as u32 | WS_TABSTOP, 0, 252, 236, 98, 30, ID_BTN_CANCEL);

        RESIZE_DLG.with_borrow_mut(|slot| if let Some(d) = slot.as_mut() { d.updating = false; });

        EnableWindow(owner, 0);
        let mut m: MSG = std::mem::zeroed();
        while !RESIZE_DLG.with_borrow(|d| d.as_ref().is_none_or(|s| s.done)) && GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            if m.message == WM_KEYDOWN && m.wParam == VK_ESCAPE as usize {
                SendMessageW(dlg, WM_CLOSE, 0, 0);
                continue;
            }
            if IsDialogMessageW(dlg, &m) == 0 {
                TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        }
        EnableWindow(owner, 1);
        SetForegroundWindow(owner);
        let result = RESIZE_DLG.replace(None).and_then(|d| d.result);
        DeleteObject(bg_brush as _);
        DeleteObject(edit_brush as _);
        DeleteObject(font as _);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_and_reload_png_and_jpeg_roundtrip() {
        decode::com_init();
        let (w, h) = (32, 24);
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let o = ((y * w + x) * 4) as usize;
                bgra[o..o + 4].copy_from_slice(&[20, 140, 220, 255]);
            }
        }
        let img = decode::Img { w, h, bgra };
        let dir = std::env::temp_dir();
        let png_path = dir.join(format!("photoview-enc-{}.png", std::process::id()));
        let jpg_path = dir.join(format!("photoview-enc-{}.jpg", std::process::id()));

        save_img(&png_path, &img, 0.92).expect("save png");
        let loaded_png = decode::decode(png_path.to_str().unwrap(), [0, 0, 0]).expect("decode png");
        assert_eq!((loaded_png.w, loaded_png.h), (w, h));
        assert_eq!(&loaded_png.bgra[..4], &[20, 140, 220, 255]);

        save_img(&jpg_path, &img, 0.95).expect("save jpg");
        let loaded_jpg = decode::decode(jpg_path.to_str().unwrap(), [0, 0, 0]).expect("decode jpg");
        assert_eq!((loaded_jpg.w, loaded_jpg.h), (w, h));
        for c in 0..3 {
            assert!(loaded_jpg.bgra[c].abs_diff([20u8, 140, 220][c]) <= 4);
        }

        let resized = resize_img(&img, 16, 12).expect("resize");
        assert_eq!((resized.w, resized.h), (16, 12));

        let _ = std::fs::remove_file(png_path);
        let _ = std::fs::remove_file(jpg_path);
    }

    #[test]
    fn suggested_copy_path_handles_raw_and_standard_extensions() {
        assert_eq!(suggested_copy_path(Path::new(r"C:\Photos\DSCF6002.dng"), "_edited", None), PathBuf::from(r"C:\Photos\DSCF6002_edited.png"));
        assert_eq!(suggested_copy_path(Path::new(r"C:\Photos\cat.jpg"), "_edited", None), PathBuf::from(r"C:\Photos\cat_edited.jpg"));
        assert!(!is_overwritable(Path::new(r"C:\Photos\DSCF6002.dng")));
        assert!(is_overwritable(Path::new(r"C:\Photos\cat.png")));
    }
}
