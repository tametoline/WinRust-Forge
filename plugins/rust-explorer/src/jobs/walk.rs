use super::*;
use crate::exact as fs;
use std::{path::{Path, PathBuf}, sync::{Arc, atomic::{AtomicBool, Ordering::Relaxed}}};
use crate::undo::UndoAction;

/// What a job posts back to the window as WM_JOB: the job id, whether it was cancelled, the error (if any), an undo record
/// for a finished file operation, and whether a failed job already changed the disk (so older undo entries must be blocked).
/// `cut`: a cut that fully arrived, with its clipboard sequence number (the clipboard may be emptied now).
/// `taken`: files taken out of an archive, to open (true) or for the clipboard.
pub(crate) struct JobDone {
    pub id: u64,
    pub cancelled: bool,
    pub err: Option<String>,
    pub undo: Option<UndoAction>,
    pub invalidate_undo: bool,
    pub cut: Option<u32>,
    pub taken: Option<(Vec<PathBuf>, bool)>,
}

pub(crate) enum JobProduct { Undo(UndoAction), Moved(UndoAction, u32), Partial(UndoAction, String, bool), Taken(Vec<PathBuf>, bool), Invalidate, None }

pub(super) struct JobError { pub(super) message: String, pub(super) invalidate_undo: bool }

impl From<String> for JobError {
    fn from(message: String) -> Self { Self { message, invalidate_undo: false } }
}

pub(super) fn begin(_h: isize, what: String) -> Option<Arc<Progress>> {
    let p = Progress::new(what);
    p.interactive.store(true, Relaxed);
    with_jobs(|m| { m.insert(p.id, p.clone()); });
    if !unsafe { crate::progress::show(p.id, &p.what) } {
        with_jobs(|m| { m.remove(&p.id); });
        return None; // never start a job that could wait for a missing dialog
    }
    Some(p)
}

pub(super) fn complete(p: &Progress, failed: bool) {
    p.done.store(true, Relaxed);
    with_finished(|m| {
        if m.len() >= 64 { m.clear(); }
        m.insert(p.id, FinishedJob { snap: snapshot_of(p, false), cancelled: p.cancelled(), failed });
    });
    with_jobs(|m| { m.remove(&p.id); });
    unsafe { crate::progress::job_ended(p.id); }
}

pub(super) fn job_done(id: u64, cancelled: bool, r: Result<JobProduct, JobError>) -> JobDone {
    let (mut cut, mut taken) = (None, None);
    let (err, undo, invalidate_undo) = match r {
        Ok(JobProduct::Undo(undo)) => (None, Some(undo), false),
        Ok(JobProduct::Moved(undo, seq)) => { cut = Some(seq); (None, Some(undo), false) }
        Ok(JobProduct::Partial(undo, err, invalidate_undo)) => (Some(err), Some(undo), invalidate_undo),
        Ok(JobProduct::Taken(files, open)) => { taken = Some((files, open)); (None, None, false) }
        Ok(JobProduct::Invalidate) => (None, None, true),
        Ok(JobProduct::None) => (None, None, false),
        Err(e) => (Some(e.message), None, e.invalidate_undo),
    };
    JobDone { id, cancelled, err, undo, invalidate_undo, cut, taken }
}

/// Runs a concurrent worker with its own progress window and posts its result back as WM_JOB.
pub(super) fn spawn(h: isize, what: String, f: impl FnOnce(&Arc<Progress>) -> Result<JobProduct, JobError> + Send + 'static) -> Option<u64> {
    let p = begin(h, what)?;
    let id = p.id;
    let ticker = std::thread::spawn({
        let p = p.clone();
        move || {
            // repaint the status line a few times a second while this job runs (wait first so quick ops don't flicker)
            loop {
                std::thread::park_timeout(std::time::Duration::from_millis(200));
                if p.done.load(Relaxed) { break; }
                unsafe { crate::ui::status_dirty(h as _) };
            }
            drop(p);
        }
    });
    std::thread::spawn(move || {
        background_io(); // the whole job (walking, copying, deleting) stays friendly to the UI and other apps
        let r = f(&p);
        let cancelled = p.cancelled();
        complete(&p, matches!(r, Err(_) | Ok(JobProduct::Partial(..))));
        ticker.thread().unpark();
        let _ = ticker.join();
        let _ = crate::wm::JOB.post(h, job_done(id, cancelled, r));
    });
    Some(id)
}

// ---------- walking ----------

/// A file or folder to create: (source, path relative to the destination, size; None = folder).
pub(super) type Entry = (PathBuf, PathBuf, Option<u64>);

pub fn is_folder_link(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| std::os::windows::fs::FileTypeExt::is_symlink_dir(&m.file_type()))
}

/// Everything under `src`, folders before their contents. Links and junctions to folders are not followed (no loops).
pub(super) fn walk(src: &Path, rel: PathBuf, out: &mut Vec<Entry>) -> std::io::Result<()> {
    walk_in(src, rel, out, None, false)
}

/// Like `walk`, but stops early (returning no error) as soon as `stop` is set, so cancelling a huge tree is quick.
/// `links`: folder links are listed as folders (never entered), so a delete removes the link itself.
pub(super) fn walk_in(src: &Path, rel: PathBuf, out: &mut Vec<Entry>, stop: Option<&AtomicBool>, links: bool) -> std::io::Result<()> {
    walk_in_with(src, rel, out, stop, links, None)
}

/// Like `walk_in`, and records the first skipped directory link into `skipped_link` when `links` is false.
pub(super) fn walk_in_with(
    src: &Path,
    rel: PathBuf,
    out: &mut Vec<Entry>,
    stop: Option<&AtomicBool>,
    links: bool,
    mut skipped_link: Option<&mut Option<PathBuf>>,
) -> std::io::Result<()> {
    if stop.is_some_and(|s| s.load(Relaxed)) {
        return Ok(());
    }
    let md = fs::symlink_metadata(src)?;
    let is_dir_link = std::os::windows::fs::FileTypeExt::is_symlink_dir(&md.file_type());
    if links && is_dir_link {
        out.push((src.to_path_buf(), rel, None));
    } else if md.is_dir() {
        out.push((src.to_path_buf(), rel.clone(), None));
        for e in fs::read_dir(src)? {
            let e = e?;
            if stop.is_some_and(|s| s.load(Relaxed)) {
                break;
            }
            walk_in_with(&src.join(e.file_name()), rel.join(e.file_name()), out, stop, links, skipped_link.as_deref_mut())?;
        }
    } else if !links && (is_dir_link || (md.file_type().is_symlink() && fs::metadata(src).is_ok_and(|m| m.is_dir()))) {
        // a directory link (including a broken or inaccessible junction): skipped on purpose
        if let Some(slot) = skipped_link {
            if slot.is_none() { *slot = Some(src.to_path_buf()); }
        }
    } else {
        // a delete removes a link itself, so count its own size (as symlink_metadata reports), not its target's
        let size = if links { md.len() } else { fs::metadata(src).map_or(md.len(), |m| m.len()) };
        out.push((src.to_path_buf(), rel, Some(size)));
    }
    Ok(())
}

/// `name`, or "name (2).ext", "name (3).ext"... the first that does not exist in `dir`.
pub fn free_name(dir: &Path, name: &str, is_dir: bool) -> PathBuf {
    free_name_beside(dir, name, is_dir, &mut std::collections::HashSet::new())
}

/// Like `free_name`, but also skips the names already handed out to this batch (`taken`, lowercased), so pasting two
/// sources from different folders that share a name never gives both the same destination.
pub(crate) fn free_name_beside(dir: &Path, name: &str, is_dir: bool, taken: &mut std::collections::HashSet<String>) -> PathBuf {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !is_dir && !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    for n in 1.. {
        let candidate = if n == 1 { name.to_string() } else { format!("{stem} ({n}){ext}") };
        let key = candidate.to_lowercase();
        if !taken.contains(&key) {
            let p = dir.join(&candidate);
            if fs::symlink_metadata(&p).is_err() {
                taken.insert(key);
                return p;
            }
        }
    }
    unreachable!()
}

/// Whether `path` is `base` or lies under it, comparing components the way Windows does (case aside).
pub(super) fn path_inside(path: &Path, base: &Path) -> bool {
    let mut path = path.components();
    for b in base.components() {
        match path.next() {
            Some(p) if p.as_os_str().to_string_lossy().to_lowercase() == b.as_os_str().to_string_lossy().to_lowercase() => {}
            _ => return false,
        }
    }
    true
}

/// `paths` without those that lie inside another one of them: deleting the folder takes them along. A selection in search
/// results can hold both. The order stays; case is ignored, as in `path_inside`.
pub(super) fn outermost(paths: &[PathBuf]) -> Vec<PathBuf> {
    let key = |p: &PathBuf| PathBuf::from(p.to_string_lossy().to_lowercase());
    let all: std::collections::HashSet<PathBuf> = paths.iter().map(key).collect();
    paths.iter().filter(|p| !key(p).ancestors().skip(1).any(|a| all.contains(a))).cloned().collect()
}

/// Whether `to` is `src` or lies under it, comparing both lexical spellings and canonical targets (junctions, mapped
/// drives, UNC aliases, `\\?\` prefixes).
fn same_or_inside(to: &Path, to_c: Option<&Path>, src: &Path) -> bool {
    if path_inside(to, src) {
        return true;
    }
    to_c.zip(fs::canonicalize(src).ok())
        .is_some_and(|(to_c, src_c)| path_inside(to_c, &src_c))
}

/// Plain paths on a drive (not shell items like a phone or a library), and the destination not inside a source.
pub fn can_fast_copy(from: &[PathBuf], to: &Path) -> bool {
    if !(fs::is_dir(to) && to.has_root() && !from.is_empty()) {
        return false;
    }
    let to_c = fs::canonicalize(to).ok();
    from.iter().all(|p| {
        if !p.has_root() { return false; }
        let Ok(md) = fs::symlink_metadata(p) else { return false };
        // Plain regular files cannot contain `to`; skip canonicalize (which opens a handle per file) for them.
        if !md.is_dir() && !md.file_type().is_symlink() { return true; }
        !same_or_inside(to, to_c.as_deref(), p)
    })
}

/// `p` is the very item sitting at `dst` (same folder, maybe spelled differently: clipboard and address bar can differ).
pub(crate) fn is_itself(p: &Path, dst: &Path) -> bool {
    fs::canonicalize(p).ok().zip(fs::canonicalize(dst).ok()).is_some_and(|(a, b)| a.as_os_str().eq_ignore_ascii_case(b.as_os_str()))
}

/// True when any source item already lives at its own destination path in `to` (e.g. dropping a file onto its own folder).
pub fn has_self_clash(from: &[PathBuf], to: &Path) -> bool {
    from.iter().any(|p| {
        p.file_name().is_some_and(|name| {
            let dst = to.join(name);
            fs::symlink_metadata(&dst).is_ok() && is_itself(p, &dst)
        })
    })
}

/// Some source's name is already taken in `to` by another item, or two sources share a name (case aside).
/// Copying a file into the folder it sits in is no clash: our copier gives the new file " (2)" (Explorer's " - Copy"),
/// while the shell refuses with "source and destination names are the same". A file from elsewhere with a taken name,
/// or colliding names within the same batch, goes to the shell, which asks what to do (#433).
pub fn clashes(from: &[PathBuf], to: &Path) -> bool {
    let mut seen = std::collections::HashSet::with_capacity(from.len());
    from.iter().any(|p| {
        let Some(name) = p.file_name() else { return false };
        if !seen.insert(name.to_string_lossy().to_lowercase()) {
            return true;
        }
        let dst = to.join(name);
        fs::symlink_metadata(&dst).is_ok() && !is_itself(p, &dst)
    })
}

/// The destination accepts new files without elevation (otherwise the shell copy asks for it).
pub fn writable(dir: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;
    let t = dir.join(format!(".winrust-{}.tmp", std::process::id()));
    fs::OpenOptions::new().write(true).create_new(true).share_mode(0).custom_flags(FILE_FLAG_DELETE_ON_CLOSE).open(fs::exact(&t)).is_ok()
}

/// Same volume: a move is a rename there, the shell does that instantly.
pub fn same_volume(a: &Path, b: &Path) -> bool {
    let root = |p: &Path| p.components().next().map(|c| c.as_os_str().to_string_lossy().to_lowercase());
    root(a).is_some() && root(a) == root(b)
}
