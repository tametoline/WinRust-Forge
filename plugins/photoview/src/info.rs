//! File metadata & EXIF reader plus right-hand File Info drawer (matching Windows 11 Photos `[i]` panel).
use crate::decode;
use std::{
    path::Path,
    time::UNIX_EPOCH,
};
use windows::{
    Win32::{
        Foundation::GENERIC_READ,
        Graphics::Imaging::{IWICMetadataQueryReader, WICDecodeMetadataCacheOnDemand},
        System::Com::StructuredStorage::PROPVARIANT,
    },
    core::{HSTRING, PCWSTR},
};

#[derive(Clone, Debug, Default)]
pub(crate) struct FileInfo {
    pub(crate) name: String,
    pub(crate) folder: String,
    pub(crate) format: String,
    pub(crate) file_size: u64,
    pub(crate) modified: String,
    pub(crate) camera: Option<String>,
    pub(crate) date_taken: Option<String>,
    pub(crate) exposure: Option<String>,
    pub(crate) f_number: Option<String>,
    pub(crate) iso: Option<String>,
    pub(crate) focal_len: Option<String>,
}

/// Formats byte count cleanly (`30 MB`, `1.42 GB`, `412 KB`, `890 B`).
pub(crate) fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        let v = b / MB;
        if v >= 10.0 { format!("{:.0} MB", v) } else { format!("{:.1} MB", v) }
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats a `SystemTime` into `YYYY-MM-DD HH:MM` in local time via Win32 `FileTimeToLocalFileTime` + `FileTimeToSystemTime`.
fn format_system_time(st: std::time::SystemTime) -> String {
    use windows_sys::Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        Storage::FileSystem::FileTimeToLocalFileTime,
        System::Time::FileTimeToSystemTime,
    };
    let Ok(dur) = st.duration_since(UNIX_EPOCH) else { return String::new() };
    // FILETIME ticks are 100ns intervals since 1601-01-01; offset from 1970-01-01 is 11644473600s.
    let ticks = (dur.as_secs().saturating_add(11_644_473_600)).saturating_mul(10_000_000) + (dur.subsec_nanos() as u64 / 100);
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut local_ft = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let mut sys: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe {
        if FileTimeToLocalFileTime(&ft, &mut local_ft) != 0 && FileTimeToSystemTime(&local_ft, &mut sys) != 0 {
            return format!("{:04}/{:02}/{:02} {:02}:{:02}", sys.wYear, sys.wMonth, sys.wDay, sys.wHour, sys.wMinute);
        }
    }
    String::new()
}

fn read_str(q: &IWICMetadataQueryReader, paths: &[PCWSTR]) -> Option<String> {
    for &p in paths {
        let mut v = PROPVARIANT::default();
        if unsafe { q.GetMetadataByName(p, &mut v) }.is_ok() {
            let s = v.to_string();
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn read_u64_rational(q: &IWICMetadataQueryReader, paths: &[PCWSTR]) -> Option<(u32, u32)> {
    for &p in paths {
        let mut v = PROPVARIANT::default();
        if unsafe { q.GetMetadataByName(p, &mut v) }.is_ok()
            && let Ok(raw) = u64::try_from(&v)
        {
            let num = (raw & 0xFFFF_FFFF) as u32;
            let den = (raw >> 32) as u32;
            if den != 0 {
                return Some((num, den));
            }
        }
    }
    None
}

fn read_u16(q: &IWICMetadataQueryReader, paths: &[PCWSTR]) -> Option<u16> {
    for &p in paths {
        let mut v = PROPVARIANT::default();
        if unsafe { q.GetMetadataByName(p, &mut v) }.is_ok()
            && let Ok(val) = u16::try_from(&v)
        {
            return Some(val);
        }
    }
    None
}

/// Reads lightweight filesystem metadata immediately (safe on UI thread) and best-effort WIC EXIF tags.
pub(crate) fn read_info(path: &Path) -> FileInfo {
    let name = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let folder = path.parent().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let format = path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_uppercase()).unwrap_or_else(|| "IMG".into());
    let (file_size, modified) = std::fs::metadata(path)
        .map(|m| (m.len(), m.modified().map(format_system_time).unwrap_or_default()))
        .unwrap_or((0, String::new()));

    let mut info = FileInfo {
        name,
        folder,
        format,
        file_size,
        modified,
        ..Default::default()
    };

    // Best-effort EXIF extraction (fast, skips pixel decoding).
    if let Ok(f) = decode::create_factory() {
        unsafe {
            if let Ok(dec) = f.CreateDecoderFromFilename(&HSTRING::from(path.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
                && let Ok(frame) = dec.GetFrame(0)
                && let Ok(q) = frame.GetMetadataQueryReader()
            {
                let make = read_str(&q, &[windows::core::w!("/app1/ifd/{ushort=271}"), windows::core::w!("/ifd/{ushort=271}")]);
                let model = read_str(&q, &[windows::core::w!("/app1/ifd/{ushort=272}"), windows::core::w!("/ifd/{ushort=272}")]);
                info.camera = match (make, model) {
                    (Some(mk), Some(md)) if md.to_ascii_lowercase().starts_with(&mk.to_ascii_lowercase()) => Some(md),
                    (Some(mk), Some(md)) => Some(format!("{mk} {md}")),
                    (None, Some(md)) => Some(md),
                    (Some(mk), None) => Some(mk),
                    (None, None) => None,
                };
                info.date_taken = read_str(&q, &[
                    windows::core::w!("/app1/ifd/exif/{ushort=36867}"),
                    windows::core::w!("/ifd/exif/{ushort=36867}"),
                ]);
                if let Some((n, d)) = read_u64_rational(&q, &[
                    windows::core::w!("/app1/ifd/exif/{ushort=33434}"),
                    windows::core::w!("/ifd/exif/{ushort=33434}"),
                ]) && n > 0
                {
                    info.exposure = if n < d {
                        let inv = (d as f64 / n as f64).round() as u32;
                        Some(format!("1/{inv} s"))
                    } else {
                        Some(format!("{:.1} s", n as f64 / d as f64))
                    };
                }
                if let Some((n, d)) = read_u64_rational(&q, &[
                    windows::core::w!("/app1/ifd/exif/{ushort=33437}"),
                    windows::core::w!("/ifd/exif/{ushort=33437}"),
                ]) && n > 0
                {
                    info.f_number = Some(format!("f/{:.1}", n as f64 / d as f64));
                }
                if let Some(iso) = read_u16(&q, &[
                    windows::core::w!("/app1/ifd/exif/{ushort=34855}"),
                    windows::core::w!("/ifd/exif/{ushort=34855}"),
                ]) && iso > 0
                {
                    info.iso = Some(format!("ISO {iso}"));
                }
                if let Some((n, d)) = read_u64_rational(&q, &[
                    windows::core::w!("/app1/ifd/exif/{ushort=37386}"),
                    windows::core::w!("/ifd/exif/{ushort=37386}"),
                ]) && n > 0
                {
                    let fl = n as f64 / d as f64;
                    info.focal_len = Some(if (fl - fl.round()).abs() < 0.05 { format!("{:.0} mm", fl) } else { format!("{:.1} mm", fl) });
                }
            }
        }
    }
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_byte_sizes_cleanly() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "2 KB");
        assert_eq!(format_bytes(3_500_000), "3.3 MB");
        assert_eq!(format_bytes(31_457_280), "30 MB");
        assert_eq!(format_bytes(1_500_000_000), "1.40 GB");
    }
}
