//! FastCopy-style native Windows file copy engine:
//! - Separate physical disks (SSD↔HDD, HDD↔HDD): dedicated Reader & Writer threads coupled by a bounded page-aligned
//!   buffer ring (up to 128 MiB of 4 MiB `VirtualAlloc` blocks) using `FILE_FLAG_NO_BUFFERING` + `FILE_FLAG_OVERLAPPED`
//!   for files >= 64 KiB so OS cache is never polluted and read/write run concurrently at hardware speed.
//! - Same physical HDD: fills up to 128 MiB sequentially with reads, then flushes sequentially with writes to minimize
//!   disk head seeks.
//! - SSD↔SSD and Same-SSD: 4 parallel Direct I/O workers with overlapped double-buffering for large files and preallocation
//!   (`SetFileInformationByHandle(FileAllocationInfo)`).
//! - Special NTFS files (compressed, encrypted, sparse, reparse, offline/cloud recall) and non-NTFS / virtual / network
//!   drives transparently fall back to `CopyFileExW`.
#![allow(unsafe_op_in_unsafe_fn)]
use super::*;
use super::copy::Copied;
use super::volume::{CopyMode, available_ram_bytes, copy_file, long_path, volume_sector_size};
use super::walk::Entry;
use crate::exact as fs;
use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
        mpsc,
    },
};
use windows_sys::Win32::{
    Foundation::*,
    Storage::FileSystem::*,
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree},
        Threading::{CreateEventW, WaitForSingleObject},
    },
};

pub(super) const CHUNK_SIZE: usize = 4 * 1024 * 1024; // 4 MiB aligned I/O block
pub(super) const NO_BUF_MIN: u64 = 64 * 1024; // >= 64 KiB uses FILE_FLAG_NO_BUFFERING (avoids per-tiny-file flush stalls)
const OVERLAP_MIN: u64 = 8 * 1024 * 1024; // >= 8 MiB uses double-buffered OVERLAPPED async pipeline per SSD worker
const WAIT_SLICE_MS: u32 = 50; // responsive cancel polling during slow disk I/O
const WAIT_TIMEOUT_U32: u32 = 0x0000_0102;
const WAIT_OBJECT_0_U32: u32 = 0;

/// Special file attributes that carry NTFS-internal semantics best preserved by `CopyFileExW`.
const SPECIAL_ATTRS: u32 = FILE_ATTRIBUTE_COMPRESSED
    | FILE_ATTRIBUTE_ENCRYPTED
    | FILE_ATTRIBUTE_SPARSE_FILE
    | FILE_ATTRIBUTE_REPARSE_POINT
    | FILE_ATTRIBUTE_OFFLINE
    | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
    | FILE_ATTRIBUTE_RECALL_ON_OPEN;

const KEEP_ATTR_MASK: u32 = FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_ARCHIVE;

/// Rounds `n` up to a multiple of `align` (power of two).
#[inline]
pub(super) fn round_up_usize(n: usize, align: usize) -> usize {
    let a = align.max(1);
    (n + (a - 1)) & !(a - 1)
}

#[inline]
pub(super) fn round_up_u64(n: u64, align: u64) -> u64 {
    let a = align.max(1);
    n.saturating_add(a - 1) & !(a - 1)
}

/// Computes how many 4 MiB aligned buffer slots to allocate given job byte size and available RAM.
/// Clamps memory use to `[16 MiB, 128 MiB]` capped at 1/8 of available RAM, and scales down for small jobs.
pub(super) fn plan_slot_count(total_bytes: u64, avail_ram: u64, min_slots: usize) -> usize {
    let max_budget = (avail_ram / 8).clamp(16 << 20, 128 << 20);
    let min_bytes = (min_slots.max(1) as u64) * (CHUNK_SIZE as u64);
    let target = total_bytes.clamp(min_bytes, max_budget);
    target.div_ceil(CHUNK_SIZE as u64).clamp(min_slots.max(1) as u64, 32) as usize
}

/// Page-aligned (64 KiB aligned) buffer allocated via `VirtualAlloc`, safe for `FILE_FLAG_NO_BUFFERING`.
pub(super) struct AlignedBuf {
    ptr: *mut u8,
    cap: usize,
}

unsafe impl Send for AlignedBuf {}

impl AlignedBuf {
    pub(super) fn new(cap: usize) -> Option<Self> {
        if cap == 0 {
            return None;
        }
        let ptr = unsafe { VirtualAlloc(null(), cap, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) } as *mut u8;
        (!ptr.is_null()).then_some(Self { ptr, cap })
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.cap) }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.cap) }
    }

    #[inline]
    fn cap(&self) -> usize {
        self.cap
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { VirtualFree(self.ptr.cast(), 0, MEM_RELEASE) };
        }
    }
}

/// RAII Win32 HANDLE wrapper.
struct OwnedHandle(HANDLE);

unsafe impl Send for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Manual-reset Win32 event for `OVERLAPPED` I/O.
struct EventHandle(HANDLE);

impl EventHandle {
    fn new() -> io::Result<Self> {
        let h = unsafe { CreateEventW(null(), 1, 0, null()) };
        if h.is_null() { Err(io::Error::last_os_error()) } else { Ok(Self(h)) }
    }
}

impl Drop for EventHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

#[derive(Clone, Copy)]
struct FileMeta {
    created: FILETIME,
    accessed: FILETIME,
    written: FILETIME,
    attrs: u32,
    size: u64,
}

fn read_file_meta(h: HANDLE) -> io::Result<(FileMeta, bool)> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(h, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let size = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
    let fallback = (info.dwFileAttributes & SPECIAL_ATTRS) != 0;
    Ok((
        FileMeta {
            created: info.ftCreationTime,
            accessed: info.ftLastAccessTime,
            written: info.ftLastWriteTime,
            attrs: info.dwFileAttributes,
            size,
        },
        fallback,
    ))
}

fn open_src(src: &Path, want_no_buf: bool, overlapped: bool) -> io::Result<(OwnedHandle, bool)> {
    let wide = long_path(src);
    let base_flags = FILE_FLAG_SEQUENTIAL_SCAN | if overlapped { FILE_FLAG_OVERLAPPED } else { 0 };
    let try_open = |no_buf: bool| -> io::Result<OwnedHandle> {
        let flags = base_flags | if no_buf { FILE_FLAG_NO_BUFFERING } else { 0 };
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                flags,
                null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) } else { Ok(OwnedHandle(h)) }
    };
    if want_no_buf {
        match try_open(true) {
            Ok(h) => Ok((h, true)),
            Err(e) if e.raw_os_error().is_some_and(in_use::locked) || e.kind() == io::ErrorKind::NotFound || e.kind() == io::ErrorKind::PermissionDenied => Err(e),
            Err(_) => try_open(false).map(|h| (h, false)),
        }
    } else {
        try_open(false).map(|h| (h, false))
    }
}

fn create_dst(dst: &Path, meta: &FileMeta, sector: usize, want_no_buf: bool, overlapped: bool) -> io::Result<(OwnedHandle, bool)> {
    let wide = long_path(dst);
    let attrs = {
        let a = meta.attrs & KEEP_ATTR_MASK;
        if a == 0 { FILE_ATTRIBUTE_NORMAL } else { a }
    };
    let base_flags = FILE_FLAG_SEQUENTIAL_SCAN | if overlapped { FILE_FLAG_OVERLAPPED } else { 0 };
    let try_create = |no_buf: bool| -> io::Result<OwnedHandle> {
        let flags = attrs | base_flags | if no_buf { FILE_FLAG_NO_BUFFERING } else { 0 };
        let h = unsafe {
            CreateFileW(wide.as_ptr(), GENERIC_WRITE, 0, null(), CREATE_NEW, flags, null_mut())
        };
        if h == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) } else { Ok(OwnedHandle(h)) }
    };
    let (h, actual_no_buf) = if want_no_buf {
        match try_create(true) {
            Ok(h) => (h, true),
            Err(e) if matches!(e.raw_os_error(), Some(80 | 183 | 5 | 112)) || e.raw_os_error().is_some_and(in_use::locked) => return Err(e),
            Err(_) => (try_create(false)?, false),
        }
    } else {
        (try_create(false)?, false)
    };
    // Preallocate contiguous NTFS clusters up front to minimize fragmentation and metadata updates.
    if meta.size > 0 {
        let prealloc = if actual_no_buf { round_up_u64(meta.size, sector as u64) } else { meta.size };
        let info = FILE_ALLOCATION_INFO { AllocationSize: prealloc as i64 };
        unsafe {
            SetFileInformationByHandle(h.0, FileAllocationInfo, &info as *const _ as _, size_of::<FILE_ALLOCATION_INFO>() as u32);
        }
    }
    Ok((h, actual_no_buf))
}

fn finalize_dst(handle: OwnedHandle, dst: &Path, meta: &FileMeta, written_bytes: u64, no_buf: bool) -> io::Result<()> {
    if no_buf && written_bytes != meta.size {
        let eof = FILE_END_OF_FILE_INFO { EndOfFile: meta.size as i64 };
        if unsafe { SetFileInformationByHandle(handle.0, FileEndOfFileInfo, &eof as *const _ as _, size_of::<FILE_END_OF_FILE_INFO>() as u32) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    // Set timestamps right before closing so CloseHandle preserves original LastWriteTime.
    unsafe { SetFileTime(handle.0, &meta.created, &meta.accessed, &meta.written) };
    drop(handle);
    if (meta.attrs & FILE_ATTRIBUTE_READONLY) != 0 {
        let final_attrs = meta.attrs & (KEEP_ATTR_MASK | FILE_ATTRIBUTE_READONLY);
        unsafe { SetFileAttributesW(long_path(dst).as_ptr(), final_attrs) };
    }
    Ok(())
}

/// Synchronous full chunk read (handles partial reads cleanly; works for both `NO_BUFFERING` and buffered handles).
fn read_chunk_sync(h: HANDLE, buf: &mut [u8], max_bytes: usize) -> io::Result<usize> {
    let mut got = 0usize;
    while got < max_bytes {
        let mut n = 0u32;
        let want = (max_bytes - got).min(u32::MAX as usize) as u32;
        let ok = unsafe { ReadFile(h, buf.as_mut_ptr().add(got), want, &mut n, null_mut()) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if n == 0 {
            break;
        }
        got += n as usize;
        // Under FILE_FLAG_NO_BUFFERING, a short read smaller than `want` means EOF was reached.
        if (n as usize) < want as usize {
            break;
        }
    }
    Ok(got)
}

/// Synchronous full chunk write.
fn write_chunk_sync(h: HANDLE, buf: &[u8]) -> io::Result<()> {
    let mut sent = 0usize;
    while sent < buf.len() {
        let mut n = 0u32;
        let want = (buf.len() - sent).min(u32::MAX as usize) as u32;
        let ok = unsafe { WriteFile(h, buf.as_ptr().add(sent), want, &mut n, null_mut()) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "WriteFile wrote 0 bytes"));
        }
        sent += n as usize;
    }
    Ok(())
}

fn make_overlapped(offset: u64, event: HANDLE) -> OVERLAPPED {
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = offset as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
    ov.hEvent = event;
    ov
}

/// Waits for an in-flight `OVERLAPPED` I/O while polling `p.cancelled()`.
/// On cancel, invokes `CancelIoEx` and ALWAYS waits for the kernel to release the IRP before returning,
/// guaranteeing the buffer and `OVERLAPPED` struct are never freed while still referenced by the kernel.
fn wait_overlapped(h: HANDLE, ov: &mut OVERLAPPED, p: &Progress) -> io::Result<usize> {
    let mut cancel_sent = false;
    loop {
        let w = unsafe { WaitForSingleObject(ov.hEvent, WAIT_SLICE_MS) };
        if w == WAIT_OBJECT_0_U32 {
            let mut n = 0u32;
            if unsafe { GetOverlappedResult(h, ov, &mut n, 1) } != 0 {
                return Ok(n as usize);
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) {
                return Ok(0);
            }
            return Err(err);
        }
        if w == WAIT_TIMEOUT_U32 {
            if !cancel_sent && p.cancelled() {
                unsafe { CancelIoEx(h, ov) };
                cancel_sent = true;
            }
            continue;
        }
        return Err(io::Error::last_os_error());
    }
}

/// Starts an async `ReadFile` on an `OVERLAPPED` handle. Returns `Ok(Some(n))` on immediate completion,
/// `Ok(None)` when `ERROR_IO_PENDING` (caller must call `wait_overlapped`), or `Err` on failure.
fn start_read_overlapped(h: HANDLE, buf: &mut [u8], len: usize, ov: &mut OVERLAPPED) -> io::Result<Option<usize>> {
    let mut n = 0u32;
    let ok = unsafe { ReadFile(h, buf.as_mut_ptr(), len as u32, &mut n, ov) };
    if ok != 0 {
        return Ok(Some(n as usize));
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(c) if c == ERROR_IO_PENDING as i32 => Ok(None),
        Some(c) if c == ERROR_HANDLE_EOF as i32 => Ok(Some(0)),
        _ => Err(err),
    }
}

/// Starts an async `WriteFile` on an `OVERLAPPED` handle.
fn start_write_overlapped(h: HANDLE, buf: &[u8], len: usize, ov: &mut OVERLAPPED) -> io::Result<Option<usize>> {
    let mut n = 0u32;
    let ok = unsafe { WriteFile(h, buf.as_ptr(), len as u32, &mut n, ov) };
    if ok != 0 {
        return Ok(Some(n as usize));
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
        Ok(None)
    } else {
        Err(err)
    }
}

/// Copies a single large file using double-buffered `FILE_FLAG_OVERLAPPED` async Direct I/O:
/// while chunk `k` is writing asynchronously to `dst`, chunk `k+1` is reading asynchronously from `src`.
fn copy_file_overlapped_double(
    src_h: HANDLE,
    dst_h: HANDLE,
    meta: &FileMeta,
    sector: usize,
    dst_no_buf: bool,
    bufs: &mut [AlignedBuf; 2],
    p: &Progress,
) -> io::Result<u64> {
    let ev_r = EventHandle::new()?;
    let ev_w = EventHandle::new()?;
    let mut read_off = 0u64;
    let mut write_off = 0u64;
    let mut total_written_disk = 0u64;
    let mut progress_added = 0u64;

    let read_req_len = bufs[0].cap();
    let res: io::Result<()> = (|| {
        // Prime the first read into buffer 0.
        let mut ov_r = make_overlapped(0, ev_r.0);
        let first_n = match start_read_overlapped(src_h, bufs[0].as_mut_slice(), read_req_len, &mut ov_r)? {
            Some(n) => n,
            None => wait_overlapped(src_h, &mut ov_r, p)?,
        };
        if first_n == 0 {
            return Ok(());
        }
        read_off += first_n as u64;
        let mut cur = 0usize;
        let mut cur_len = first_n;

        loop {
            if !p.wait() {
                return Err(io::Error::from_raw_os_error(ERROR_REQUEST_ABORTED as i32));
            }
            let next = cur ^ 1;
            let write_len = if dst_no_buf {
                let aligned = round_up_usize(cur_len, sector).min(bufs[cur].cap());
                if aligned > cur_len {
                    bufs[cur].as_mut_slice()[cur_len..aligned].fill(0);
                }
                aligned
            } else {
                cur_len
            };

            // Split borrow `bufs` cleanly so buffer `cur` writes while buffer `next` reads concurrently!
            let (first_half, second_half) = bufs.split_at_mut(1);
            let (w_buf, r_buf) = if cur == 0 { (&first_half[0], &mut second_half[0]) } else { (&second_half[0], &mut first_half[0]) };

            let mut ov_w = make_overlapped(write_off, ev_w.0);
            let w_imm = start_write_overlapped(dst_h, w_buf.as_slice(), write_len, &mut ov_w);

            let more_to_read = read_off < meta.size && !p.cancelled();
            let mut ov_r = make_overlapped(read_off, ev_r.0);
            let r_imm = if more_to_read {
                Some(start_read_overlapped(src_h, r_buf.as_mut_slice(), read_req_len, &mut ov_r))
            } else {
                None
            };

            // Wait for BOTH in-flight overlapped operations before releasing/reusing either buffer!
            let w_res = match w_imm {
                Ok(Some(n)) => Ok(n),
                Ok(None) => wait_overlapped(dst_h, &mut ov_w, p),
                Err(e) => Err(e),
            };
            let r_res = match r_imm {
                None => Ok(0usize),
                Some(Ok(Some(n))) => Ok(n),
                Some(Ok(None)) => wait_overlapped(src_h, &mut ov_r, p),
                Some(Err(e)) => Err(e),
            };

            let written = w_res?;
            if written < write_len {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "short overlapped WriteFile"));
            }
            write_off += write_len as u64;
            total_written_disk += write_len as u64;
            p.bytes.fetch_add(cur_len as u64, Relaxed);
            progress_added += cur_len as u64;

            let next_n = r_res?;
            if next_n == 0 {
                break;
            }
            read_off += next_n as u64;
            cur = next;
            cur_len = next_n;
        }
        Ok(())
    })();

    if let Err(e) = res {
        p.bytes.fetch_sub(progress_added, Relaxed);
        return Err(e);
    }
    if progress_added < meta.size {
        p.bytes.fetch_add(meta.size - progress_added, Relaxed);
    }
    Ok(total_written_disk)
}

/// Copies a single file on an SSD worker (using overlapped double-buffering for >= 8 MiB,
/// aligned `NO_BUFFERING` for 64 KiB..8 MiB, or fast buffered I/O for < 64 KiB).
fn copy_single_fast(
    src: &Path,
    dst: &Path,
    hint_size: u64,
    sector: usize,
    bufs: &mut [AlignedBuf; 2],
    p: &Progress,
) -> io::Result<()> {
    let want_no_buf = hint_size >= NO_BUF_MIN;
    let use_overlapped = hint_size >= OVERLAP_MIN;
    let (src_h, _src_nb) = open_src(src, want_no_buf, use_overlapped)?;
    let (meta, needs_fallback) = read_file_meta(src_h.0)?;
    if needs_fallback {
        drop(src_h);
        return copy_file(src, dst, hint_size, want_no_buf, p);
    }
    let want_dst_nb = meta.size >= NO_BUF_MIN;
    let (dst_h, dst_nb) = create_dst(dst, &meta, sector, want_dst_nb, use_overlapped)?;
    let result = if meta.size == 0 {
        finalize_dst(dst_h, dst, &meta, 0, false)
    } else if use_overlapped {
        match copy_file_overlapped_double(src_h.0, dst_h.0, &meta, sector, dst_nb, bufs, p) {
            Ok(disk_bytes) => finalize_dst(dst_h, dst, &meta, disk_bytes, dst_nb),
            Err(e) => {
                drop(dst_h);
                let _ = fs::remove_file(dst);
                Err(e)
            }
        }
    } else {
        // Synchronous aligned loop using bufs[0] (1..2 chunks for < 8 MiB files).
        let mut disk_written = 0u64;
        let mut prog_added = 0u64;
        let res: io::Result<()> = (|| {
            loop {
                if !p.wait() {
                    return Err(io::Error::from_raw_os_error(ERROR_REQUEST_ABORTED as i32));
                }
                let cap = bufs[0].cap();
                let n = read_chunk_sync(src_h.0, bufs[0].as_mut_slice(), cap)?;
                if n == 0 {
                    break;
                }
                let write_len = if dst_nb {
                    let aligned = round_up_usize(n, sector).min(cap);
                    if aligned > n {
                        bufs[0].as_mut_slice()[n..aligned].fill(0);
                    }
                    aligned
                } else {
                    n
                };
                write_chunk_sync(dst_h.0, &bufs[0].as_slice()[..write_len])?;
                disk_written += write_len as u64;
                p.bytes.fetch_add(n as u64, Relaxed);
                prog_added += n as u64;
                if (n as u64) + prog_added.saturating_sub(n as u64) >= meta.size {
                    // Check if EOF already reached (avoids an extra trailing ReadFile syscall on exact-fit files!).
                    if prog_added >= meta.size {
                        break;
                    }
                }
            }
            Ok(())
        })();
        match res {
            Ok(()) => {
                if prog_added < meta.size {
                    p.bytes.fetch_add(meta.size - prog_added, Relaxed);
                }
                finalize_dst(dst_h, dst, &meta, disk_written, dst_nb)
            }
            Err(e) => {
                p.bytes.fetch_sub(prog_added, Relaxed);
                drop(dst_h);
                let _ = fs::remove_file(dst);
                Err(e)
            }
        }
    };
    drop(src_h);
    result
}

/// Messages carried from the Reader to the Writer (shared by `DiffDiskPipeline` and `SameHddBatch`).
enum PipeMsg {
    StartFile {
        src: PathBuf,
        rel: PathBuf,
        dst: PathBuf,
        meta: FileMeta,
        want_no_buf: bool,
    },
    Chunk {
        buf: AlignedBuf,
        valid_len: usize,
        aligned_len: usize,
        last: bool,
    },
    AbortFile,
    FallbackFile {
        src: PathBuf,
        rel: PathBuf,
        dst: PathBuf,
        size: u64,
    },
}

/// Active destination file state inside the Writer (for both `DiffDiskPipeline` and `SameHddBatch`).
struct ActiveWriter {
    src: PathBuf,
    rel: PathBuf,
    dst: PathBuf,
    meta: FileMeta,
    handle: Option<OwnedHandle>,
    no_buf: bool,
    disk_written: u64,
    prog_added: u64,
    failed: bool,
}

impl ActiveWriter {
    fn abort(&mut self, p: &Progress) {
        if self.handle.take().is_some() {
            let _ = fs::remove_file(&self.dst);
        }
        if self.prog_added > 0 {
            p.bytes.fetch_sub(self.prog_added, Relaxed);
            self.prog_added = 0;
        }
        self.failed = true;
    }
}

struct CopyOutcome<'a> {
    mutated: &'a AtomicBool,
    tracker: &'a crate::undo::copies::Tracker,
    then_delete: bool,
    errors: &'a Mutex<Vec<String>>,
    skipped: &'a Mutex<HashSet<PathBuf>>,
    sector: usize,
    p: &'a Progress,
}

fn process_writer_msg(
    msg: PipeMsg,
    active: &mut Option<ActiveWriter>,
    recycle: &mut impl FnMut(AlignedBuf),
    out: &CopyOutcome<'_>,
) {
    match msg {
        PipeMsg::StartFile { src, rel, dst, meta, want_no_buf } => {
            if let Some(mut prev) = active.take() {
                prev.abort(out.p);
            }
            if !out.p.wait() {
                return;
            }
            out.p.set_current(&rel);
            match create_dst(&dst, &meta, out.sector, want_no_buf, false) {
                Ok((h, actual_nb)) => {
                    out.mutated.store(true, Relaxed);
                    if meta.size == 0 {
                        match finalize_dst(h, &dst, &meta, 0, false) {
                            Ok(()) => {
                                if !out.then_delete {
                                    out.tracker.copied(&rel, &dst);
                                }
                                out.p.files.fetch_add(1, Relaxed);
                            }
                            Err(err) => {
                                let _ = fs::remove_file(&dst);
                                out.errors.lock().unwrap_or_else(|e| e.into_inner()).push(format!("{}: {err}", src.display()));
                            }
                        }
                    } else {
                        *active = Some(ActiveWriter {
                            src,
                            rel,
                            dst,
                            meta,
                            handle: Some(h),
                            no_buf: actual_nb,
                            disk_written: 0,
                            prog_added: 0,
                            failed: false,
                        });
                    }
                }
                Err(err) => {
                    if !out.p.cancelled() {
                        out.errors.lock().unwrap_or_else(|e| e.into_inner()).push(format!("{}: {err}", src.display()));
                    }
                    *active = Some(ActiveWriter {
                        src,
                        rel,
                        dst,
                        meta,
                        handle: None,
                        no_buf: false,
                        disk_written: 0,
                        prog_added: 0,
                        failed: true,
                    });
                }
            }
        }
        PipeMsg::Chunk { buf, valid_len, aligned_len, last } => {
            let mut keep_err = None;
            let mut finished_ok = None;
            if let Some(w) = active.as_mut() {
                if !out.p.wait() {
                    w.abort(out.p);
                } else if !w.failed {
                    if let Some(ref h) = w.handle {
                        let write_len = if w.no_buf { aligned_len } else { valid_len };
                        if let Err(err) = write_chunk_sync(h.0, &buf.as_slice()[..write_len]) {
                            w.abort(out.p);
                            if !out.p.cancelled() {
                                keep_err = Some(format!("{}: {err}", w.src.display()));
                            }
                        } else {
                            w.disk_written += write_len as u64;
                            out.p.bytes.fetch_add(valid_len as u64, Relaxed);
                            w.prog_added += valid_len as u64;
                            if last {
                                let handle = w.handle.take().unwrap();
                                match finalize_dst(handle, &w.dst, &w.meta, w.disk_written, w.no_buf) {
                                    Ok(()) => {
                                        if w.prog_added < w.meta.size {
                                            out.p.bytes.fetch_add(w.meta.size - w.prog_added, Relaxed);
                                        }
                                        finished_ok = Some((w.rel.clone(), w.dst.clone()));
                                    }
                                    Err(err) => {
                                        let _ = fs::remove_file(&w.dst);
                                        out.p.bytes.fetch_sub(w.prog_added, Relaxed);
                                        w.prog_added = 0;
                                        if !out.p.cancelled() {
                                            keep_err = Some(format!("{}: {err}", w.src.display()));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            recycle(buf);
            if let Some(err) = keep_err {
                out.errors.lock().unwrap_or_else(|e| e.into_inner()).push(err);
            }
            if let Some((rel, dst)) = finished_ok {
                if !out.then_delete {
                    out.tracker.copied(&rel, &dst);
                }
                out.p.files.fetch_add(1, Relaxed);
            }
            if last {
                *active = None;
            }
        }
        PipeMsg::AbortFile => {
            if let Some(mut w) = active.take() {
                w.abort(out.p);
            }
        }
        PipeMsg::FallbackFile { src, rel, dst, size } => {
            if let Some(mut prev) = active.take() {
                prev.abort(out.p);
            }
            if !out.p.wait() {
                return;
            }
            out.p.set_current(&rel);
            match out.p.run_item(&src, || copy_file(&src, &dst, size, false, out.p)) {
                Ok(true) => {
                    out.mutated.store(true, Relaxed);
                    if !out.then_delete {
                        out.tracker.copied(&rel, &dst);
                    }
                    out.p.files.fetch_add(1, Relaxed);
                }
                Ok(false) => {
                    out.skipped.lock().unwrap_or_else(|e| e.into_inner()).insert(src);
                    out.p.total_bytes.fetch_sub(size, Relaxed);
                    out.p.total_files.fetch_sub(1, Relaxed);
                }
                Err(err) if out.p.cancelled() => {
                    if err.raw_os_error() == Some(ERROR_REQUEST_ABORTED as i32) {
                        let _ = fs::remove_file(&dst);
                    }
                }
                Err(err) => {
                    if fs::symlink_metadata(&dst).is_ok() {
                        out.mutated.store(true, Relaxed);
                    }
                    out.errors.lock().unwrap_or_else(|e| e.into_inner()).push(format!("{}: {err}", src.display()));
                }
            }
        }
    }
}

/// Separate-disk Read/Write separated pipeline (e.g. SSD↔HDD, HDD↔HDD).
/// One dedicated Reader thread fills a bounded pool of 4 MiB aligned buffers (up to 128 MiB) while
/// one dedicated Writer thread writes them sequentially to the destination disk in parallel.
fn run_diff_disk_pipeline(
    files: &[&Entry],
    to: &Path,
    slots: usize,
    out: &CopyOutcome<'_>,
) {
    let (free_tx, free_rx) = mpsc::channel::<AlignedBuf>();
    let (work_tx, work_rx) = mpsc::channel::<PipeMsg>();
    let mut allocated = 0usize;
    for _ in 0..slots {
        if let Some(b) = AlignedBuf::new(CHUNK_SIZE) {
            let _ = free_tx.send(b);
            allocated += 1;
        }
    }
    if allocated == 0 {
        // VirtualAlloc failed (extreme memory pressure): fall back cleanly to CopyFileExW.
        for e in files {
            if !out.p.wait() { break; }
            let dst = to.join(&e.1);
            let mut active = None;
            process_writer_msg(
                PipeMsg::FallbackFile { src: e.0.clone(), rel: e.1.clone(), dst, size: e.2.unwrap() },
                &mut active,
                &mut |_| {},
                out,
            );
        }
        return;
    }

    std::thread::scope(|s| {
        // Writer thread
        let writer = s.spawn(move || {
            background_io();
            let mut active: Option<ActiveWriter> = None;
            let mut recycle = |buf: AlignedBuf| {
                let _ = free_tx.send(buf);
            };
            while let Ok(msg) = work_rx.recv() {
                process_writer_msg(msg, &mut active, &mut recycle, out);
            }
            if let Some(mut w) = active.take() {
                w.abort(out.p);
            }
        });

        // Reader runs on current thread (already in background_io mode).
        for e in files {
            if !out.p.wait() {
                break;
            }
            let size = e.2.unwrap();
            let dst = to.join(&e.1);
            let want_nb = size >= NO_BUF_MIN;

            // Open source with "file in use" retry/skip integration.
            let mut opened: Option<(OwnedHandle, bool)> = None;
            let open_res = out.p.run_item(&e.0, || {
                opened = Some(open_src(&e.0, want_nb, false)?);
                Ok(())
            });
            let (src_h, _src_nb) = match open_res {
                Ok(true) => opened.unwrap(),
                Ok(false) => {
                    out.skipped.lock().unwrap_or_else(|x| x.into_inner()).insert(e.0.clone());
                    out.p.total_bytes.fetch_sub(size, Relaxed);
                    out.p.total_files.fetch_sub(1, Relaxed);
                    continue;
                }
                Err(err) => {
                    if !out.p.cancelled() {
                        out.errors.lock().unwrap_or_else(|x| x.into_inner()).push(format!("{}: {err}", e.0.display()));
                    }
                    continue;
                }
            };

            let (meta, needs_fallback) = match read_file_meta(src_h.0) {
                Ok(v) => v,
                Err(err) => {
                    if !out.p.cancelled() {
                        out.errors.lock().unwrap_or_else(|x| x.into_inner()).push(format!("{}: {err}", e.0.display()));
                    }
                    continue;
                }
            };
            if needs_fallback {
                drop(src_h);
                if work_tx.send(PipeMsg::FallbackFile { src: e.0.clone(), rel: e.1.clone(), dst, size }).is_err() {
                    break;
                }
                continue;
            }

            let use_dst_nb = meta.size >= NO_BUF_MIN;
            if work_tx.send(PipeMsg::StartFile { src: e.0.clone(), rel: e.1.clone(), dst, meta, want_no_buf: use_dst_nb }).is_err() {
                break;
            }
            if meta.size == 0 {
                continue;
            }

            let mut read_so_far = 0u64;
            let mut read_failed = false;
            loop {
                if !out.p.wait() {
                    let _ = work_tx.send(PipeMsg::AbortFile);
                    read_failed = true;
                    break;
                }
                let Ok(mut buf) = free_rx.recv() else {
                    read_failed = true;
                    break;
                };
                if !out.p.wait() {
                    drop(buf);
                    let _ = work_tx.send(PipeMsg::AbortFile);
                    read_failed = true;
                    break;
                }
                let cap = buf.cap();
                match read_chunk_sync(src_h.0, buf.as_mut_slice(), cap) {
                    Ok(0) => {
                        // Unexpected early EOF (file shrunk while reading): send empty finalizer or abort.
                        let _ = work_tx.send(PipeMsg::AbortFile);
                        read_failed = true;
                        break;
                    }
                    Ok(n) => {
                        read_so_far += n as u64;
                        let last = read_so_far >= meta.size;
                        let aligned_len = if use_dst_nb {
                            let a = round_up_usize(n, out.sector).min(cap);
                            if a > n {
                                buf.as_mut_slice()[n..a].fill(0);
                            }
                            a
                        } else {
                            n
                        };
                        if work_tx.send(PipeMsg::Chunk { buf, valid_len: n, aligned_len, last }).is_err() {
                            read_failed = true;
                            break;
                        }
                        if last {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = work_tx.send(PipeMsg::AbortFile);
                        if !out.p.cancelled() {
                            out.errors.lock().unwrap_or_else(|x| x.into_inner()).push(format!("{}: {err}", e.0.display()));
                        }
                        read_failed = true;
                        break;
                    }
                }
            }
            if read_failed && out.p.cancelled() {
                break;
            }
        }
        drop(work_tx);
        let _ = writer.join();
    });
}

/// Same-HDD batch copy mode (FastCopy's signature same-disk optimization):
/// reads sequentially until the entire aligned buffer pool (up to 128 MiB) is full,
/// then switches to sequential writes to flush the whole batch with minimal head seeks.
fn run_same_hdd_batch(
    files: &[&Entry],
    to: &Path,
    slots: usize,
    out: &CopyOutcome<'_>,
) {
    let mut pool: Vec<AlignedBuf> = (0..slots).filter_map(|_| AlignedBuf::new(CHUNK_SIZE)).collect();
    if pool.is_empty() {
        for e in files {
            if !out.p.wait() { break; }
            let dst = to.join(&e.1);
            let mut active = None;
            process_writer_msg(
                PipeMsg::FallbackFile { src: e.0.clone(), rel: e.1.clone(), dst, size: e.2.unwrap() },
                &mut active,
                &mut |_| {},
                out,
            );
        }
        return;
    }

    let mut batch: Vec<PipeMsg> = Vec::with_capacity(slots * 2);
    let mut active: Option<ActiveWriter> = None;

    let flush = |batch: &mut Vec<PipeMsg>, pool: &mut Vec<AlignedBuf>, active: &mut Option<ActiveWriter>| {
        let mut recycle = |buf: AlignedBuf| pool.push(buf);
        for msg in batch.drain(..) {
            process_writer_msg(msg, active, &mut recycle, out);
        }
    };

    for e in files {
        if !out.p.wait() {
            break;
        }
        let size = e.2.unwrap();
        let dst = to.join(&e.1);
        let want_nb = size >= NO_BUF_MIN;

        let mut opened: Option<(OwnedHandle, bool)> = None;
        let open_res = out.p.run_item(&e.0, || {
            opened = Some(open_src(&e.0, want_nb, false)?);
            Ok(())
        });
        let (src_h, _) = match open_res {
            Ok(true) => opened.unwrap(),
            Ok(false) => {
                out.skipped.lock().unwrap_or_else(|x| x.into_inner()).insert(e.0.clone());
                out.p.total_bytes.fetch_sub(size, Relaxed);
                out.p.total_files.fetch_sub(1, Relaxed);
                continue;
            }
            Err(err) => {
                if !out.p.cancelled() {
                    out.errors.lock().unwrap_or_else(|x| x.into_inner()).push(format!("{}: {err}", e.0.display()));
                }
                continue;
            }
        };

        let (meta, needs_fallback) = match read_file_meta(src_h.0) {
            Ok(v) => v,
            Err(err) => {
                if !out.p.cancelled() {
                    out.errors.lock().unwrap_or_else(|x| x.into_inner()).push(format!("{}: {err}", e.0.display()));
                }
                continue;
            }
        };
        if needs_fallback {
            drop(src_h);
            flush(&mut batch, &mut pool, &mut active);
            let mut recycle = |buf: AlignedBuf| pool.push(buf);
            process_writer_msg(
                PipeMsg::FallbackFile { src: e.0.clone(), rel: e.1.clone(), dst, size },
                &mut active,
                &mut recycle,
                out,
            );
            continue;
        }

        let use_dst_nb = meta.size >= NO_BUF_MIN;
        batch.push(PipeMsg::StartFile { src: e.0.clone(), rel: e.1.clone(), dst, meta, want_no_buf: use_dst_nb });
        if meta.size == 0 {
            continue;
        }

        let mut read_so_far = 0u64;
        loop {
            if !out.p.wait() {
                batch.push(PipeMsg::AbortFile);
                break;
            }
            if pool.is_empty() {
                flush(&mut batch, &mut pool, &mut active);
                if !out.p.wait() {
                    batch.push(PipeMsg::AbortFile);
                    break;
                }
            }
            let Some(mut buf) = pool.pop() else {
                batch.push(PipeMsg::AbortFile);
                break;
            };
            let cap = buf.cap();
            match read_chunk_sync(src_h.0, buf.as_mut_slice(), cap) {
                Ok(0) => {
                    pool.push(buf);
                    batch.push(PipeMsg::AbortFile);
                    break;
                }
                Ok(n) => {
                    read_so_far += n as u64;
                    let last = read_so_far >= meta.size;
                    let aligned_len = if use_dst_nb {
                        let a = round_up_usize(n, out.sector).min(cap);
                        if a > n {
                            buf.as_mut_slice()[n..a].fill(0);
                        }
                        a
                    } else {
                        n
                    };
                    batch.push(PipeMsg::Chunk { buf, valid_len: n, aligned_len, last });
                    if last {
                        break;
                    }
                }
                Err(err) => {
                    pool.push(buf);
                    batch.push(PipeMsg::AbortFile);
                    if !out.p.cancelled() {
                        out.errors.lock().unwrap_or_else(|x| x.into_inner()).push(format!("{}: {err}", e.0.display()));
                    }
                    break;
                }
            }
        }
    }
    flush(&mut batch, &mut pool, &mut active);
    if let Some(mut w) = active.take() {
        w.abort(out.p);
    }
}

/// Multi-threaded Direct I/O worker pool for SSD↔SSD and Same-SSD copies.
/// Each worker keeps two 4 MiB page-aligned buffers for overlapped double-buffering on large files.
fn run_ssd_parallel(
    files: &[&Entry],
    to: &Path,
    workers: usize,
    out: &CopyOutcome<'_>,
) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..workers.max(1) {
            s.spawn(|| {
                background_io();
                let mut bufs = match (AlignedBuf::new(CHUNK_SIZE), AlignedBuf::new(CHUNK_SIZE)) {
                    (Some(a), Some(b)) => Some([a, b]),
                    _ => None,
                };
                while out.p.wait() {
                    let Some(e) = files.get(next.fetch_add(1, Relaxed)) else { break };
                    if !out.p.wait() { break; }
                    out.p.set_current(&e.1);
                    let dst = to.join(&e.1);
                    let size = e.2.unwrap();
                    let run_res = out.p.run_item(&e.0, || {
                        if let Some(ref mut pair) = bufs {
                            copy_single_fast(&e.0, &dst, size, out.sector, pair, out.p)
                        } else {
                            copy_file(&e.0, &dst, size, true, out.p)
                        }
                    });
                    match run_res {
                        Ok(true) => {
                            out.mutated.store(true, Relaxed);
                            if !out.then_delete {
                                out.tracker.copied(&e.1, &dst);
                            }
                            out.p.files.fetch_add(1, Relaxed);
                        }
                        Ok(false) => {
                            out.skipped.lock().unwrap_or_else(|x| x.into_inner()).insert(e.0.clone());
                            out.p.total_bytes.fetch_sub(size, Relaxed);
                            out.p.total_files.fetch_sub(1, Relaxed);
                        }
                        Err(err) if out.p.cancelled() => {
                            if err.raw_os_error() == Some(ERROR_REQUEST_ABORTED as i32) {
                                let _ = fs::remove_file(&dst);
                            }
                        }
                        Err(err) => {
                            if fs::symlink_metadata(&dst).is_ok() {
                                out.mutated.store(true, Relaxed);
                            }
                            out.errors.lock().unwrap_or_else(|x| x.into_inner()).push(format!("{}: {err}", e.0.display()));
                        }
                    }
                }
            });
        }
    });
}

/// Entry point invoked by `copy::copy_now` for all FastCopy-accelerated modes.
/// Sets the progress engine mode badge and dispatches to the optimal storage-aware pipeline.
pub(super) fn run_files(
    mode: CopyMode,
    from: &[PathBuf],
    files: &mut [&Entry],
    to: &Path,
    total_bytes: u64,
    then_delete: bool,
    mutated: &AtomicBool,
    tracker: &crate::undo::copies::Tracker,
    errors: &Mutex<Vec<String>>,
    skipped: &Mutex<HashSet<PathBuf>>,
    p: &Progress,
) {
    let sector = from
        .iter()
        .map(|s| volume_sector_size(s))
        .fold(volume_sector_size(to), usize::max);
    let avail = available_ram_bytes();
    let out = CopyOutcome { mutated, tracker, then_delete, errors, skipped, sector, p };
    match mode {
        CopyMode::DiffDiskPipeline => {
            let slots = plan_slot_count(total_bytes, avail, 2);
            p.set_mode(mode.label((slots * CHUNK_SIZE) >> 20));
            run_diff_disk_pipeline(files, to, slots, &out);
        }
        CopyMode::SameHddBatch => {
            let slots = plan_slot_count(total_bytes, avail, 1);
            p.set_mode(mode.label((slots * CHUNK_SIZE) >> 20));
            run_same_hdd_batch(files, to, slots, &out);
        }
        CopyMode::DiffSsdPipeline => {
            files.sort_by_key(|e| std::cmp::Reverse(e.2)); // big ones first for optimal multi-queue SSD balance
            let workers = files.len().clamp(1, 4);
            p.set_mode(mode.label((workers * 2 * CHUNK_SIZE) >> 20));
            run_ssd_parallel(files, to, workers, &out);
        }
        CopyMode::SameSsdDirect => {
            files.sort_by_key(|e| std::cmp::Reverse(e.2));
            let workers = files.len().clamp(1, 4);
            p.set_mode(mode.label((workers * 2 * CHUNK_SIZE) >> 20));
            run_ssd_parallel(files, to, workers, &out);
        }
        CopyMode::Standard => unreachable!("Standard mode is handled by CopyFileExW path"),
    }
    let _ = Copied::Cancelled; // keep super::copy import live even under future refactors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_and_slot_planning_stay_aligned_and_bounded() {
        assert_eq!(round_up_usize(0, 4096), 0);
        assert_eq!(round_up_usize(1, 4096), 4096);
        assert_eq!(round_up_usize(4096, 4096), 4096);
        assert_eq!(round_up_usize(4097, 4096), 8192);
        assert_eq!(round_up_u64(5_000_003, 4096), 5_001_216);

        // Large job with ample RAM (16 GiB free) gets full 128 MiB = 32 slots.
        assert_eq!(plan_slot_count(10 << 30, 16 << 30, 2), 32);
        // Tight RAM (256 MiB free -> 1/8 = 32 MiB = 8 slots).
        assert_eq!(plan_slot_count(10 << 30, 256 << 20, 2), 8);
        // Tiny job (1 MiB) stays lightweight at min_slots.
        assert_eq!(plan_slot_count(1 << 20, 16 << 30, 1), 1);
        assert_eq!(plan_slot_count(1 << 20, 16 << 30, 2), 2);
        // Medium job (20 MiB) allocates only 5 slots (20 MiB).
        assert_eq!(plan_slot_count(20 << 20, 16 << 30, 2), 5);
    }

    #[test]
    fn aligned_buf_is_page_aligned_and_writable() {
        let mut b = AlignedBuf::new(CHUNK_SIZE).expect("VirtualAlloc");
        assert_eq!(b.as_slice().as_ptr() as usize % 4096, 0);
        assert_eq!(b.cap(), CHUNK_SIZE);
        b.as_mut_slice()[0] = 0xAA;
        b.as_mut_slice()[CHUNK_SIZE - 1] = 0x55;
        assert_eq!(b.as_slice()[0], 0xAA);
        assert_eq!(b.as_slice()[CHUNK_SIZE - 1], 0x55);
    }

    #[test]
    #[allow(clippy::permissions_set_readonly_false)]
    fn direct_io_pipelines_preserve_exact_bytes_odd_sizes_and_timestamps() {
        use std::time::{Duration, SystemTime};

        let root = std::env::temp_dir().join(format!("rx-fastcopy-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src_dir = root.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();

        // Cover 0 B, tiny (< 64 KiB), unaligned > 64 KiB (Direct I/O + EOF trim), exact 4 KiB multiple,
        // and > 8 MiB (overlapped double-buffered Direct I/O).
        let specs: [(&str, usize); 5] = [
            ("empty.bin", 0),
            ("tiny.txt", 137),
            ("unaligned_direct.bin", 131_077), // 128 KiB + 5 bytes
            ("exact_sector.bin", 4 * 1024 * 1024),
            ("large_overlap.bin", 9 * 1024 * 1024 + 123), // > OVERLAP_MIN + odd tail
        ];
        let mut entries: Vec<Entry> = Vec::new();
        for (idx, (name, len)) in specs.iter().enumerate() {
            let p = src_dir.join(name);
            let data: Vec<u8> = (0..*len).map(|i| ((i.wrapping_mul(31) ^ (idx * 17)) & 0xFF) as u8).collect();
            std::fs::write(&p, &data).unwrap();
            entries.push((p, PathBuf::from(name), Some(*len as u64)));
        }
        // Give one file a past timestamp and read-only attribute to verify metadata preservation.
        let ro_src = src_dir.join("tiny.txt");
        let mut perm = std::fs::metadata(&ro_src).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&ro_src, perm).unwrap();

        for (tag, mode) in [
            ("diff_pipe", CopyMode::DiffDiskPipeline),
            ("same_hdd", CopyMode::SameHddBatch),
            ("diff_ssd", CopyMode::DiffSsdPipeline),
            ("same_ssd", CopyMode::SameSsdDirect),
        ] {
            let dst_dir = root.join(tag);
            std::fs::create_dir_all(&dst_dir).unwrap();
            let p = Progress::new(format!("test-{tag}"));
            let total_bytes: u64 = entries.iter().filter_map(|e| e.2).sum();
            p.total_files.store(entries.len() as u64, Relaxed);
            p.total_bytes.store(total_bytes, Relaxed);

            let mutated = AtomicBool::new(false);
            let tracker = crate::undo::copies::Tracker::default();
            let errors = Mutex::new(Vec::new());
            let skipped = Mutex::new(HashSet::new());
            let mut file_refs: Vec<&Entry> = entries.iter().collect();

            run_files(
                mode,
                std::slice::from_ref(&src_dir),
                &mut file_refs,
                &dst_dir,
                total_bytes,
                false,
                &mutated,
                &tracker,
                &errors,
                &skipped,
                &p,
            );

            assert!(errors.into_inner().unwrap().is_empty(), "{tag}: unexpected errors");
            assert!(mutated.load(Relaxed), "{tag}: should mark mutated");
            assert_eq!(p.files.load(Relaxed), entries.len() as u64, "{tag}: file count");
            assert_eq!(p.bytes.load(Relaxed), total_bytes, "{tag}: byte count");
            assert!(!p.mode_text().is_empty(), "{tag}: mode label should be populated");

            for (name, len) in specs {
                let src_p = src_dir.join(name);
                let dst_p = dst_dir.join(name);
                let sm = std::fs::metadata(&src_p).unwrap();
                let dm = std::fs::metadata(&dst_p).unwrap();
                assert_eq!(dm.len(), len as u64, "{tag}/{name}: exact size mismatch");
                let dt = sm.modified().unwrap().duration_since(dm.modified().unwrap()).unwrap_or_else(|e| e.duration());
                assert!(dt <= Duration::from_secs(2), "{tag}/{name}: timestamp drift {dt:?}");
                assert_eq!(std::fs::read(&src_p).unwrap(), std::fs::read(&dst_p).unwrap(), "{tag}/{name}: byte mismatch");
            }
            assert!(std::fs::metadata(dst_dir.join("tiny.txt")).unwrap().permissions().readonly(), "{tag}: readonly preserved");
            // Clear readonly so cleanup succeeds.
            let mut dp = std::fs::metadata(dst_dir.join("tiny.txt")).unwrap().permissions();
            dp.set_readonly(false);
            let _ = std::fs::set_permissions(dst_dir.join("tiny.txt"), dp);
        }

        let mut sp = std::fs::metadata(&ro_src).unwrap().permissions();
        sp.set_readonly(false);
        let _ = std::fs::set_permissions(&ro_src, sp);
        let _ = SystemTime::now();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fastcopy_never_overwrites_existing_destination_and_handles_cancel() {
        let root = std::env::temp_dir().join(format!("rx-fastcopy-edge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (src_dir, dst_dir) = (root.join("src"), root.join("dst"));
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();

        let src_file = src_dir.join("clash.bin");
        let dst_file = dst_dir.join("clash.bin");
        std::fs::write(&src_file, vec![0xAAu8; 100_000]).unwrap();
        std::fs::write(&dst_file, b"keep-me").unwrap();

        for mode in [CopyMode::DiffDiskPipeline, CopyMode::SameHddBatch, CopyMode::DiffSsdPipeline] {
            let p = Progress::new("clash".into());
            let entries = [(src_file.clone(), PathBuf::from("clash.bin"), Some(100_000u64))];
            let mut refs: Vec<&Entry> = entries.iter().collect();
            let mutated = AtomicBool::new(false);
            let tracker = crate::undo::copies::Tracker::default();
            let errors = Mutex::new(Vec::new());
            let skipped = Mutex::new(HashSet::new());

            run_files(mode, std::slice::from_ref(&src_dir), &mut refs, &dst_dir, 100_000, false, &mutated, &tracker, &errors, &skipped, &p);
            assert_eq!(errors.into_inner().unwrap().len(), 1, "{mode:?} should report existing file error");
            assert_eq!(std::fs::read(&dst_file).unwrap(), b"keep-me", "{mode:?} must never clobber existing destination");
        }

        // Pre-cancelled job must write nothing and record no errors.
        let dst_cancel = root.join("cancel");
        std::fs::create_dir_all(&dst_cancel).unwrap();
        let p = Progress::new("cancel".into());
        p.cancel.store(true, Relaxed);
        let entries = [(src_file.clone(), PathBuf::from("clash.bin"), Some(100_000u64))];
        let mut refs: Vec<&Entry> = entries.iter().collect();
        let mutated = AtomicBool::new(false);
        let tracker = crate::undo::copies::Tracker::default();
        let errors = Mutex::new(Vec::new());
        let skipped = Mutex::new(HashSet::new());
        run_files(CopyMode::DiffDiskPipeline, std::slice::from_ref(&src_dir), &mut refs, &dst_cancel, 100_000, false, &mutated, &tracker, &errors, &skipped, &p);
        assert!(errors.into_inner().unwrap().is_empty());
        assert!(!dst_cancel.join("clash.bin").exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
