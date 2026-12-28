use super::*;
use super::deflate::{CHUNK, WIN, deflate, deflate_chunk};
use crate::exact as fs;
use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

// ---------- ZIP container: writing ----------

pub(super) const U32_MAX: u64 = 0xFFFF_FFFF;

/// ZIP Central Directory "version made by" host OS = UNIX (3) + ZIP 4.5 (ZIP64).
/// Setting UNIX host OS alongside explicit POSIX mode bits guarantees macOS Archive Utility / `unzip` / Linux
/// extract directories as `0755` (rwxr-xr-x) and files as `0644` (rw-r--r--) instead of broken read-only permissions,
/// while keeping standard MS-DOS attributes in the low 16 bits for Windows.
const MADE_BY_UNIX_45: u16 = 45 | (3 << 8);
const EXT_ATTR_DIR: u32 = (0o040_755u32 << 16) | 0x10;
const EXT_ATTR_FILE: u32 = (0o100_644u32 << 16) | 0x20;

/// Sets the current worker thread to `THREAD_PRIORITY_BELOW_NORMAL` so heavy parallel ZIP compression
/// yields immediately to interactive foreground apps and UI without stalling when the PC is idle.
pub(crate) fn set_worker_below_normal() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

/// A file compressed in memory by a worker thread, ready to be written.
pub struct Prepared {
    name: String,
    time: (u16, u16),
    method: u16,
    crc: u32,
    usize: u64,
    data: Vec<u8>,
}

impl Prepared {
    pub fn uncompressed_size(&self) -> u64 {
        self.usize
    }
}

/// Compresses an already-read in-memory buffer into a `Prepared` ZIP entry (pure CPU, zero disk I/O).
pub fn prepare_bytes(name: String, time: (u16, u16), raw: Vec<u8>) -> Prepared {
    let crc = crc32(0, &raw);
    if raw.is_empty() || super::deflate::looks_random(&raw) {
        return Prepared { name, time, method: 0, crc, usize: raw.len() as u64, data: raw };
    }
    let data = deflate(&raw);
    if data.len() >= raw.len() {
        return Prepared { name, time, method: 0, crc, usize: raw.len() as u64, data: raw };
    }
    Prepared { name, time, method: 8, crc, usize: raw.len() as u64, data }
}

/// Reads and compresses one file (the caller keeps these bounded in memory).
pub fn prepare(name: String, path: &Path) -> io::Result<Prepared> {
    let raw = fs::read(path)?;
    let time = dos_time(path);
    Ok(prepare_bytes(name, time, raw))
}

struct Cd {
    name: String,
    time: (u16, u16),
    method: u16,
    crc: u32,
    csize: u64,
    usize: u64,
    offset: u64,
    dir: bool,
    stream: bool,
}

pub struct Writer<W: Write> {
    w: W,
    pos: u64,
    cd: Vec<Cd>,
    limit: u64, // sizes and offsets from here on need ZIP64 fields
}

fn le16(v: &mut Vec<u8>, x: u16) { v.extend_from_slice(&x.to_le_bytes()); }
fn le32(v: &mut Vec<u8>, x: u32) { v.extend_from_slice(&x.to_le_bytes()); }
fn le64(v: &mut Vec<u8>, x: u64) { v.extend_from_slice(&x.to_le_bytes()); }

fn read_full_chunk(f: &mut std::fs::File) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; CHUNK];
    let mut n = 0usize;
    while n < CHUNK {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    buf.truncate(n);
    Ok(buf)
}

struct StreamWork {
    seq: usize,
    dict: Vec<u8>,
    chunk: Vec<u8>,
    is_last: bool,
}

struct StreamDone {
    seq: usize,
    compressed: Vec<u8>,
    hasher: crc32fast::Hasher,
    raw_len: u64,
}

impl<W: Write> Writer<W> {
    pub fn new(w: W) -> Self {
        Writer { w, pos: 0, cd: vec![], limit: U32_MAX }
    }

    /// Tests: ZIP64 fields from a small size on, to exercise them without gigabytes.
    #[cfg(test)]
    pub(super) fn with_limit(mut self, limit: u64) -> Self {
        self.limit = limit;
        self
    }

    fn put(&mut self, b: &[u8]) -> io::Result<()> {
        self.w.write_all(b)?;
        self.pos += b.len() as u64;
        Ok(())
    }

    pub fn add_dir(&mut self, name: &str, time: (u16, u16)) -> io::Result<()> {
        let name = format!("{}/", name.trim_end_matches('/'));
        let offset = self.pos;
        let mut h = vec![];
        local_header(&mut h, &name, time, 0, 0, 0, 0, false);
        self.put(&h)?;
        self.cd.push(Cd { name, time, method: 0, crc: 0, csize: 0, usize: 0, offset, dir: true, stream: false });
        Ok(())
    }

    pub fn add_prepared(&mut self, f: Prepared) -> io::Result<()> {
        let offset = self.pos;
        let mut h = vec![];
        local_header(&mut h, &f.name, f.time, f.method, f.crc, f.data.len() as u32, f.usize as u32, false);
        self.put(&h)?;
        self.put(&f.data)?;
        self.cd.push(Cd { name: f.name, time: f.time, method: f.method, crc: f.crc, csize: f.data.len() as u64, usize: f.usize, offset, dir: false, stream: false });
        Ok(())
    }

    /// Streams a large file from disk using `add_stream_parallel` with default concurrency.
    #[cfg(test)]
    pub fn add_stream(&mut self, name: String, path: &Path, done: impl FnMut(u64) -> bool) -> io::Result<()> {
        self.add_stream_parallel(name, path, 2, done)
    }

    /// Streams a large file from disk using `pigz`-style chunk-parallel SIMD Deflate (`workers` low-priority CPU threads
    /// fed by 1 sequential reader thread, bounded memory, 32 KiB cross-chunk dictionary seeding, and parallel CRC-32 combine).
    /// Produces a 100% standard RFC 1951 Deflate + ZIP64 data descriptor entry compatible with every unzipper.
    pub fn add_stream_parallel(
        &mut self,
        name: String,
        path: &Path,
        workers: usize,
        mut done: impl FnMut(u64) -> bool,
    ) -> io::Result<()> {
        let workers = workers.max(1);
        let time = dos_time(path);
        let mut f = fs::File::open(path)?;
        let offset = self.pos;
        let mut h = vec![];
        local_header(&mut h, &name, time, 8, 0, U32_MAX as u32, U32_MAX as u32, true);
        self.put(&h)?;

        let mut total_crc = crc32fast::Hasher::new();
        let (mut total, mut csize) = (0u64, 0u64);

        let first = read_full_chunk(&mut f)?;
        if first.is_empty() {
            // Empty streamed file: valid final empty Deflate block (`BFINAL=1`, fixed Huffman EOB).
            let empty_stream = [0x03u8, 0x00];
            csize += empty_stream.len() as u64;
            self.put(&empty_stream)?;
        } else {
            let cancel = AtomicBool::new(false);
            let queue_cap = (workers * 2).max(2);
            let (work_tx, work_rx) = mpsc::sync_channel::<io::Result<StreamWork>>(queue_cap);
            let work_rx = Arc::new(Mutex::new(work_rx));
            let (done_tx, done_rx) = mpsc::sync_channel::<io::Result<StreamDone>>(queue_cap);

            std::thread::scope(|s| -> io::Result<()> {
                let cancel_r = &cancel;
                s.spawn(move || {
                    set_worker_below_normal();
                    let mut cur = first;
                    let mut prev_tail = Vec::new();
                    let mut seq = 0usize;
                    loop {
                        if cancel_r.load(Relaxed) {
                            break;
                        }
                        let next = match read_full_chunk(&mut f) {
                            Ok(b) => b,
                            Err(e) => {
                                let _ = work_tx.send(Err(e));
                                break;
                            }
                        };
                        let is_last = next.is_empty();
                        let next_tail = if is_last {
                            Vec::new()
                        } else {
                            let start = cur.len().saturating_sub(WIN);
                            cur[start..].to_vec()
                        };
                        let job = StreamWork {
                            seq,
                            dict: std::mem::take(&mut prev_tail),
                            chunk: cur,
                            is_last,
                        };
                        if work_tx.send(Ok(job)).is_err() || is_last {
                            break;
                        }
                        prev_tail = next_tail;
                        cur = next;
                        seq += 1;
                    }
                });

                for _ in 0..workers {
                    let rx = Arc::clone(&work_rx);
                    let tx = done_tx.clone();
                    let cancel_w = &cancel;
                    s.spawn(move || {
                        set_worker_below_normal();
                        loop {
                            if cancel_w.load(Relaxed) {
                                break;
                            }
                            let next = {
                                let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
                                guard.recv()
                            };
                            let Ok(item) = next else { break };
                            let res = item.map(|w| {
                                let mut hasher = crc32fast::Hasher::new();
                                hasher.update(&w.chunk);
                                let raw_len = w.chunk.len() as u64;
                                let dict = (!w.dict.is_empty()).then_some(w.dict.as_slice());
                                let compressed = deflate_chunk(dict, &w.chunk, w.is_last);
                                StreamDone { seq: w.seq, compressed, hasher, raw_len }
                            });
                            if tx.send(res).is_err() {
                                break;
                            }
                        }
                    });
                }
                drop(work_rx);
                drop(done_tx);

                let mut pending: BTreeMap<usize, StreamDone> = BTreeMap::new();
                let mut next_seq = 0usize;
                for msg in &done_rx {
                    let item = match msg {
                        Ok(d) => d,
                        Err(e) => {
                            cancel.store(true, Relaxed);
                            drop(done_rx);
                            return Err(e);
                        }
                    };
                    pending.insert(item.seq, item);
                    while let Some(ready) = pending.remove(&next_seq) {
                        total_crc.combine(&ready.hasher);
                        total += ready.raw_len;
                        csize += ready.compressed.len() as u64;
                        if let Err(e) = self.put(&ready.compressed) {
                            cancel.store(true, Relaxed);
                            drop(done_rx);
                            return Err(e);
                        }
                        if !done(ready.raw_len) {
                            cancel.store(true, Relaxed);
                            drop(done_rx);
                            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                        }
                        next_seq += 1;
                    }
                }
                Ok(())
            })?;
        }

        let crc = total_crc.finalize();
        let mut dd = vec![];
        le32(&mut dd, 0x0807_4b50);
        le32(&mut dd, crc);
        le64(&mut dd, csize);
        le64(&mut dd, total);
        self.put(&dd)?;
        self.cd.push(Cd { name, time, method: 8, crc, csize, usize: total, offset, dir: false, stream: true });
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<W> {
        let start = self.pos;
        let mut v = vec![];
        for e in &self.cd {
            let mut x = vec![]; // zip64 extra: only the fields that do not fit 32 bits, in this order
            let (us, cs, of) = (e.usize >= self.limit, e.csize >= self.limit, e.offset >= self.limit);
            if us {
                le64(&mut x, e.usize);
            }
            if cs {
                le64(&mut x, e.csize);
            }
            if of {
                le64(&mut x, e.offset);
            }
            let big = |b: bool, v: u64| if b { U32_MAX as u32 } else { v as u32 };
            le32(&mut v, 0x0201_4b50);
            le16(&mut v, MADE_BY_UNIX_45);
            le16(&mut v, if e.stream || !x.is_empty() { 45 } else { 20 });
            le16(&mut v, 0x0800 | if e.stream { 8 } else { 0 }); // UTF-8 names (+ data descriptor)
            le16(&mut v, e.method);
            le16(&mut v, e.time.0);
            le16(&mut v, e.time.1);
            le32(&mut v, e.crc);
            le32(&mut v, big(cs, e.csize));
            le32(&mut v, big(us, e.usize));
            le16(&mut v, e.name.len() as u16);
            le16(&mut v, if x.is_empty() { 0 } else { x.len() as u16 + 4 });
            le16(&mut v, 0);
            le16(&mut v, 0);
            le16(&mut v, 0);
            le32(&mut v, if e.dir { EXT_ATTR_DIR } else { EXT_ATTR_FILE });
            le32(&mut v, big(of, e.offset));
            v.extend_from_slice(e.name.as_bytes());
            if !x.is_empty() {
                le16(&mut v, 1);
                le16(&mut v, x.len() as u16);
                v.extend_from_slice(&x);
            }
        }
        let (n, size) = (self.cd.len() as u64, v.len() as u64);
        let z64 = n >= 0xFFFF || start >= self.limit || size >= self.limit;
        if z64 {
            let z = start + size;
            le32(&mut v, 0x0606_4b50); // zip64 end of central directory
            le64(&mut v, 44);
            le16(&mut v, 45);
            le16(&mut v, 45);
            le32(&mut v, 0);
            le32(&mut v, 0);
            le64(&mut v, n);
            le64(&mut v, n);
            le64(&mut v, size);
            le64(&mut v, start);
            le32(&mut v, 0x0706_4b50); // locator
            le32(&mut v, 0);
            le64(&mut v, z);
            le32(&mut v, 1);
        }
        le32(&mut v, 0x0605_4b50);
        le16(&mut v, 0);
        le16(&mut v, 0);
        let sat = |v: u64, m: u64| if z64 { m } else { v }; // with a ZIP64 directory the old fields hold the markers
        le16(&mut v, sat(n, 0xFFFF) as u16);
        le16(&mut v, sat(n, 0xFFFF) as u16);
        le32(&mut v, sat(size, U32_MAX) as u32);
        le32(&mut v, sat(start, U32_MAX) as u32);
        le16(&mut v, 0);
        self.put(&v)?;
        self.w.flush()?;
        Ok(self.w)
    }
}

#[allow(clippy::too_many_arguments)]
fn local_header(h: &mut Vec<u8>, name: &str, time: (u16, u16), method: u16, crc: u32, csize: u32, usize: u32, stream: bool) {
    le32(h, 0x0403_4b50);
    le16(h, if stream { 45 } else { 20 });
    le16(h, 0x0800 | if stream { 8 } else { 0 });
    le16(h, method);
    le16(h, time.0);
    le16(h, time.1);
    le32(h, crc);
    le32(h, csize);
    le32(h, usize);
    le16(h, name.len() as u16);
    le16(h, if stream { 20 } else { 0 });
    h.extend_from_slice(name.as_bytes());
    if stream {
        le16(h, 1); // zip64 extra: the real sizes follow in the data descriptor
        le16(h, 16);
        le64(h, 0);
        le64(h, 0);
    }
}

/// (DOS time, DOS date) of the file's modification, in local time.
pub fn dos_time(p: &Path) -> (u16, u16) {
    use windows_sys::Win32::{Foundation::{FILETIME, SYSTEMTIME}, System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime}};
    let t = fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    let Some(t) = t else { return (0, 0x21) };
    let ft100 = t.as_secs() * 10_000_000 + (t.subsec_nanos() / 100) as u64 + 116_444_736_000_000_000;
    let (ft, mut utc, mut st) = (FILETIME { dwLowDateTime: ft100 as u32, dwHighDateTime: (ft100 >> 32) as u32 }, unsafe { std::mem::zeroed::<SYSTEMTIME>() }, unsafe { std::mem::zeroed::<SYSTEMTIME>() });
    unsafe {
        // the offset of that day, as in the list: summer time differs from today's in winter
        if FileTimeToSystemTime(&ft, &mut utc) == 0 || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut st) == 0 || st.wYear < 1980 {
            return (0, 0x21);
        }
    }
    ((st.wHour << 11) | (st.wMinute << 5) | (st.wSecond / 2), ((st.wYear - 1980) << 9) | (st.wMonth << 5) | st.wDay)
}

/// The moment a (DOS time, DOS date) pair stands for (local time); None for "no time" (date 0 or the 1980-01-01 placeholder).
pub(super) fn from_dos(t: (u16, u16)) -> Option<SystemTime> {
    use windows_sys::Win32::{Foundation::{FILETIME, SYSTEMTIME}, System::Time::{SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime}};
    let (tm, dt) = t;
    if dt == 0 || (dt == 0x21 && tm == 0) {
        return None;
    }
    let st = SYSTEMTIME { wYear: (dt >> 9) + 1980, wMonth: (dt >> 5) & 15, wDayOfWeek: 0, wDay: dt & 31, wHour: tm >> 11, wMinute: (tm >> 5) & 63, wSecond: (tm & 31) * 2, wMilliseconds: 0 };
    let (mut day, mut utc) = unsafe { (std::mem::zeroed::<SYSTEMTIME>(), std::mem::zeroed::<FILETIME>()) };
    unsafe {
        if TzSpecificLocalTimeToSystemTime(std::ptr::null(), &st, &mut day) == 0 || SystemTimeToFileTime(&day, &mut utc) == 0 {
            return None;
        }
    }
    let t100 = (utc.dwHighDateTime as u64) << 32 | utc.dwLowDateTime as u64;
    t100.checked_sub(116_444_736_000_000_000).map(|x| UNIX_EPOCH + Duration::from_nanos(x * 100))
}

pub(crate) fn set_mtime(path: &Path, t: SystemTime) {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_FLAG_BACKUP_SEMANTICS lets a folder be opened too
    if let Ok(f) = fs::OpenOptions::new().write(true).custom_flags(0x0200_0000).open(fs::exact(path)) {
        let _ = f.set_modified(t);
    }
}
