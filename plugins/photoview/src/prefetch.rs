//! Persistent background decode + neighbor preloader with a bounded LRU/distance cache and pre-scaled fit bitmaps.
//! Keeps adjacent pictures decoded and scaled to the window's fit size so Left/Right switching paints in a single frame.
use crate::{BG, FULL_SCALE_MAX_PIXELS, GEN, WM_IMG, decode};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, OnceLock, atomic::Ordering::Relaxed},
    time::UNIX_EPOCH,
};
use windows_sys::Win32::{Foundation::HWND, UI::WindowsAndMessaging::PostMessageW};

pub(crate) const CACHE_MAX_ITEMS: usize = 8;
pub(crate) const CACHE_MAX_BYTES: usize = 256 << 20; // 256 MiB total budget across cached pictures
pub(crate) const CACHE_MAX_ENTRY_BYTES: usize = 96 << 20; // avoid pinning huge single panoramas in memory
const WORKER_COUNT: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct FileStamp {
    pub(crate) len: u64,
    pub(crate) mtime_ns: u64,
}

pub(crate) fn file_stamp(path: &Path) -> Option<FileStamp> {
    let m = std::fs::metadata(path).ok()?;
    let mtime_ns = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos() as u64;
    Some(FileStamp { len: m.len(), mtime_ns })
}

#[derive(Clone)]
pub(crate) struct CachedPic {
    pub(crate) stamp: Option<FileStamp>,
    pub(crate) img: Arc<decode::Img>,
    pub(crate) has_alpha: bool,
    pub(crate) is_anim_gif: bool,
    pub(crate) fit_scaled: Option<((i32, i32), Arc<Vec<u8>>)>,
}

impl CachedPic {
    pub(crate) fn byte_size(&self) -> usize {
        self.img.bgra.len() + self.fit_scaled.as_ref().map_or(0, |(_, px)| px.len())
    }
}

/// Computes the exact fit-to-window scaled target size `(dw, dh)` matching `view()` + `wanted_scale()`.
pub(crate) fn fit_target_size(iw: i32, ih: i32, cw: i32, ch: i32) -> Option<(i32, i32)> {
    if iw <= 0 || ih <= 0 || cw <= 0 || ch <= 0 {
        return None;
    }
    let z = (cw as f64 / iw as f64).min(ch as f64 / ih as f64).min(1.0);
    if z >= 1.0 {
        return None;
    }
    let (dw, dh) = ((iw as f64 * z).round() as i32, (ih as f64 * z).round() as i32);
    (dw > 0 && dh > 0 && (dw as i64) * (dh as i64) <= FULL_SCALE_MAX_PIXELS).then_some((dw, dh))
}

/// Neighbor indices to preload around `idx`, prioritizing the direction of travel (`dir >= 0` forward, `< 0` backward).
pub(crate) fn neighbor_order(len: usize, idx: usize, dir: i32) -> Vec<usize> {
    if len <= 1 || idx >= len {
        return Vec::new();
    }
    let offsets: [isize; 5] = if dir < 0 { [-1, 1, -2, -3, 2] } else { [1, -1, 2, 3, -2] };
    let mut out = Vec::with_capacity(offsets.len());
    for off in offsets {
        let Some(n) = idx.checked_add_signed(off) else { continue };
        if n < len && n != idx && !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

struct CacheEntry {
    path: PathBuf,
    pic: CachedPic,
    touch: u64,
}

#[derive(Default)]
pub(crate) struct PicCache {
    entries: Vec<CacheEntry>,
    clock: u64,
}

impl PicCache {
    fn total_bytes(&self) -> usize {
        self.entries.iter().map(|e| e.pic.byte_size()).sum()
    }

    pub(crate) fn get(&mut self, path: &Path, stamp: Option<FileStamp>) -> Option<CachedPic> {
        let pos = self.entries.iter().position(|e| e.path == path)?;
        if self.entries[pos].pic.stamp != stamp {
            self.entries.remove(pos);
            return None;
        }
        self.clock = self.clock.wrapping_add(1);
        self.entries[pos].touch = self.clock;
        Some(self.entries[pos].pic.clone())
    }

    pub(crate) fn has_fresh(&self, path: &Path, stamp: Option<FileStamp>) -> bool {
        self.entries.iter().any(|e| e.path == path && e.pic.stamp == stamp)
    }

    pub(crate) fn insert(&mut self, path: PathBuf, pic: CachedPic, keep_paths: &[PathBuf]) {
        self.insert_with_limits(path, pic, keep_paths, CACHE_MAX_ITEMS, CACHE_MAX_BYTES, CACHE_MAX_ENTRY_BYTES);
    }

    pub(crate) fn insert_with_limits(
        &mut self,
        path: PathBuf,
        pic: CachedPic,
        keep_paths: &[PathBuf],
        max_items: usize,
        max_bytes: usize,
        max_entry_bytes: usize,
    ) {
        if pic.byte_size() > max_entry_bytes {
            self.remove(&path);
            return;
        }
        self.clock = self.clock.wrapping_add(1);
        let touch = self.clock;
        if let Some(e) = self.entries.iter_mut().find(|e| e.path == path) {
            e.pic = pic;
            e.touch = touch;
        } else {
            self.entries.push(CacheEntry { path: path.clone(), pic, touch });
        }
        while self.entries.len() > 1 && (self.entries.len() > max_items || self.total_bytes() > max_bytes) {
            // Evict entries furthest from the active window (`keep_paths`), preferring entries outside it, then oldest.
            let victim = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.path != path)
                .max_by_key(|(_, e)| {
                    let rank = keep_paths.iter().position(|k| k == &e.path).unwrap_or(usize::MAX);
                    (rank, u64::MAX - e.touch)
                })
                .map(|(i, _)| i);
            let Some(i) = victim else { break };
            self.entries.remove(i);
        }
    }

    pub(crate) fn attach_scaled(&mut self, path: &Path, img_ptr: *const decode::Img, size: (i32, i32), px: Arc<Vec<u8>>) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.path == path && Arc::as_ptr(&e.pic.img) == img_ptr) {
            e.pic.fit_scaled = Some((size, px));
        }
    }

    pub(crate) fn remove(&mut self, path: &Path) {
        self.entries.retain(|e| e.path != path);
    }

    pub(crate) fn retain_files(&mut self, files: &[PathBuf]) {
        self.entries.retain(|e| files.iter().any(|f| f == &e.path));
    }
}

#[derive(Clone)]
struct CurrentReq {
    load_gen: u32,
    path: PathBuf,
    stamp: Option<FileStamp>,
}

#[derive(Default)]
struct PoolState {
    started: bool,
    hwnd: isize,
    viewport: (i32, i32),
    wanted_current: Option<CurrentReq>,
    in_flight: Vec<PathBuf>,
    prefetch_queue: VecDeque<PathBuf>,
    keep_paths: Vec<PathBuf>,
    cache: PicCache,
}

struct Pool {
    state: Mutex<PoolState>,
    cv: Condvar,
}

fn pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(|| Pool { state: Mutex::new(PoolState::default()), cv: Condvar::new() })
}

fn ensure_workers(state: &mut PoolState) {
    if state.started {
        return;
    }
    state.started = true;
    for _ in 0..WORKER_COUNT {
        let _ = std::thread::Builder::new().spawn(worker_loop);
    }
}

enum Work {
    Current(CurrentReq),
    Prefetch { path: PathBuf, viewport: (i32, i32) },
}

fn post_result(hwnd: isize, load_gen: u32, path: PathBuf, res: Result<CachedPic, String>) {
    if hwnd == 0 {
        return;
    }
    let ptr = Box::into_raw(Box::new((load_gen, path, res)));
    if unsafe { PostMessageW(hwnd as HWND, WM_IMG, 0, ptr as isize) } == 0 {
        drop(unsafe { Box::from_raw(ptr) });
    }
}

fn worker_loop() {
    let _com = decode::com_guard();
    let Ok(factory) = decode::create_factory() else { return };
    let p = pool();
    loop {
        let work = {
            let mut s = p.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                // Drop stale current requests right away.
                if s.wanted_current.as_ref().is_some_and(|r| r.load_gen != GEN.load(Relaxed)) {
                    s.wanted_current = None;
                }
                if let Some(req) = s.wanted_current.as_ref() {
                    if !s.in_flight.iter().any(|f| f == &req.path) {
                        let req = req.clone();
                        s.in_flight.push(req.path.clone());
                        break Work::Current(req);
                    }
                }
                let mut picked = None;
                while let Some(path) = s.prefetch_queue.pop_front() {
                    if !s.in_flight.iter().any(|f| f == &path) {
                        picked = Some(path);
                        break;
                    }
                }
                if let Some(path) = picked {
                    let viewport = s.viewport;
                    s.in_flight.push(path.clone());
                    break Work::Prefetch { path, viewport };
                }
                s = p.cv.wait(s).unwrap_or_else(|e| e.into_inner());
            }
        };

        match work {
            Work::Current(req) => {
                if req.load_gen != GEN.load(Relaxed) {
                    finish_in_flight(&req.path);
                    continue;
                }
                let stamp = req.stamp.or_else(|| file_stamp(&req.path));
                let res = decode::decode_with_factory(&factory, &req.path.to_string_lossy(), BG)
                    .map(|d| CachedPic {
                        stamp,
                        img: Arc::new(d.img),
                        has_alpha: d.has_alpha,
                        is_anim_gif: d.is_anim_gif,
                        fit_scaled: None,
                    })
                    .map_err(|e| e.message());

                let mut deliver = None;
                {
                    let mut s = p.state.lock().unwrap_or_else(|e| e.into_inner());
                    s.in_flight.retain(|f| f != &req.path);
                    if let Ok(ref pic) = res {
                        let keep = s.keep_paths.clone();
                        s.cache.insert(req.path.clone(), pic.clone(), &keep);
                    }
                    if let Some(cur) = s.wanted_current.as_ref() {
                        if cur.path == req.path && cur.load_gen == GEN.load(Relaxed) {
                            deliver = Some((s.hwnd, cur.load_gen));
                            s.wanted_current = None;
                        }
                    }
                    p.cv.notify_all();
                }
                if let Some((hwnd, g)) = deliver {
                    post_result(hwnd, g, req.path, res);
                }
            }
            Work::Prefetch { path, viewport } => {
                let stamp = file_stamp(&path);
                // Skip decoding if already cached with this exact file stamp.
                let already = {
                    let s = p.state.lock().unwrap_or_else(|e| e.into_inner());
                    s.cache.has_fresh(&path, stamp)
                };
                if already {
                    // Still check if this path became the active request while queued!
                    let deliver = {
                        let mut s = p.state.lock().unwrap_or_else(|e| e.into_inner());
                        s.in_flight.retain(|f| f != &path);
                        let mut out = None;
                        let match_gen = s
                            .wanted_current
                            .as_ref()
                            .filter(|cur| cur.path == path && cur.load_gen == GEN.load(Relaxed))
                            .map(|cur| cur.load_gen);
                        if let Some(cur_gen) = match_gen {
                            if let Some(pic) = s.cache.get(&path, stamp) {
                                out = Some((s.hwnd, cur_gen, Ok(pic)));
                                s.wanted_current = None;
                            }
                        }
                        p.cv.notify_all();
                        out
                    };
                    if let Some((hwnd, g, res)) = deliver {
                        post_result(hwnd, g, path, res);
                    }
                    continue;
                }

                let decoded = decode::decode_with_factory(&factory, &path.to_string_lossy(), BG).map_err(|e| e.message());
                let mut pic = match decoded {
                    Ok(d) => CachedPic {
                        stamp,
                        img: Arc::new(d.img),
                        has_alpha: d.has_alpha,
                        is_anim_gif: d.is_anim_gif,
                        fit_scaled: None,
                    },
                    Err(e) => {
                        let deliver = {
                            let mut s = p.state.lock().unwrap_or_else(|e| e.into_inner());
                            s.in_flight.retain(|f| f != &path);
                            let mut out = None;
                            if let Some(cur) = s.wanted_current.as_ref() {
                                if cur.path == path && cur.load_gen == GEN.load(Relaxed) {
                                    out = Some((s.hwnd, cur.load_gen));
                                    s.wanted_current = None;
                                }
                            }
                            p.cv.notify_all();
                            out
                        };
                        if let Some((hwnd, g)) = deliver {
                            post_result(hwnd, g, path, Err(e));
                        }
                        continue;
                    }
                };

                // Check if this prefetch got promoted to the active picture while decoding: deliver right away without blocking on scale!
                let (promoted, still_wanted, cur_vp) = {
                    let mut s = p.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(cur) = s.wanted_current.as_ref() {
                        if cur.path == path && cur.load_gen == GEN.load(Relaxed) {
                            let deliver = (s.hwnd, cur.load_gen);
                            s.wanted_current = None;
                            s.in_flight.retain(|f| f != &path);
                            let keep = s.keep_paths.clone();
                            s.cache.insert(path.clone(), pic.clone(), &keep);
                            p.cv.notify_all();
                            (Some(deliver), false, s.viewport)
                        } else {
                            let keep = s.keep_paths.iter().any(|k| k == &path);
                            (None, keep, s.viewport)
                        }
                    } else {
                        let keep = s.keep_paths.iter().any(|k| k == &path);
                        (None, keep, s.viewport)
                    }
                };
                if let Some((hwnd, g)) = promoted {
                    post_result(hwnd, g, path, Ok(pic));
                    continue;
                }

                // Pure background prefetch: pre-scale to fit size so switching to it is a crisp 1-frame blit.
                let (vw, vh) = if cur_vp.0 > 0 && cur_vp.1 > 0 { cur_vp } else { viewport };
                if still_wanted && !pic.is_anim_gif {
                    if let Some((dw, dh)) = fit_target_size(pic.img.w, pic.img.h, vw, vh) {
                        if let Some(px) = decode::scaled_rect_with_factory(&factory, &pic.img, 0, 0, pic.img.w, pic.img.h, dw, dh) {
                            pic.fit_scaled = Some(((dw, dh), Arc::new(px)));
                        }
                    }
                }

                let mut deliver = None;
                {
                    let mut s = p.state.lock().unwrap_or_else(|e| e.into_inner());
                    s.in_flight.retain(|f| f != &path);
                    if still_wanted || s.wanted_current.as_ref().is_some_and(|c| c.path == path) {
                        let keep = s.keep_paths.clone();
                        s.cache.insert(path.clone(), pic.clone(), &keep);
                    }
                    if let Some(cur) = s.wanted_current.as_ref() {
                        if cur.path == path && cur.load_gen == GEN.load(Relaxed) {
                            deliver = Some((s.hwnd, cur.load_gen));
                            s.wanted_current = None;
                        }
                    }
                    p.cv.notify_all();
                }
                if let Some((hwnd, g)) = deliver {
                    post_result(hwnd, g, path, Ok(pic));
                }
            }
        }
    }
}

fn finish_in_flight(path: &Path) {
    let p = pool();
    let mut s = p.state.lock().unwrap_or_else(|e| e.into_inner());
    s.in_flight.retain(|f| f != path);
    p.cv.notify_all();
}

/// Atomically returns a fresh cached picture for `path`, or queues a high-priority decode for load `g`.
pub(crate) fn load_or_request(hwnd: HWND, g: u32, path: PathBuf, viewport: (i32, i32)) -> Option<CachedPic> {
    let stamp = file_stamp(&path);
    let p = pool();
    let mut s = p.state.lock().unwrap_or_else(|e| e.into_inner());
    s.hwnd = hwnd as isize;
    if viewport.0 > 0 && viewport.1 > 0 {
        s.viewport = viewport;
    }
    if let Some(hit) = s.cache.get(&path, stamp) {
        s.wanted_current = None;
        return Some(hit);
    }
    s.wanted_current = Some(CurrentReq { load_gen: g, path, stamp });
    ensure_workers(&mut s);
    p.cv.notify_all();
    None
}

/// Schedules background decoding and fit-scaling for neighbors around `idx` in `files`.
pub(crate) fn schedule_neighbors(hwnd: HWND, files: &[PathBuf], idx: usize, dir: i32, viewport: (i32, i32)) {
    let order = neighbor_order(files.len(), idx, dir);
    let mut keep = Vec::with_capacity(order.len() + 1);
    if let Some(cur) = files.get(idx) {
        keep.push(cur.clone());
    }
    for &i in &order {
        keep.push(files[i].clone());
    }
    let p = pool();
    let mut s = p.state.lock().unwrap_or_else(|e| e.into_inner());
    s.hwnd = hwnd as isize;
    if viewport.0 > 0 && viewport.1 > 0 {
        s.viewport = viewport;
    }
    s.keep_paths = keep;
    s.prefetch_queue.clear();
    for &i in &order {
        let path = &files[i];
        if !s.cache.entries.iter().any(|e| &e.path == path) {
            s.prefetch_queue.push_back(path.clone());
        }
    }
    if !s.prefetch_queue.is_empty() {
        ensure_workers(&mut s);
        p.cv.notify_all();
    }
}

pub(crate) fn set_viewport(viewport: (i32, i32)) {
    if viewport.0 <= 0 || viewport.1 <= 0 {
        return;
    }
    let mut s = pool().state.lock().unwrap_or_else(|e| e.into_inner());
    s.viewport = viewport;
}

pub(crate) fn attach_scaled(path: &Path, img_ptr: *const decode::Img, size: (i32, i32), px: Arc<Vec<u8>>) {
    let mut s = pool().state.lock().unwrap_or_else(|e| e.into_inner());
    s.cache.attach_scaled(path, img_ptr, size, px);
}

pub(crate) fn evict(path: &Path) {
    let mut s = pool().state.lock().unwrap_or_else(|e| e.into_inner());
    s.cache.remove(path);
}

pub(crate) fn retain_files(files: &[PathBuf]) {
    let mut s = pool().state.lock().unwrap_or_else(|e| e.into_inner());
    s.cache.retain_files(files);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_pic(bytes: usize, stamp_len: u64) -> CachedPic {
        let w = (bytes / 4).max(1) as i32;
        CachedPic {
            stamp: Some(FileStamp { len: stamp_len, mtime_ns: 1 }),
            img: Arc::new(decode::Img { w, h: 1, bgra: vec![0u8; w as usize * 4] }),
            has_alpha: false,
            is_anim_gif: false,
            fit_scaled: None,
        }
    }

    #[test]
    fn neighbor_order_prioritizes_travel_direction_and_stays_in_bounds() {
        assert_eq!(neighbor_order(10, 4, 1), vec![5, 3, 6, 7, 2]);
        assert_eq!(neighbor_order(10, 4, -1), vec![3, 5, 2, 1, 6]);
        assert_eq!(neighbor_order(10, 0, 1), vec![1, 2, 3]);
        assert_eq!(neighbor_order(10, 9, -1), vec![8, 7, 6]);
        assert_eq!(neighbor_order(1, 0, 1), Vec::<usize>::new());
        assert_eq!(neighbor_order(2, 0, 1), vec![1]);
    }

    #[test]
    fn fit_target_size_matches_downscale_only_and_bounds() {
        assert_eq!(fit_target_size(4000, 2000, 1000, 1000), Some((1000, 500)));
        assert_eq!(fit_target_size(800, 600, 1280, 800), None, "small images need no downscale");
        assert_eq!(fit_target_size(0, 100, 1280, 800), None);
        assert_eq!(fit_target_size(100, 100, 0, 800), None);
    }

    #[test]
    fn cache_evicts_furthest_entries_and_invalidates_stale_file_stamps() {
        let mut cache = PicCache::default();
        let keep: Vec<PathBuf> = (0..=4).map(|i| PathBuf::from(format!("p{i}.png"))).collect();
        for i in 0..=4 {
            cache.insert_with_limits(PathBuf::from(format!("p{i}.png")), dummy_pic(40, 100 + i as u64), &keep, 3, 120, 100);
        }
        // Only 3 items fit; p0, p1, and the just-inserted p4 stay (p2/p3 evicted by rank/order).
        assert_eq!(cache.entries.len(), 3);
        assert!(cache.get(Path::new("p0.png"), Some(FileStamp { len: 100, mtime_ns: 1 })).is_some());
        // Changing file stamp (e.g. modified externally) invalidates and evicts the stale entry.
        assert!(cache.get(Path::new("p0.png"), Some(FileStamp { len: 999, mtime_ns: 2 })).is_none());
        assert!(!cache.has_fresh(Path::new("p0.png"), Some(FileStamp { len: 100, mtime_ns: 1 })));
    }
}
