use super::*;
use super::copy::{Copied, CopyError, copy_now};
use super::walk::{JobError, JobProduct, spawn};
use crate::exact as fs;
use std::{path::{Path, PathBuf}, sync::{atomic::{AtomicU8, AtomicU32, Ordering::Relaxed}}};
use winrust_common::{t, tf};
use crate::in_use;
use crate::undo::UndoAction;

// ---------- copying ----------

pub(super) static SEEK_CACHE: [AtomicU8; 26] = [const { AtomicU8::new(0) }; 26]; // 0 unknown, 1 SSD, 2 spinning HDD
static DEVICE_CACHE: [AtomicU32; 26] = [const { AtomicU32::new(u32::MAX) }; 26]; // physical disk number per drive letter
static FS_CACHE: [AtomicU8; 26] = [const { AtomicU8::new(0) }; 26]; // 0 unknown, 1 local NTFS/ReFS (Direct I/O), 2 other/virtual

/// FastCopy-style I/O strategy picked automatically from physical disk topology and media type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CopyMode {
    /// Separate physical disks where at least one end is an HDD (SSD↔HDD, HDD↔HDD):
    /// dedicated Reader & Writer threads coupled by a large page-aligned ring buffer.
    DiffDiskPipeline,
    /// Two separate physical SSDs: parallel Direct I/O workers with overlapped double-buffering.
    DiffSsdPipeline,
    /// Same physical HDD: fill large aligned buffer sequentially, then flush sequentially (minimal seeks).
    SameHddBatch,
    /// Same physical SSD: parallel Direct I/O workers with preallocation.
    SameSsdDirect,
    /// Fallback for Google Drive, network shares, removable/non-NTFS volumes: standard `CopyFileExW`.
    Standard,
}

impl CopyMode {
    pub(super) fn label(self, buf_mb: usize) -> String {
        match self {
            Self::DiffDiskPipeline => tf!(
                "Direct I/O пайплайн ({} МБ)",
                "Direct I/O Pipeline ({} MB)",
                ja: "Direct I/O パイプライン ({} MB)",
                pt: "Direct I/O Pipeline ({} MB)",
                zh: "Direct I/O 流水线（{} MB）",
                buf_mb
            ),
            Self::DiffSsdPipeline => tf!(
                "SSD Direct I/O ({} МБ)",
                "SSD Direct I/O ({} MB)",
                ja: "SSD並列 Direct I/O ({} MB)",
                pt: "SSD Direct I/O ({} MB)",
                zh: "SSD 并行 Direct I/O（{} MB）",
                buf_mb
            ),
            Self::SameHddBatch => tf!(
                "HDD пакетный буфер ({} МБ)",
                "HDD Batch Buffer ({} MB)",
                ja: "HDD一括バッファ ({} MB)",
                pt: "Buffer HDD ({} MB)",
                zh: "HDD 批量缓冲（{} MB）",
                buf_mb
            ),
            Self::SameSsdDirect => tf!(
                "SSD Direct I/O ({} МБ)",
                "SSD Direct I/O ({} MB)",
                ja: "SSD Direct I/O ({} MB)",
                pt: "SSD Direct I/O ({} MB)",
                zh: "SSD Direct I/O（{} MB）",
                buf_mb
            ),
            Self::Standard => String::new(),
        }
    }
}

/// Opens `\\.\X:` for a device query (no read/write access needed).
fn open_volume(slot: usize) -> Option<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::{Foundation::*, Storage::FileSystem::*};
    let letter = (b'A' + slot as u8) as char;
    let dev: Vec<u16> = format!(r"\\.\{letter}:").encode_utf16().chain([0]).collect();
    unsafe {
        let h = CreateFileW(dev.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut());
        (h != INVALID_HANDLE_VALUE).then_some(h)
    }
}

pub(crate) fn drive_slot(p: &Path) -> Option<usize> {
    use std::path::{Component, Prefix};
    let b = match p.components().next()? {
        Component::Prefix(pre) => match pre.kind() {
            Prefix::Disk(b) | Prefix::VerbatimDisk(b) => b,
            _ => return None,
        },
        _ => return None,
    };
    let u = b.to_ascii_uppercase();
    u.is_ascii_uppercase().then(|| (u - b'A') as usize)
}

/// Drops cached seek-penalty results (e.g. when drives arrive or leave).
pub(crate) fn clear_seek_cache() {
    for c in &SEEK_CACHE {
        c.store(0, Relaxed);
    }
    for c in &DEVICE_CACHE {
        c.store(u32::MAX, Relaxed);
    }
    for c in &FS_CACHE {
        c.store(0, Relaxed);
    }
}

/// Whether the volume is spinning: Some(true) HDD, Some(false) SSD, None when the probe could not tell
/// (not a drive letter, or the device query was refused).
fn seek_probe(p: &Path) -> Option<bool> {
    use windows_sys::Win32::System::{IO::DeviceIoControl, Ioctl::*};
    let slot = drive_slot(p)?;
    match SEEK_CACHE[slot].load(Relaxed) {
        1 => return Some(false),
        2 => return Some(true),
        _ => {}
    }
    let h = open_volume(slot)?;
    let q = STORAGE_PROPERTY_QUERY { PropertyId: StorageDeviceSeekPenaltyProperty, QueryType: PropertyStandardQuery, AdditionalParameters: [0] };
    let mut d: DEVICE_SEEK_PENALTY_DESCRIPTOR = unsafe { std::mem::zeroed() };
    let mut n = 0u32;
    let ok = unsafe {
        DeviceIoControl(h, IOCTL_STORAGE_QUERY_PROPERTY, &q as *const _ as _, size_of::<STORAGE_PROPERTY_QUERY>() as u32, &mut d as *mut _ as _, size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32, &mut n, std::ptr::null_mut()) != 0
    };
    unsafe { windows_sys::Win32::Foundation::CloseHandle(h) };
    if !ok {
        return None;
    }
    SEEK_CACHE[slot].store(if d.IncursSeekPenalty { 2 } else { 1 }, Relaxed);
    Some(d.IncursSeekPenalty)
}

/// Whether the volume of `p` is a spinning disk (seeking costs time: avoid parallel I/O and background tree walks).
pub(crate) fn seek_penalty(p: &Path) -> bool {
    seek_probe(p) == Some(true)
}

/// The physical disk behind the drive letter of `p` (two partitions of one disk share their bandwidth).
fn physical_disk(p: &Path) -> Option<u32> {
    use windows_sys::Win32::System::{IO::DeviceIoControl, Ioctl::*};
    let slot = drive_slot(p)?;
    let cached = DEVICE_CACHE[slot].load(Relaxed);
    if cached != u32::MAX {
        return Some(cached);
    }
    let h = open_volume(slot)?;
    let mut d: STORAGE_DEVICE_NUMBER = unsafe { std::mem::zeroed() };
    let mut n = 0u32;
    let ok = unsafe {
        DeviceIoControl(h, IOCTL_STORAGE_GET_DEVICE_NUMBER, std::ptr::null(), 0, &mut d as *mut _ as _, size_of::<STORAGE_DEVICE_NUMBER>() as u32, &mut n, std::ptr::null_mut()) != 0
    };
    unsafe { windows_sys::Win32::Foundation::CloseHandle(h) };
    if !ok {
        return None;
    }
    DEVICE_CACHE[slot].store(d.DeviceNumber, Relaxed);
    Some(d.DeviceNumber)
}

/// The physical disks behind the drive letter of `p`. A volume that spans several dynamic disks has them all here, and no
/// answer to the two queries above. None unless it is a fixed drive.
fn disks_of(p: &Path) -> Option<Vec<u32>> {
    use windows_sys::Win32::{Storage::FileSystem::{GetDriveTypeW, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS}, System::{IO::DeviceIoControl, Ioctl::DISK_EXTENT}};
    #[repr(C)]
    struct Extents { count: u32, list: [DISK_EXTENT; 32] } // VOLUME_DISK_EXTENTS with room for more than one
    let slot = drive_slot(p)?;
    let root = [b'A' as u16 + slot as u16, b':' as u16, b'\\' as u16, 0];
    if unsafe { GetDriveTypeW(root.as_ptr()) } != 3 { return None; } // DRIVE_FIXED
    let h = open_volume(slot)?;
    let mut d: Extents = unsafe { std::mem::zeroed() };
    let mut n = 0u32;
    let ok = unsafe {
        DeviceIoControl(h, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, std::ptr::null(), 0, &mut d as *mut _ as _, size_of::<Extents>() as u32, &mut n, std::ptr::null_mut()) != 0
    };
    unsafe { windows_sys::Win32::Foundation::CloseHandle(h) };
    ok.then(|| d.list.iter().take(d.count as usize).map(|e| e.DiskNumber).collect())
}

/// Both lists are known and have no disk in common.
fn apart(a: Option<&[u32]>, b: Option<&[u32]>) -> bool {
    a.zip(b).is_some_and(|(a, b)| !a.is_empty() && !b.is_empty() && !a.iter().any(|d| b.contains(d)))
}

/// Whether two paths are known to be on different physical disks.
pub(super) fn separate_disks(a: &Path, b: &Path) -> bool {
    apart(disks_of(a).as_deref(), disks_of(b).as_deref())
}

/// Whether `p` sits on a local fixed NTFS/ReFS physical disk safe for `FILE_FLAG_NO_BUFFERING` Direct I/O.
/// Automatically excludes Google Drive (DriveFS), network shares, removable FAT/exFAT drives, and virtual filesystems.
pub(super) fn supports_direct_io(p: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};
    let Some(slot) = drive_slot(p) else { return false };
    match FS_CACHE[slot].load(Relaxed) {
        1 => return true,
        2 => return false,
        _ => {}
    }
    let root = [b'A' as u16 + slot as u16, b':' as u16, b'\\' as u16, 0];
    let fixed = unsafe { GetDriveTypeW(root.as_ptr()) } == 3; // DRIVE_FIXED
    let ok = if fixed && physical_disk(p).is_some() {
        let mut fs_name = [0u16; 32];
        let got = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs_name.as_mut_ptr(),
                fs_name.len() as u32,
            )
        } != 0;
        if got {
            let len = fs_name.iter().position(|&c| c == 0).unwrap_or(fs_name.len());
            let name = String::from_utf16_lossy(&fs_name[..len]);
            name.eq_ignore_ascii_case("NTFS") || name.eq_ignore_ascii_case("ReFS")
        } else {
            false
        }
    } else {
        false
    };
    FS_CACHE[slot].store(if ok { 1 } else { 2 }, Relaxed);
    ok
}

/// Alignment granularity for `FILE_FLAG_NO_BUFFERING` on `p`'s volume (power of two, at least 4096 bytes).
pub(super) fn volume_sector_size(p: &Path) -> usize {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceW;
    let Some(slot) = drive_slot(p) else { return 4096 };
    let root = [b'A' as u16 + slot as u16, b':' as u16, b'\\' as u16, 0];
    let (mut spc, mut bps, mut fc, mut tc) = (0u32, 0u32, 0u32, 0u32);
    let ok = unsafe { GetDiskFreeSpaceW(root.as_ptr(), &mut spc, &mut bps, &mut fc, &mut tc) } != 0;
    if ok && bps.is_power_of_two() && bps > 4096 && bps <= 65_536 {
        bps as usize
    } else {
        4096
    }
}

/// Available physical RAM in bytes (used to cap FastCopy buffer pool cleanly).
pub(super) fn available_ram_bytes() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    ms.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 {
        ms.ullAvailPhys
    } else {
        4 << 30
    }
}

pub(super) fn choose_copy_mode(
    direct_ok: bool,
    separate: bool,
    src_hdd: bool,
    dst_hdd: bool,
    any_unknown: bool,
) -> CopyMode {
    if !direct_ok {
        return CopyMode::Standard;
    }
    if separate {
        if src_hdd || dst_hdd || any_unknown {
            CopyMode::DiffDiskPipeline
        } else {
            CopyMode::DiffSsdPipeline
        }
    } else if src_hdd || dst_hdd || any_unknown {
        CopyMode::SameHddBatch
    } else {
        CopyMode::SameSsdDirect
    }
}

pub(super) fn select_copy_mode(from: &[PathBuf], to: &Path) -> CopyMode {
    let direct_ok = !from.is_empty() && supports_direct_io(to) && from.iter().all(|p| supports_direct_io(p));
    if !direct_ok {
        return CopyMode::Standard;
    }
    let src_probes: Vec<Option<bool>> = from.iter().map(|p| seek_probe(p)).collect();
    let dst_probe = seek_probe(to);
    let src_hdd = src_probes.contains(&Some(true));
    let dst_hdd = dst_probe == Some(true);
    let any_unknown = src_probes.iter().any(Option::is_none) || dst_probe.is_none();
    let separate = from.iter().all(|p| separate_disks(p, to));
    choose_copy_mode(true, separate, src_hdd, dst_hdd, any_unknown)
}

/// How many copy/delete threads the disks can take without starving the rest of the machine: one at a time on a
/// spinning disk, four within one SSD, two when a probe could not tell, and the usual up-to-8 only when both ends are
/// separate SSDs. A failed probe must never turn a slow disk into 8 parallel I/O
/// streams, which is what made moving a big folder freeze the window and the taskbar.
pub(super) fn io_threads(from: &[PathBuf], to: Option<&Path>) -> usize {
    let probes: Vec<Option<bool>> = from.iter().map(|p| seek_probe(p)).collect();
    let dest = to.map(seek_probe);
    if probes.contains(&Some(true)) || dest == Some(Some(true)) {
        return 1;
    }
    if probes.iter().any(Option::is_none) || matches!(dest, Some(None)) {
        return 2;
    }
    if let Some(to) = to {
        // both ends are known SSDs: are they the same physical disk anyway?
        let (Some(a), Some(b)) = (from.first().and_then(|p| physical_disk(p)), physical_disk(to)) else { return 2 };
        if a == b {
            return 4; // measured on one SSD: 2 MB files copy 2 to 3 times as fast as with one thread, 16 KB ones 1.5 times
        }
    }
    // two separate SSDs: eight parallel streams, as before, at the background priority set on each worker
    8
}

pub(super) const BIG: u64 = 256 << 20;

/// Null-terminated wide path for the Win32 file calls. Close to MAX_PATH it gets the \\?\ prefix (\\?\UNC\ for a share), as std::fs
/// does for its own calls; shorter paths stay as they are. The prefix turns off normalization, so the path is made absolute first.
pub(crate) fn long_path(p: &Path) -> Vec<u16> {
    use std::{os::windows::ffi::OsStrExt, path::{Component, Prefix}};
    const LONG: usize = 248; // the limit for a folder: MAX_PATH less an 8.3 name
    let plain = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain([0]).collect() };
    let p = &*fs::exact(p);
    let short = plain(p);
    if short.len() < LONG { return short; }
    let Ok(full) = std::path::absolute(p) else { return short; };
    let wide = plain(&full);
    let (prefix, skip) = match full.components().next() {
        Some(Component::Prefix(k)) => match k.kind() {
            Prefix::Disk(_) => (r"\\?\", 0),
            Prefix::UNC(..) => (r"\\?\UNC\", 2), // without the two leading separators
            _ => return wide, // already verbatim, or a device
        },
        _ => return wide,
    };
    prefix.encode_utf16().chain(wide[skip..].iter().copied()).collect()
}

/// Bytes one CopyFileExW progress callback adds to the job's byte count: `done` is the file's bytes so far and `high`
/// its highest reading yet. Windows can report a smaller `done` than before (`CALLBACK_STREAM_SWITCH`, an NTFS alternate
/// data stream) or a negative one (#2326), so only growth past `high` counts and `high` never falls. The bytes added
/// while copying a file therefore sum to `high` = the `last` the caller ends with, which the `size.saturating_sub(state.1)`
/// top-up and the `fetch_sub(state.1)` rollback both rely on.
fn copied_step(high: &mut u64, done: i64) -> u64 {
    let cur = done.max(0) as u64;
    let step = cur.saturating_sub(*high);
    *high = (*high).max(cur);
    step
}

/// CopyFileExW; big files without the cache (faster for them, and they do not push everything else out of memory).
/// Only between separate disks (`unbuffered`). Within one spinning disk unbuffered I/O makes the head seek between the small
/// alternating reads of the source and writes of the copy, cutting the copy to ~58 MB/s where the cached one reaches
/// ~120 MB/s (and a read-a-big-block-then-write-it loop ~140 MB/s) (#1279). From an SSD to a volume on two spinning disks,
/// with a worker in background mode and another program reading the SSD without a pause, the cached copy of 7.7 GB was at
/// 2 % or less after 78 s; the unbuffered one was done in 28 to 60 s.
pub(super) fn copy_file(src: &Path, dst: &Path, size: u64, unbuffered: bool, p: &Progress) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{COPY_FILE_FAIL_IF_EXISTS, COPY_FILE_NO_BUFFERING, CopyFileExW};
    unsafe extern "system" fn cb(_total: i64, done: i64, _st: i64, _sd: i64, _id: u32, _r: u32, _s: *mut core::ffi::c_void, _d: *mut core::ffi::c_void, data: *const core::ffi::c_void) -> u32 {
        let (prog, last) = unsafe { &mut *(data as *mut (&Progress, u64)) };
        prog.bytes.fetch_add(copied_step(last, done), Relaxed);
        // PROGRESS_CANCEL (1) or PROGRESS_CONTINUE (0); while paused the callback holds the copy in place
        if !prog.wait() { 1 } else { 0 }
    }
    let (from, to) = (long_path(src), long_path(dst));
    let run = |flags: u32, state: &mut (&Progress, u64)| -> std::io::Result<()> {
        let ok = unsafe { CopyFileExW(from.as_ptr(), to.as_ptr(), Some(cb), state as *mut _ as _, std::ptr::null_mut(), flags) } != 0;
        if ok { Ok(()) } else { Err(std::io::Error::last_os_error()) }
    };
    let existed = fs::symlink_metadata(dst).is_ok(); // a file that was there before is never removed below
    let mut state: (&Progress, u64) = (p, 0);
    let raw = unbuffered && size >= BIG;
    let mut result = run(COPY_FILE_FAIL_IF_EXISTS | if raw { COPY_FILE_NO_BUFFERING } else { 0 }, &mut state);
    // Unbuffered CopyFileEx is not supported by every file system or removable reader (exFAT SD cards report an OS
    // error): retry the same file with the system cache (#1015). Never retry when the destination exists
    // (ERROR_FILE_EXISTS 80 or ERROR_ALREADY_EXISTS 183): removing it would delete someone else's file.
    if raw && !existed && result.as_ref().is_err_and(|e| !matches!(e.raw_os_error(), Some(80 | 183)) && !e.raw_os_error().is_some_and(in_use::locked) && !p.cancelled()) {
        p.bytes.fetch_sub(state.1, Relaxed); // the first attempt's callback progress is counted again below
        let _ = fs::remove_file(dst); // no half file from the failed unbuffered attempt
        state = (p, 0);
        result = run(COPY_FILE_FAIL_IF_EXISTS, &mut state);
    }
    match result {
        Ok(()) => {
            p.bytes.fetch_add(size.saturating_sub(state.1), Relaxed); // empty files and anything the callback did not report
            Ok(())
        }
        Err(e) => {
            p.bytes.fetch_sub(state.1, Relaxed);
            Err(e)
        }
    }
}

pub(super) fn copy_product(result: Result<Copied, CopyError>, cut: Option<u32>) -> Result<JobProduct, JobError> {
    let pairs = match result {
        Ok(Copied::Copies(items)) => return Ok(if items.is_empty() { JobProduct::None } else { JobProduct::Undo(UndoAction::Copy(items)) }),
        Ok(Copied::Moved(pairs)) => pairs,
        Ok(Copied::Cancelled) => return Ok(JobProduct::Invalidate), // the destination was rolled back, the list just refreshes
        Ok(Copied::PartiallyMoved(moved)) => return Ok(JobProduct::Undo(UndoAction::Move(moved))), // the items already moved stay undoable
        Err(e) if !e.moved.is_empty() => return Ok(JobProduct::Partial(UndoAction::Move(e.moved), e.message, e.invalidate_undo)),
        Err(e) => return Err(JobError { message: e.message, invalidate_undo: e.invalidate_undo }),
    };
    if pairs.is_empty() { return Ok(JobProduct::None); }
    Ok(match cut {
        Some(seq) => JobProduct::Moved(UndoAction::Move(pairs), seq),
        None => JobProduct::Undo(UndoAction::Move(pairs)),
    })
}

/// Copies `from` into `to` (names that exist there get " (2)"); `cut` (the clipboard sequence number) = a move across
/// drives: the sources go away only when every file arrived. Returns the new job id on success.
pub fn copy(h: isize, from: Vec<PathBuf>, to: PathBuf, cut: Option<u32>) -> Option<u64> {
    let then_delete = cut.is_some();
    let what = if then_delete { t!("Перемещение", "Moving", ar: "جارٍ النقل", ja: "移動中", pt: "Movendo", zh: "正在移动", es: "Moviendo", de: "Verschieben", fr: "Déplacement", tr: "Taşınıyor", tw: "正在移動", uk: "Переміщення", pl: "Przenoszenie") } else { t!("Копирование", "Copying", ar: "جارٍ النسخ", ja: "コピー中", pt: "Copiando", zh: "正在复制", es: "Copiando", de: "Kopieren", fr: "Copie", tr: "Kopyalanıyor", tw: "正在複製", uk: "Копіювання", pl: "Kopiowanie") }.to_string();
    spawn(h, what, move |p| copy_product(copy_now(&from, &to, then_delete, p), cut))
}

/// Moves `from` into `to` on the same volume using atomic metadata renames (`MoveFileExW`) so normal moves
/// complete in <1ms silently (no progress flash) while locked files or folders (including directory CWD locks)
/// open our process-identifying dialog (process name + PID + Switch/Close/Retry/Skip) instead of Windows'
/// generic "in use by another program" box. Genuine UAC/ACL errors fall back to `sh::move_as`.
pub fn move_same_volume(h: isize, from: Vec<PathBuf>, to: PathBuf, cut: Option<u32>) -> Option<u64> {
    let what = t!("Перемещение", "Moving", ar: "جارٍ النقل", ja: "移動中", pt: "Movendo", zh: "正在移动", es: "Moviendo", de: "Verschieben", fr: "Déplacement", tr: "Taşınıyor", tw: "正在移動", uk: "Переміщення", pl: "Przenoszenie").to_string();
    spawn(h, what, move |p| {
        foreground_io();
        let to_c = fs::canonicalize(&to).map_err(|e| JobError { message: format!("{}: {e}", to.display()), invalidate_undo: false })?;
        for src in &from {
            let src_c = fs::canonicalize(src).map_err(|e| JobError { message: format!("{}: {e}", src.display()), invalidate_undo: false })?;
            if super::walk::path_inside(&to_c, &src_c) {
                return Err(JobError {
                    message: tf!("Нельзя переместить {} в себя или свою подпапку", "Cannot move {} into itself or its subfolder", ar: "لا يمكن نقل {} إلى نفسه أو إلى مجلده الفرعي", ja: "{} を自身またはサブフォルダーに移動できません", pt: "Não é possível mover {} para dentro de si mesmo ou de uma subpasta", zh: "无法将 {} 移动到其自身或其子文件夹中", es: "No se puede mover {} dentro de sí mismo o de una subcarpeta", de: "{} kann nicht in sich selbst oder einen Unterordner verschoben werden", fr: "Impossible de déplacer {} dans lui-même ou un sous-dossier", tr: "{} kendisinin veya alt klasörünün içine taşınamaz", tw: "無法將 {} 移動至其自身或其子資料夾中", uk: "Не можна перемістити {} до себе або у свою підтеку", pl: "Nie można przenieść {} do niego samego ani do jego podfolderu", src.display()),
                    invalidate_undo: false,
                });
            }
        }
        p.total_files.store(from.len() as u64, Relaxed);
        let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        let mut skipped_any = false;
        let mut _com_guard = None;
        for src in &from {
            if !p.wait() {
                break;
            }
            p.set_current(src);
            let Some(name) = src.file_name() else {
                errors.push(format!("{}: no name", src.display()));
                continue;
            };
            let dst = to.join(name);
            if crate::pins::same_path(src, &dst) {
                p.files.fetch_add(1, Relaxed);
                continue;
            }
            match p.run_item(src, || crate::recycle::move_no_replace(src, &dst)) {
                Ok(true) => {
                    moved.push((src.clone(), dst));
                    p.files.fetch_add(1, Relaxed);
                }
                Ok(false) => {
                    skipped_any = true;
                    p.total_files.fetch_sub(1, Relaxed);
                }
                Err(e) if e.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED as i32) => {
                    // Not locked by any process (run_item already checked locked_for_path): likely UAC/ACL protected.
                    // Fall back to Shell IFileOperation so Windows can offer elevation if needed.
                    _com_guard.get_or_insert_with(|| unsafe { crate::actions::ComGuard::init_sta() });
                    match crate::sh::move_as(h as _, src, &dst) {
                        crate::sh::Outcome::Done => {
                            moved.push((src.clone(), dst));
                            p.files.fetch_add(1, Relaxed);
                        }
                        crate::sh::Outcome::Cancelled => {
                            p.cancel.store(true, Relaxed);
                            break;
                        }
                        crate::sh::Outcome::Failed(msg) => errors.push(format!("{}: {msg}", src.display())),
                    }
                }
                Err(e) => errors.push(format!("{}: {e}", src.display())),
            }
        }
        if !errors.is_empty() {
            let msg = errors[..errors.len().min(5)].join("\n");
            if !moved.is_empty() {
                return Ok(JobProduct::Partial(UndoAction::Move(moved), msg, false));
            }
            return Err(JobError { message: msg, invalidate_undo: false });
        }
        if moved.is_empty() {
            return Ok(JobProduct::None);
        }
        if p.cancelled() || skipped_any {
            return Ok(JobProduct::Undo(UndoAction::Move(moved)));
        }
        Ok(match cut {
            Some(seq) => JobProduct::Moved(UndoAction::Move(moved), seq),
            None => JobProduct::Undo(UndoAction::Move(moved)),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::{CopyMode, apart, choose_copy_mode, copied_step, separate_disks};
    use std::path::Path;

    #[test]
    fn copy_mode_matches_storage_topology() {
        assert_eq!(choose_copy_mode(false, true, false, false, false), CopyMode::Standard);
        assert_eq!(choose_copy_mode(true, true, false, true, false), CopyMode::DiffDiskPipeline); // SSD -> HDD
        assert_eq!(choose_copy_mode(true, true, true, false, false), CopyMode::DiffDiskPipeline); // HDD -> SSD
        assert_eq!(choose_copy_mode(true, true, true, true, false), CopyMode::DiffDiskPipeline);  // HDD -> HDD
        assert_eq!(choose_copy_mode(true, true, false, false, false), CopyMode::DiffSsdPipeline); // SSD -> SSD
        assert_eq!(choose_copy_mode(true, false, true, true, false), CopyMode::SameHddBatch);     // Same HDD
        assert_eq!(choose_copy_mode(true, false, false, false, false), CopyMode::SameSsdDirect);  // Same SSD
        assert_eq!(choose_copy_mode(true, false, false, false, true), CopyMode::SameHddBatch);    // Unknown same disk -> safe batch
    }

    #[test]
    fn disks_are_apart_only_when_both_lists_are_known_and_share_none() {
        assert!(apart(Some(&[0]), Some(&[1])));
        assert!(apart(Some(&[0]), Some(&[4, 5])), "a volume on two disks");
        assert!(!apart(Some(&[1]), Some(&[1])));
        assert!(!apart(Some(&[5, 6]), Some(&[4, 5])), "one disk in common");
        assert!(!apart(None, Some(&[1])) && !apart(Some(&[1]), None) && !apart(None, None), "unknown");
        assert!(!apart(Some(&[]), Some(&[1])) && !apart(Some(&[1]), Some(&[])), "nothing listed");
    }

    #[test]
    fn one_volume_or_a_share_does_not_count_as_separate_disks() {
        let (here, share) = (std::env::temp_dir(), Path::new(r"\\server\share"));
        assert!(!separate_disks(&here, &here.join("sub")));
        assert!(!separate_disks(&here, share) && !separate_disks(share, &here));
    }

    #[test]
    fn copied_step_counts_growth_only_and_never_underflows() {
        let mut high = 0;
        assert_eq!(copied_step(&mut high, 40), 40, "the first report counts in full");
        assert_eq!(copied_step(&mut high, 100), 60, "normal growth since the last report");
        assert_eq!(copied_step(&mut high, 100), 0, "a repeat adds nothing");
        assert_eq!(copied_step(&mut high, 60), 0, "a smaller report (stream switch) adds nothing");
        assert_eq!(high, 100, "the high-water mark stays");
        assert_eq!(copied_step(&mut high, -5), 0, "a negative report adds nothing");
        assert_eq!(high, 100);
        assert_eq!(copied_step(&mut high, 0), 0, "a reset adds nothing");
        assert_eq!(copied_step(&mut high, 130), 30, "growth past the mark counts again");
        assert_eq!(high, 130, "the steps added for the file total the high-water mark");
    }
}
