use super::*;
use super::volume::seek_penalty;
use super::walk::{Entry, JobError, JobProduct, free_name, spawn, walk};
use crate::exact as fs;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc,
    },
    time::Duration,
};
use winrust_common::{t, tf};

// ---------- ZIP / 7z / TAR / RAR ----------

/// Files at most this big are compressed as whole entries in parallel; bigger ones use `pigz`-style
/// chunk-parallel streaming (`add_stream_parallel`) so single large files also use multiple cores with low RAM.
const PAR_MAX: u64 = 16 << 20;

/// Cap total in-flight raw/compressed bytes held across small-file workers so high-core CPUs never spike RAM.
const MAX_INFLIGHT_BYTES: usize = 128 << 20;

/// Chooses a CPU-friendly compression worker count (~65–75% of logical threads, always leaving headroom
/// for Windows/UI/foreground apps, capped at 16 workers to avoid thermal/bandwidth diminishing returns).
pub(super) fn zip_worker_count(logical_cpus: usize) -> usize {
    match logical_cpus {
        0..=2 => 1,
        3..=4 => logical_cpus - 1,
        5..=7 => logical_cpus - 2,
        _ => ((logical_cpus * 3) / 4).min(logical_cpus - 2).clamp(2, 16),
    }
}

fn zip_mode_label(hdd: bool, workers: usize) -> String {
    if hdd {
        tf!(
            "HDD послед. чтение + параллельное сжатие ({} потоков, низкий приоритет)",
            "HDD sequential read + parallel SIMD ({} threads, low priority)",
            ja: "HDD 順次読込＋並列 SIMD 圧縮 ({} スレッド・低優先度)",
            zh: "HDD 顺序读取 + 并行 SIMD 压缩（{} 线程·低优先级）",
            tw: "HDD 循序讀取 + 平行 SIMD 壓縮（{} 執行緒・低優先權）",
            ko: "HDD 순차 읽기 + 병렬 SIMD 압축 ({} 스레드·낮은 우선순위)",
            de: "HDD sequenziell + paralleles SIMD ({} Threads, niedrige Priorität)",
            fr: "HDD séquentiel + SIMD parallèle ({} threads, basse priorité)",
            es: "HDD secuencial + SIMD paralelo ({} hilos, prioridad baja)",
            pt: "HDD sequencial + SIMD paralelo ({} threads, baixa prioridade)",
            workers
        )
    } else {
        tf!(
            "Параллельное SIMD-сжатие ({} потоков, низкий приоритет)",
            "Parallel SIMD compression ({} threads, low priority)",
            ja: "並列 SIMD 圧縮 ({} スレッド・低優先度)",
            zh: "并行 SIMD 压缩（{} 线程·低优先级）",
            tw: "平行 SIMD 壓縮（{} 執行緒・低優先權）",
            ko: "병렬 SIMD 압축 ({} 스레드·낮은 우선순위)",
            de: "Parallele SIMD-Komprimierung ({} Threads, niedrige Priorität)",
            fr: "Compression SIMD parallèle ({} threads, basse priorité)",
            es: "Compresión SIMD paralela ({} hilos, prioridad baja)",
            pt: "Compressão SIMD paralela ({} threads, baixa prioridade)",
            workers
        )
    }
}

/// Bounded in-flight byte budget shared between readers/workers and the writer.
/// Always permits at least one in-flight item (`used == 0`) so a single file can never deadlock.
struct MemBudget {
    limit: usize,
    used: Mutex<usize>,
    cv: Condvar,
}

struct MemLease<'a> {
    budget: &'a MemBudget,
    bytes: usize,
}

impl Drop for MemLease<'_> {
    fn drop(&mut self) {
        let mut used = self.budget.used.lock().unwrap_or_else(|e| e.into_inner());
        *used = used.saturating_sub(self.bytes);
        self.budget.cv.notify_all();
    }
}

impl MemBudget {
    const fn new(limit: usize) -> Self {
        Self { limit, used: Mutex::new(0), cv: Condvar::new() }
    }

    fn acquire(&self, bytes: usize, p: &Progress) -> Option<MemLease<'_>> {
        let need = bytes.max(4096);
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        while *used > 0 && used.saturating_add(need) > self.limit {
            if p.cancelled() {
                return None;
            }
            let (guard, _) = self
                .cv
                .wait_timeout(used, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner());
            used = guard;
        }
        if p.cancelled() {
            return None;
        }
        *used = used.saturating_add(need);
        Some(MemLease { budget: self, bytes: need })
    }

    fn wake_all(&self) {
        self.cv.notify_all();
    }
}

pub fn zip(h: isize, from: Vec<PathBuf>, dest: PathBuf) -> bool {
    let what = tf!("Упаковка {}", "Packing {}", ar: "جارٍ حزم {}", ja: "{} を圧縮中", pt: "Compactando {}", zh: "正在压缩 {}", es: "Comprimiendo {}", de: "{} wird gepackt", fr: "Création de l’archive {}", tr: "{} paketleniyor", tw: "正在壓縮 {}", uk: "Пакування {}", pl: "Pakowanie {}", dest.file_name().unwrap_or_default().to_string_lossy());
    spawn(h, what, move |p| {
        let r = zip_now(&from, &dest, p);
        if p.cancelled() { return Ok(JobProduct::None); }
        r.map(|_| JobProduct::Invalidate).map_err(Into::into)
    }).is_some()
}

/// Archive name of an entry: forward slashes, as ZIP wants.
pub(super) fn zip_name(rel: &Path) -> String {
    rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

pub(super) fn zip_now(from: &[PathBuf], dest: &Path, p: &Progress) -> Result<(), String> {
    let mut entries = vec![];
    let mut taken = std::collections::HashSet::new(); // lowercased: Windows unpacks names that differ in case onto one file
    for src in from {
        let name = src.file_name().ok_or_else(|| format!("{}: no name", src.display()))?.to_string_lossy();
        // search results and the desktop can hold same-named items from different folders: "x.txt", "x (2).txt"...
        let is_dir = fs::is_dir(src);
        let name = (1..).map(|n| crate::new_entry_name(&name, is_dir, n)).find(|n| taken.insert(n.to_lowercase())).unwrap();
        walk(src, PathBuf::from(name), &mut entries).map_err(|e| format!("{}: {e}", src.display()))?;
    }
    entries.retain(|e| e.0 != dest); // packing the folder the archive is written into
    p.total_files.store(entries.iter().filter(|e| e.2.is_some()).count() as u64, Relaxed);
    p.total_bytes.store(entries.iter().filter_map(|e| e.2).sum(), Relaxed);
    // only a file this job made is written and, on failure, removed: the name may have been taken since it was chosen (#2594)
    let file = fs::File::create_new(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let hdd = from.iter().any(|path| seek_penalty(path)) || seek_penalty(dest);
    let logical = std::thread::available_parallelism().map_or(4, |n| n.get());
    let workers = zip_worker_count(logical);
    write_zip_with(file, dest, &entries, p, hdd, workers).inspect_err(|_| _ = fs::remove_file(dest))
}

fn write_zip_with(
    file: std::fs::File,
    dest: &Path,
    entries: &[Entry],
    p: &Progress,
    hdd: bool,
    workers: usize,
) -> Result<(), String> {
    use crate::zipx::{self, Prepared, Writer};
    let workers = workers.max(1);
    p.set_mode(zip_mode_label(hdd, workers));
    let cancelled = || t!("Отменено", "Cancelled", ar: "أُلغي", ja: "キャンセルされました", pt: "Cancelado", zh: "已取消", es: "Cancelado", de: "Abgebrochen", fr: "Annulé", tr: "İptal edildi", tw: "已取消", uk: "Скасовано", pl: "Anulowano").to_string();
    let mut w = Writer::new(std::io::BufWriter::with_capacity(1 << 20, file));
    let err = |e: &dyn std::fmt::Display, path: &Path| format!("{}: {e}", path.display());
    for (src, rel, size) in entries {
        if size.is_none() {
            w.add_dir(&zip_name(rel), zipx::dos_time(src)).map_err(|e| err(&e, src))?;
        }
    }

    let small: Vec<&Entry> = entries.iter().filter(|e| e.2.is_some_and(|s| s <= PAR_MAX)).collect();
    if !small.is_empty() {
        let small_workers = workers.min(small.len());
        let budget = MemBudget::new(MAX_INFLIGHT_BYTES);
        let chan_cap = (small_workers * 2).max(2);
        let written: Result<(), String> = if hdd {
            // HDD pipeline: 1 strictly sequential reader thread (zero head-seek thrashing) ->
            // `small_workers` low-priority CPU threads compressing in parallel -> 1 writer.
            type RawJob<'a> = (String, (u16, u16), Vec<u8>, MemLease<'a>);
            let (raw_tx, raw_rx) = mpsc::sync_channel::<Result<RawJob<'_>, String>>(chan_cap);
            let raw_rx = Arc::new(Mutex::new(raw_rx));
            let (done_tx, done_rx) = mpsc::sync_channel::<Result<(Prepared, MemLease<'_>), String>>(chan_cap);
            std::thread::scope(|s| {
                let (small, budget_r) = (&small, &budget);
                s.spawn(move || {
                    zipx::set_worker_below_normal();
                    for e in small {
                        if !p.wait() {
                            break;
                        }
                        let est = e.2.unwrap_or(0) as usize;
                        let Some(lease) = budget_r.acquire(est, p) else { break };
                        let time = zipx::dos_time(&e.0);
                        let res = fs::read(&e.0)
                            .map(|raw| (zip_name(&e.1), time, raw, lease))
                            .map_err(|x| format!("{}: {x}", e.0.display()));
                        if raw_tx.send(res).is_err() {
                            break;
                        }
                    }
                });
                for _ in 0..small_workers {
                    let rx = Arc::clone(&raw_rx);
                    let tx = done_tx.clone();
                    s.spawn(move || {
                        zipx::set_worker_below_normal();
                        loop {
                            let next = {
                                let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
                                guard.recv()
                            };
                            let Ok(item) = next else { break };
                            if !p.wait() {
                                break;
                            }
                            let out = item.map(|(name, time, raw, lease)| (zipx::prepare_bytes(name, time, raw), lease));
                            if tx.send(out).is_err() {
                                break;
                            }
                        }
                    });
                }
                drop(raw_rx);
                drop(done_tx);
                for r in &done_rx {
                    if !p.wait() {
                        drop(done_rx);
                        budget.wake_all();
                        return Err(cancelled());
                    }
                    let (f, lease) = match r {
                        Ok(v) => v,
                        Err(e) => {
                            drop(done_rx);
                            budget.wake_all();
                            return Err(e);
                        }
                    };
                    let n = f.uncompressed_size();
                    w.add_prepared(f).map_err(|e| e.to_string())?;
                    drop(lease);
                    p.bytes.fetch_add(n, Relaxed);
                    p.files.fetch_add(1, Relaxed);
                }
                Ok(())
            })
        } else {
            // SSD pipeline: `small_workers` low-priority threads read + SIMD-compress in parallel within MemBudget.
            let next = AtomicU64::new(0);
            let (tx, rx) = mpsc::sync_channel::<Result<(Prepared, MemLease<'_>), String>>(chan_cap);
            std::thread::scope(|s| {
                for _ in 0..small_workers {
                    let tx = tx.clone();
                    let (small, next, budget_w) = (&small, &next, &budget);
                    s.spawn(move || {
                        zipx::set_worker_below_normal();
                        while let Some(e) = small.get(next.fetch_add(1, Relaxed) as usize) {
                            if !p.wait() {
                                break;
                            }
                            let est = e.2.unwrap_or(0) as usize;
                            let Some(lease) = budget_w.acquire(est, p) else { break };
                            let r = zipx::prepare(zip_name(&e.1), &e.0)
                                .map(|prep| (prep, lease))
                                .map_err(|x| format!("{}: {x}", e.0.display()));
                            if tx.send(r).is_err() {
                                break; // writer gave up
                            }
                        }
                    });
                }
                drop(tx);
                for r in &rx {
                    if !p.wait() {
                        drop(rx);
                        budget.wake_all();
                        return Err(cancelled());
                    }
                    let (f, lease) = match r {
                        Ok(v) => v,
                        Err(e) => {
                            drop(rx);
                            budget.wake_all();
                            return Err(e);
                        }
                    };
                    let n = f.uncompressed_size();
                    w.add_prepared(f).map_err(|e| e.to_string())?;
                    drop(lease);
                    p.bytes.fetch_add(n, Relaxed);
                    p.files.fetch_add(1, Relaxed);
                }
                Ok(())
            })
        };
        written?;
    }

    // Large files (> 16 MiB): sequential 1 MiB reader + `workers` parallel low-priority SIMD Deflate chunks (both SSD & HDD).
    for (src, rel, _) in entries.iter().filter(|e| e.2.is_some_and(|s| s > PAR_MAX)) {
        if !p.wait() { return Err(cancelled()); }
        p.set_current(rel);
        w.add_stream_parallel(zip_name(rel), src, workers, |n| {
            p.bytes.fetch_add(n, Relaxed);
            p.wait()
        })
        .map_err(|e| err(&e, src))?;
        p.files.fetch_add(1, Relaxed);
    }
    if !p.wait() { return Err(cancelled()); } // the workers only stop: without this an empty archive would stay
    w.finish().map_err(|e| err(&e, dest))?;
    Ok(())
}

pub fn is_archive(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip") || e.eq_ignore_ascii_case("7z")) || tar_rar::stem(p).is_some()
}

/// Unpacks each archive into a new folder named after it, in the folder given with it.
pub fn extract(h: isize, archives: Vec<(PathBuf, PathBuf)>) -> bool {
    let what = tf!("Распаковка {}", "Extracting {}", ar: "جارٍ استخراج {}", ja: "{} を展開中", pt: "Extraindo {}", zh: "正在解压 {}", es: "Extrayendo {}", de: "{} wird entpackt", fr: "Extraction de {}", tr: "{} çıkarılıyor", tw: "正在解壓縮 {}", uk: "Розпакування {}", pl: "Wyodrębnianie {}", archives.iter().map(|(a, _)| a.file_name().unwrap_or_default().to_string_lossy()).collect::<Vec<_>>().join(", "));
    spawn(h, what, move |p| {
        p.total_files.store(archives.len() as u64, Relaxed);
        let mut failed = Vec::new(); // one bad archive does not keep the others packed
        for (a, dir) in &archives {
            if !p.wait() { return Ok(JobProduct::None); }
            p.set_current(a);
            let stem = tar_rar::stem(a).unwrap_or_else(|| a.file_stem().unwrap_or_default().to_string_lossy().into_owned());
            let out = free_name(dir, &stem, true);
            let r = extract_with(a, &out, p);
            if r.is_err() && p.cancelled() {
                return Ok(JobProduct::None);
            }
            if let Err(e) = r { failed.push(format!("{}: {e}", a.display())); }
            p.files.fetch_add(1, Relaxed);
        }
        if failed.is_empty() { return Ok(JobProduct::Invalidate); }
        Err(JobError { message: failed.join("\n"), invalidate_undo: failed.len() < archives.len() })
    }).is_some()
}

/// Takes the chosen things of a browsed archive out into `out`, a folder that does not exist yet.
pub fn extract_names(h: isize, archive: PathBuf, names: Vec<String>, out: PathBuf) -> bool {
    let what = tf!("Распаковка {}", "Extracting {}", ar: "جارٍ استخراج {}", ja: "{} を展開中", pt: "Extraindo {}", zh: "正在解压 {}", es: "Extrayendo {}", de: "{} wird entpackt", fr: "Extraction de {}", tr: "{} çıkarılıyor", tw: "正在解壓縮 {}", uk: "Розпакування {}", pl: "Wyodrębnianie {}", archive.file_name().unwrap_or_default().to_string_lossy());
    spawn(h, what, move |p| {
        p.set_current(&archive);
        let r = crate::zipx::extract_some_with(&archive, &names, &out, |t| _ = p.total_bytes.fetch_add(t, Relaxed), |n| { p.bytes.fetch_add(n, Relaxed); p.wait() });
        if r.is_err() && p.cancelled() { return Ok(JobProduct::None); }
        r.map_err(|e| format!("{}: {e}", archive.display()))?;
        Ok(JobProduct::Invalidate)
    }).is_some()
}

/// Takes `names` out of a .zip into the new temp folder `out`, to open the file or for the clipboard.
pub fn take_out(h: isize, archive: PathBuf, names: Vec<String>, out: PathBuf, open: bool) -> bool {
    let what = tf!("Распаковка {}", "Extracting {}", ar: "جارٍ استخراج {}", ja: "{} を展開中", pt: "Extraindo {}", zh: "正在解压 {}", es: "Extrayendo {}", de: "{} wird entpackt", fr: "Extraction de {}", tr: "{} çıkarılıyor", tw: "正在解壓縮 {}", uk: "Розпакування {}", pl: "Wyodrębnianie {}", archive.file_name().unwrap_or_default().to_string_lossy());
    spawn(h, what, move |p| {
        p.set_current(&archive);
        let r = crate::zipx::extract_some_with(&archive, &names, &out, |t| _ = p.total_bytes.fetch_add(t, Relaxed), |n| { p.bytes.fetch_add(n, Relaxed); p.wait() });
        if r.is_err() { let _ = fs::remove_dir_all(&out); } // made just now, for this
        if p.cancelled() { return Ok(JobProduct::None); }
        r.map_err(|e| format!("{}: {e}", archive.display()))?;
        Ok(JobProduct::Taken(crate::taken_out(&out, &names), open))
    }).is_some()
}

/// A 7z entry's data that stops when the job is cancelled (and waits while it is paused).
struct Stoppable<'a>(&'a mut dyn std::io::Read, &'a Progress);

impl std::io::Read for Stoppable<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // not `Interrupted`: io::copy would just try again
        if !self.1.wait() { return Err(std::io::Error::other("cancelled")); }
        self.0.read(buf)
    }
}

/// Entry names that would land outside `out` are refused (zip-slip).
#[cfg(test)]
pub(super) fn extract_one(archive: &Path, out: &Path) -> Result<(), String> {
    extract_with(archive, out, &Progress::new(String::new()))
}

fn extract_with(archive: &Path, out: &Path, p: &Progress) -> Result<(), String> {
    if !p.wait() { return Err(t!("Отменено", "Cancelled", ar: "أُلغي", ja: "キャンセルされました", pt: "Cancelado", zh: "已取消", es: "Cancelado", de: "Abgebrochen", fr: "Annulé", tr: "İptal edildi", tw: "已取消", uk: "Скасовано", pl: "Anulowano").to_string()); }
    if tar_rar::stem(archive).is_some() { return tar_rar::extract(archive, out, p); }
    let is7z = archive.extension().is_some_and(|e| e.eq_ignore_ascii_case("7z"));
    if is7z {
        // the library's own path lets a drive letter inside a name ("a/D:/x") leave the folder: take ours, as for ZIP
        let mut made = crate::zipx::Made::default();
        made.add(out);
        let r = sevenz_rust2::decompress_file_with_extract_fn(archive, out, |entry, data, _| {
            if !p.wait() { return Ok(false); }
            let Some(path) = crate::zipx::safe_path(out, entry.name()).map_err(|e| sevenz_rust2::Error::Other(e.into()))? else { return Ok(true) };
            let path = if entry.is_directory() { path } else { crate::zipx::unused(path) };
            made.add(&path);
            sevenz_rust2::default_entry_extract_fn(entry, &mut Stoppable(data, p), &path)
        });
        if p.cancelled() { made.remove(); return Err("cancelled".into()); }
        return r.map_err(|e| e.to_string());
    }
    crate::zipx::extract(archive, out, |t| _ = p.total_bytes.fetch_add(t, Relaxed), |n| { p.bytes.fetch_add(n, Relaxed); p.wait() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_worker_count_scales_gently_across_cpu_specs() {
        assert_eq!(zip_worker_count(1), 1);
        assert_eq!(zip_worker_count(2), 1);
        assert_eq!(zip_worker_count(4), 3);
        assert_eq!(zip_worker_count(6), 4);
        assert_eq!(zip_worker_count(8), 6);
        assert_eq!(zip_worker_count(12), 9);
        assert_eq!(zip_worker_count(16), 12);
        assert_eq!(zip_worker_count(20), 15);
        assert_eq!(zip_worker_count(24), 16);
        assert_eq!(zip_worker_count(32), 16);
        // Always leaves headroom on multi-core CPUs (>= 3 logical threads)
        for cpus in 3..=64 {
            assert!(zip_worker_count(cpus) < cpus, "must leave CPU headroom on {cpus} threads");
        }
    }

    #[test]
    fn mem_budget_bounds_inflight_and_allows_single_oversized_item() {
        let p = Progress::new(String::new());
        let budget = MemBudget::new(100_000);
        // Single item larger than limit succeeds when used == 0 (no deadlock)
        let big = budget.acquire(200_000, &p).unwrap();
        drop(big);
        assert_eq!(*budget.used.lock().unwrap(), 0);
        let a = budget.acquire(60_000, &p).unwrap();
        let b = budget.acquire(30_000, &p).unwrap();
        assert_eq!(*budget.used.lock().unwrap(), 90_000);
        drop(a);
        drop(b);
        assert_eq!(*budget.used.lock().unwrap(), 0);
    }

    #[test]
    fn hdd_and_ssd_pipelines_round_trip_identically() {
        let root = std::env::temp_dir().join(format!("winrust-zip-pipes-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src = root.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.txt"), "hello world ".repeat(10_000)).unwrap();
        std::fs::write(src.join("sub/b.bin"), vec![42u8; 250_000]).unwrap();
        std::fs::write(src.join("sub/empty"), b"").unwrap();
        let mut entries = vec![];
        walk(&src, PathBuf::from("src"), &mut entries).unwrap();

        for hdd in [false, true] {
            let z = root.join(if hdd { "hdd.zip" } else { "ssd.zip" });
            let out = root.join(if hdd { "out_hdd" } else { "out_ssd" });
            let p = Progress::new(String::new());
            let f = fs::File::create_new(&z).unwrap();
            write_zip_with(f, &z, &entries, &p, hdd, 4).unwrap();
            extract_one(&z, &out).unwrap();
            assert_eq!(fs::read(out.join("src/a.txt")).unwrap(), fs::read(src.join("a.txt")).unwrap());
            assert_eq!(fs::read(out.join("src/sub/b.bin")).unwrap(), fs::read(src.join("sub/b.bin")).unwrap());
            assert_eq!(fs::read(out.join("src/sub/empty")).unwrap(), b"");
        }
        let _ = fs::remove_dir_all(&root);
    }
}
