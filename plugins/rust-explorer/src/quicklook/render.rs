//! Off-thread decoders for Quick Look: WIC images (with EXIF orientation), WinRT PDF pages
//! (`Windows.Data.Pdf`), Shell audio metadata & cover art, and UTF-8 / UTF-16 / Shift-JIS text files.
#![allow(unsafe_op_in_unsafe_fn)]
use std::{
    fs,
    path::Path,
};
use windows::{
    Data::Pdf::{PdfDocument, PdfPageRenderOptions},
    Storage::{
        StorageFile,
        Streams::{DataReader, InMemoryRandomAccessStream},
    },
    Win32::{
        Foundation::SIZE,
        Graphics::Imaging::*,
        System::{
            Com::{
                COINIT_APARTMENTTHREADED, CLSCTX_INPROC_SERVER, CoCreateInstance, CoInitializeEx, CoUninitialize,
                StructuredStorage::{PROPVARIANT, PropVariantClear},
            },
            Variant::{VT_BSTR, VT_LPWSTR, VT_UI2, VT_UI4, VT_VECTOR},
            WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
        },
        UI::Shell::{
            IShellItemImageFactory, SHCreateItemFromParsingName,
            SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY, SIIGBF_THUMBNAILONLY,
            PropertiesSystem::{GPS_DEFAULT, IPropertyStore, SHGetPropertyStoreFromParsingName},
        },
    },
    core::{GUID, HSTRING, Interface, PCWSTR},
};
use windows_sys::Win32::{
    Graphics::Gdi::{
        BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
        DeleteObject, GetDIBits, GetObjectW, HBITMAP, HGDIOBJ,
    },
    Globalization::{MB_ERR_INVALID_CHARS, MultiByteToWideChar},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Image,
    Video,
    Audio,
    Pdf,
    Text,
    Info,
}

/// Classifies a path into its Quick Look preview kind by extension (folders always map to `Info`).
pub(crate) fn classify(path: &Path, is_dir: bool) -> Kind {
    if is_dir {
        return Kind::Info;
    }
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return Kind::Info;
    };
    let e = ext.to_ascii_lowercase();
    match e.as_str() {
        "jpg" | "jpeg" | "jfif" | "png" | "bmp" | "gif" | "webp" | "tif" | "tiff" | "heic" | "heif" | "avif" | "ico"
        | "dng" | "raf" | "cr2" | "cr3" | "nef" | "arw" | "orf" | "rw2" => Kind::Image,
        "mp4" | "mkv" | "webm" | "mov" | "avi" | "wmv" | "m4v" | "mpg" | "mpeg" | "ts" | "m2ts" | "flv" | "3gp" => Kind::Video,
        "mp3" | "wav" | "flac" | "m4a" | "aac" | "ogg" | "opus" | "wma" | "aiff" | "aif" | "alac" | "mid" | "midi" => Kind::Audio,
        "pdf" => Kind::Pdf,
        "txt" | "md" | "markdown" | "json" | "toml" | "yaml" | "yml" | "xml" | "html" | "htm" | "css" | "js" | "jsx"
        | "tsx" | "rs" | "py" | "c" | "h" | "cpp" | "hpp" | "cs" | "java" | "go" | "rb" | "php" | "sql" | "sh"
        | "bash" | "ps1" | "bat" | "cmd" | "ini" | "cfg" | "conf" | "log" | "csv" | "tsv" | "env" | "gitignore"
        | "dockerfile" | "makefile" | "cmake" => Kind::Text,
        _ => Kind::Info,
    }
}

/// Top-down 32-bpp BGRA pixel buffer ready for fast GDI `StretchDIBits`.
#[derive(Clone)]
pub(crate) struct DecodedBitmap {
    pub(crate) w: u32,
    pub(crate) h: u32,
    pub(crate) orig_w: u32,
    pub(crate) orig_h: u32,
    pub(crate) px: Vec<u8>, // BGRA, premultiplied over bg
}

#[derive(Clone)]
pub(crate) struct AudioInfo {
    pub(crate) title: String,
    pub(crate) artist: String,
    pub(crate) album: String,
    pub(crate) cover: Option<DecodedBitmap>,
}

#[derive(Clone)]
pub(crate) struct PdfPageData {
    pub(crate) page: u32,
    pub(crate) total_pages: u32,
    pub(crate) bmp: DecodedBitmap,
}

#[derive(Clone)]
pub(crate) struct TextData {
    pub(crate) lines: Vec<String>,
    pub(crate) truncated: bool,
}

#[derive(Clone)]
pub(crate) struct InfoData {
    pub(crate) icon: Option<DecodedBitmap>,
    pub(crate) kind_label: String,
    pub(crate) size_text: String,
    pub(crate) modified_text: String,
}

pub(crate) enum Payload {
    Image(Result<DecodedBitmap, String>),
    Pdf(Result<PdfPageData, String>),
    Audio(AudioInfo),
    VideoFallback(Option<DecodedBitmap>),
    Text(Result<TextData, String>),
    Info(InfoData),
}

struct ComStaGuard(bool);
impl ComStaGuard {
    fn enter() -> Self {
        let ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
        Self(ok)
    }
}
impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

struct WinRtGuard(bool);
impl WinRtGuard {
    fn enter() -> Self {
        let ok = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
        Self(ok)
    }
}
impl Drop for WinRtGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { RoUninitialize() };
        }
    }
}

fn wide_z(s: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.as_os_str().encode_wide().chain([0]).collect()
}

/// Converts a WIC bitmap frame into a top-down 32bpp BGRA `DecodedBitmap`, optionally downscaling to `max_edge`,
/// applying EXIF orientation, and compositing alpha over `bg_bgr`.
unsafe fn wic_source_to_bitmap(
    factory: &IWICImagingFactory,
    frame: &IWICBitmapFrameDecode,
    max_edge: u32,
    bg_bgr: [u8; 3],
    apply_exif: bool,
) -> windows::core::Result<DecodedBitmap> {
    let (mut orig_w, mut orig_h) = (0u32, 0u32);
    frame.GetSize(&mut orig_w, &mut orig_h)?;
    if orig_w == 0 || orig_h == 0 {
        return Err(windows::core::Error::from_hresult(windows::core::HRESULT(-1)));
    }

    // Optional EXIF orientation (values 2..=8).
    let mut source: IWICBitmapSource = frame.cast()?;
    if apply_exif {
        if let Ok(reader) = frame.GetMetadataQueryReader() {
            let mut pv = PROPVARIANT::default();
            let q = HSTRING::from("/app1/ifd/{ushort=274}");
            let ok = reader.GetMetadataByName(&q, &mut pv).is_ok()
                || reader.GetMetadataByName(&HSTRING::from("/ifd/{ushort=274}"), &mut pv).is_ok();
            if ok {
                let vt = pv.Anonymous.Anonymous.vt;
                let orient = if vt == VT_UI2 {
                    pv.Anonymous.Anonymous.Anonymous.uiVal
                } else if vt == VT_UI4 {
                    pv.Anonymous.Anonymous.Anonymous.ulVal as u16
                } else {
                    1
                };
                let _ = PropVariantClear(&mut pv);
                let flip_opt = match orient {
                    2 => Some(WICBitmapTransformFlipHorizontal),
                    3 => Some(WICBitmapTransformRotate180),
                    4 => Some(WICBitmapTransformFlipVertical),
                    5 => Some(WICBitmapTransformOptions(WICBitmapTransformRotate90.0 | WICBitmapTransformFlipHorizontal.0)),
                    6 => Some(WICBitmapTransformRotate90),
                    7 => Some(WICBitmapTransformOptions(WICBitmapTransformRotate270.0 | WICBitmapTransformFlipHorizontal.0)),
                    8 => Some(WICBitmapTransformRotate270),
                    _ => None,
                };
                if let Some(opt) = flip_opt {
                    if let Ok(rot) = factory.CreateBitmapFlipRotator() {
                        if rot.Initialize(&source, opt).is_ok() {
                            if matches!(orient, 5..=8) {
                                std::mem::swap(&mut orig_w, &mut orig_h);
                            }
                            source = rot.cast()?;
                        }
                    }
                }
            }
        }
    }

    let (mut w, mut h) = (orig_w, orig_h);
    if max_edge > 0 && (w > max_edge || h > max_edge) {
        let scale = (max_edge as f64 / w.max(h) as f64).min(1.0);
        w = ((w as f64 * scale).round() as u32).max(1);
        h = ((h as f64 * scale).round() as u32).max(1);
        if let Ok(scaler) = factory.CreateBitmapScaler() {
            if scaler.Initialize(&source, w, h, WICBitmapInterpolationModeFant).is_ok() {
                source = scaler.cast()?;
            } else {
                w = orig_w;
                h = orig_h;
            }
        } else {
            w = orig_w;
            h = orig_h;
        }
    }

    let conv = factory.CreateFormatConverter()?;
    conv.Initialize(
        &source,
        &GUID_WICPixelFormat32bppPBGRA,
        WICBitmapDitherTypeNone,
        None,
        0.0,
        WICBitmapPaletteTypeCustom,
    )?;
    let stride = w.checked_mul(4).ok_or_else(|| windows::core::Error::from_hresult(windows::core::HRESULT(-1)))?;
    let total = (stride as usize).checked_mul(h as usize).ok_or_else(|| windows::core::Error::from_hresult(windows::core::HRESULT(-1)))?;
    let mut px = vec![0u8; total];
    conv.CopyPixels(std::ptr::null(), stride, &mut px)?;

    // Composite premultiplied BGRA over opaque canvas color so transparent PNGs/WebPs/PDFs look clean.
    for chunk in px.chunks_exact_mut(4) {
        let a = chunk[3] as u32;
        if a < 255 {
            let inv = 255 - a;
            chunk[0] = (chunk[0] as u32 + (bg_bgr[0] as u32 * inv + 127) / 255).min(255) as u8;
            chunk[1] = (chunk[1] as u32 + (bg_bgr[1] as u32 * inv + 127) / 255).min(255) as u8;
            chunk[2] = (chunk[2] as u32 + (bg_bgr[2] as u32 * inv + 127) / 255).min(255) as u8;
            chunk[3] = 255;
        }
    }
    Ok(DecodedBitmap { w, h, orig_w, orig_h, px })
}

/// Decodes a picture via WIC (with Shell thumbnail fallback for exotic codecs).
pub(crate) fn decode_image(path: &Path, bg_bgr: [u8; 3]) -> Result<DecodedBitmap, String> {
    let _com = ComStaGuard::enter();
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let res = unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).map_err(|e| e.to_string())?;
        let wide = crate::jobs::long_path(&abs);
        let dec = factory.CreateDecoderFromFilename(
            PCWSTR(wide.as_ptr()),
            None,
            windows::Win32::Foundation::GENERIC_READ,
            WICDecodeMetadataCacheOnDemand,
        ).map_err(|e| e.to_string())?;
        let frame = dec.GetFrame(0).map_err(|e| e.to_string())?;
        wic_source_to_bitmap(&factory, &frame, 2560, bg_bgr, true).map_err(|e| e.to_string())
    };
    res.or_else(|e| shell_thumbnail(&abs, 1024, false, bg_bgr).ok_or(e))
}

/// Extracts a Shell thumbnail or icon as a `DecodedBitmap`.
pub(crate) fn shell_thumbnail(path: &Path, px_size: i32, icon_only: bool, bg_bgr: [u8; 3]) -> Option<DecodedBitmap> {
    let _com = ComStaGuard::enter();
    unsafe {
        let wide = wide_z(path);
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None).ok()?;
        let flags = if icon_only { SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK } else { SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK };
        let hbmp = factory.GetImage(SIZE { cx: px_size, cy: px_size }, flags).ok()?;
        let out = hbitmap_to_decoded(hbmp.0 as HBITMAP, bg_bgr);
        DeleteObject(hbmp.0 as HGDIOBJ);
        out
    }
}

unsafe fn hbitmap_to_decoded(hbmp: HBITMAP, bg_bgr: [u8; 3]) -> Option<DecodedBitmap> {
    let mut bm: BITMAP = std::mem::zeroed();
    if GetObjectW(hbmp as HGDIOBJ, size_of::<BITMAP>() as i32, &mut bm as *mut _ as _) == 0 {
        return None;
    }
    let (w, h) = (bm.bmWidth.max(0) as u32, bm.bmHeight.unsigned_abs());
    if w == 0 || h == 0 {
        return None;
    }
    let mut bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32), // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        },
        bmiColors: [std::mem::zeroed()],
    };
    let mut px = vec![0u8; (w as usize) * (h as usize) * 4];
    let dc = CreateCompatibleDC(std::ptr::null_mut());
    let got = GetDIBits(dc, hbmp, 0, h, px.as_mut_ptr().cast(), &mut bi, DIB_RGB_COLORS);
    DeleteDC(dc);
    if got == 0 {
        return None;
    }
    // Check if alpha channel is used at all (some Shell thumbnails have alpha = 0 everywhere).
    let has_alpha = px.chunks_exact(4).any(|c| c[3] != 0);
    if has_alpha {
        for c in px.chunks_exact_mut(4) {
            let a = c[3] as u32;
            if a < 255 {
                let inv = 255 - a;
                // Shell HBITMAPs are premultiplied BGRA.
                c[0] = (c[0] as u32 + (bg_bgr[0] as u32 * inv + 127) / 255).min(255) as u8;
                c[1] = (c[1] as u32 + (bg_bgr[1] as u32 * inv + 127) / 255).min(255) as u8;
                c[2] = (c[2] as u32 + (bg_bgr[2] as u32 * inv + 127) / 255).min(255) as u8;
                c[3] = 255;
            }
        }
    } else {
        for c in px.chunks_exact_mut(4) {
            c[3] = 255;
        }
    }
    Some(DecodedBitmap { w, h, orig_w: w, orig_h: h, px })
}

/// Renders one PDF page natively via Windows 11 WinRT `Windows.Data.Pdf.PdfDocument`.
pub(crate) fn render_pdf_page(path: &Path, page_idx: u32, target_width: u32) -> Result<PdfPageData, String> {
    let _rt = WinRtGuard::enter();
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let hpath = HSTRING::from(abs.as_os_str());
    let file = StorageFile::GetFileFromPathAsync(&hpath)
        .and_then(|op| op.join())
        .map_err(|e| format!("PDF open failed: {e}"))?;
    let doc = PdfDocument::LoadFromFileAsync(&file)
        .and_then(|op| op.join())
        .map_err(|e| format!("PDF load failed: {e}"))?;
    let total_pages = doc.PageCount().map_err(|e| e.to_string())?;
    if total_pages == 0 {
        return Err("PDF has no pages".into());
    }
    let idx = page_idx.min(total_pages - 1);
    let page = doc.GetPage(idx).map_err(|e| e.to_string())?;
    let stream = InMemoryRandomAccessStream::new().map_err(|e| e.to_string())?;
    let opts = PdfPageRenderOptions::new().map_err(|e| e.to_string())?;
    let desired_w = target_width.clamp(640, 2200);
    let _ = opts.SetDestinationWidth(desired_w);
    page.RenderWithOptionsToStreamAsync(&stream, &opts)
        .and_then(|op| op.join())
        .map_err(|e| format!("PDF render failed: {e}"))?;

    let size = stream.Size().map_err(|e| e.to_string())? as usize;
    if size == 0 || size > 64 * 1024 * 1024 {
        return Err("PDF rendered empty stream".into());
    }
    stream.Seek(0).map_err(|e| e.to_string())?;
    let input = stream.GetInputStreamAt(0).map_err(|e| e.to_string())?;
    let reader = DataReader::CreateDataReader(&input).map_err(|e| e.to_string())?;
    let loaded = reader.LoadAsync(size as u32).and_then(|op| op.join()).map_err(|e| e.to_string())? as usize;
    let mut bytes = vec![0u8; loaded];
    reader.ReadBytes(&mut bytes).map_err(|e| e.to_string())?;

    // Decode the rendered PNG stream with WIC onto a crisp white paper background.
    let bmp = unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).map_err(|e| e.to_string())?;
        let wic_stream = factory.CreateStream().map_err(|e| e.to_string())?;
        wic_stream.InitializeFromMemory(&bytes).map_err(|e| e.to_string())?;
        let dec = factory.CreateDecoderFromStream(&wic_stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).map_err(|e| e.to_string())?;
        let frame = dec.GetFrame(0).map_err(|e| e.to_string())?;
        wic_source_to_bitmap(&factory, &frame, 0, [255, 255, 255], false).map_err(|e| e.to_string())?
    };
    Ok(PdfPageData { page: idx, total_pages, bmp })
}

/// Reads Shell audio tags (Title, Artist, Album) and embedded album cover art.
pub(crate) fn load_audio_info(path: &Path, bg_bgr: [u8; 3]) -> AudioInfo {
    let _com = ComStaGuard::enter();
    let (mut title, mut artist, mut album) = (String::new(), String::new(), String::new());
    unsafe {
        let wide = wide_z(path);
        if let Ok(store) = SHGetPropertyStoreFromParsingName::<_, _, IPropertyStore>(PCWSTR(wide.as_ptr()), None, GPS_DEFAULT) {
            let read_prop = |fmtid: GUID, pid: u32| -> String {
                let key = windows::Win32::Foundation::PROPERTYKEY { fmtid, pid };
                let Ok(mut pv) = store.GetValue(&key) else { return String::new() };
                let vt = pv.Anonymous.Anonymous.vt;
                let out = if vt == VT_LPWSTR {
                    let p = pv.Anonymous.Anonymous.Anonymous.pwszVal;
                    if !p.is_null() { p.to_string().unwrap_or_default() } else { String::new() }
                } else if vt == VT_BSTR {
                    pv.Anonymous.Anonymous.Anonymous.bstrVal.to_string()
                } else if vt.0 == (VT_VECTOR.0 | VT_LPWSTR.0) {
                    let vec = pv.Anonymous.Anonymous.Anonymous.calpwstr;
                    if !vec.pElems.is_null() && vec.cElems > 0 {
                        let slice = std::slice::from_raw_parts(vec.pElems, vec.cElems as usize);
                        slice
                            .iter()
                            .filter(|p| !p.is_null())
                            .filter_map(|p| p.to_string().ok())
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(", ")
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                };
                let _ = PropVariantClear(&mut pv);
                out
            };
            // PKEY_Title = {F29F85E0-4FF9-1068-AB91-08002B27B3D9}, 2
            let fmt_summary = GUID::from_values(0xF29F85E0, 0x4FF9, 0x1068, [0xAB, 0x91, 0x08, 0x00, 0x2B, 0x27, 0xB3, 0xD9]);
            // PKEY_Music_Artist = {56A3372E-CE9C-11D2-9F0E-006097C686F6}, 2; AlbumTitle = 4
            let fmt_music = GUID::from_values(0x56A3372E, 0xCE9C, 0x11D2, [0x9F, 0x0E, 0x00, 0x60, 0x97, 0xC6, 0x86, 0xF6]);
            title = read_prop(fmt_summary, 2);
            artist = read_prop(fmt_music, 2);
            album = read_prop(fmt_music, 4);
        }
    }
    let cover = shell_thumbnail(path, 360, false, bg_bgr);
    AudioInfo { title, artist, album, cover }
}

/// Decodes raw bytes as UTF-8, UTF-16LE/BE (BOM), or Shift-JIS fallback (CP932) for Japanese Windows files.
pub(crate) fn decode_text_bytes(raw: &[u8]) -> String {
    if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE]) {
        let u16s: Vec<u16> = rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&u16s);
    }
    if let Some(rest) = raw.strip_prefix(&[0xFE, 0xFF]) {
        let u16s: Vec<u16> = rest.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&u16s);
    }
    let body = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
    if let Ok(s) = std::str::from_utf8(body) {
        return s.to_string();
    }
    // Fallback: Shift-JIS (code page 932) on Japanese systems, then lossy UTF-8.
    let len = body.len().min(i32::MAX as usize) as i32;
    let need = unsafe { MultiByteToWideChar(932, MB_ERR_INVALID_CHARS, body.as_ptr(), len, std::ptr::null_mut(), 0) };
    if need > 0 {
        let mut wide = vec![0u16; need as usize];
        let got = unsafe { MultiByteToWideChar(932, MB_ERR_INVALID_CHARS, body.as_ptr(), len, wide.as_mut_ptr(), need) };
        if got > 0 {
            return String::from_utf16_lossy(&wide[..got as usize]);
        }
    }
    String::from_utf8_lossy(body).into_owned()
}

pub(crate) fn load_text_preview(path: &Path) -> Result<TextData, String> {
    use std::io::Read;
    const MAX_BYTES: usize = 128 * 1024;
    let mut f = fs::File::open(path).map_err(|e| e.to_string())?;
    let meta_len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut buf = Vec::with_capacity((meta_len as usize).min(MAX_BYTES + 1));
    f.by_ref().take((MAX_BYTES + 1) as u64).read_to_end(&mut buf).map_err(|e| e.to_string())?;
    let truncated = buf.len() > MAX_BYTES;
    if truncated {
        buf.truncate(MAX_BYTES);
    }
    // Reject obvious binary blobs cleanly.
    if buf.iter().take(4096).filter(|&&b| b == 0).count() > 8 && !buf.starts_with(&[0xFF, 0xFE]) && !buf.starts_with(&[0xFE, 0xFF]) {
        return Err("Binary file".into());
    }
    let decoded = decode_text_bytes(&buf);
    let lines: Vec<String> = decoded
        .lines()
        .take(2000)
        .map(|l| l.replace('\t', "    "))
        .collect();
    Ok(TextData { lines, truncated })
}

pub(crate) fn load_info_card(path: &Path, bg_bgr: [u8; 3]) -> InfoData {
    let md = fs::metadata(path).ok();
    let is_dir = md.as_ref().is_some_and(|m| m.is_dir());
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
    let kind_label = crate::type_text(&name, is_dir);
    let size_text = if is_dir {
        String::new()
    } else {
        md.as_ref().map(|m| crate::size_text(m.len())).unwrap_or_default()
    };
    let modified_text = md
        .as_ref()
        .map(|m| {
            use std::os::windows::fs::MetadataExt;
            crate::date_text(m.last_write_time())
        })
        .unwrap_or_default();
    let icon = shell_thumbnail(path, 128, false, bg_bgr).or_else(|| shell_thumbnail(path, 128, true, bg_bgr));
    InfoData { icon, kind_label, size_text, modified_text }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_media_pdf_text_and_folders() {
        assert_eq!(classify(Path::new("photo.PNG"), false), Kind::Image);
        assert_eq!(classify(Path::new("pic.webp"), false), Kind::Image);
        assert_eq!(classify(Path::new("clip.MP4"), false), Kind::Video);
        assert_eq!(classify(Path::new("movie.mkv"), false), Kind::Video);
        assert_eq!(classify(Path::new("track.FLAC"), false), Kind::Audio);
        assert_eq!(classify(Path::new("song.mp3"), false), Kind::Audio);
        assert_eq!(classify(Path::new("manual.PDF"), false), Kind::Pdf);
        assert_eq!(classify(Path::new("README.md"), false), Kind::Text);
        assert_eq!(classify(Path::new("archive.zip"), false), Kind::Info);
        assert_eq!(classify(Path::new("folder.pdf"), true), Kind::Info);
    }

    #[test]
    fn decodes_utf8_utf16le_and_shift_jis_text() {
        assert_eq!(decode_text_bytes("こんにちは".as_bytes()), "こんにちは");
        let utf16: Vec<u8> = [0xFFu8, 0xFE]
            .into_iter()
            .chain("テスト".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(decode_text_bytes(&utf16), "テスト");
        // Shift-JIS for "テスト" = 83 65 83 58 83 67
        assert_eq!(decode_text_bytes(&[0x83, 0x65, 0x83, 0x58, 0x83, 0x67]), "テスト");
    }
}
