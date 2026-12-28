//! Google Drive (DriveFS) integration:
//! - Background STA `IShellIconOverlayIdentifier` queries for Streaming (Cloud), Offline (Pinned),
//!   Syncing (Progress), and Mirror-Blacklisted icon overlays.
//! - Native overlay icon extraction (from `drivefsext.dll` via `GetOverlayInfo`) and menu icons.
//! - Direct Offline Access ("オフラインで使用可能にする" / "オンラインでのみ使用可能にする")
//!   items inside WinRust's quick right-click menu via DriveFS's COM `IContextMenu`.

pub(crate) mod icons;
pub(crate) mod menu;

use crate::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::{GUID, PCWSTR};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::UI::Shell::IShellIconOverlayIdentifier;
use winrust_common::reg;

pub(crate) const DRAIN_TIMER: usize = 22;
pub(crate) const SYNC_TIMER: usize = 23;
const MAX_PER_SLICE: usize = 64;
const SLICE_BUDGET: Duration = Duration::from_millis(6);
const DRIVE_CACHE_TTL: Duration = Duration::from_secs(30);
const TOGGLE_POLL_TTL: Duration = Duration::from_secs(30);
const SYNC_POLL_MS: u32 = 1000;

/// Sync/offline status of an entry inside Google Drive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub(crate) enum GDriveState {
    #[default]
    Unknown,
    None,
    Cloud,
    Offline,
    Syncing,
    Blacklisted,
}

impl GDriveState {
    pub(crate) fn has_badge(self) -> bool {
        matches!(self, Self::Cloud | Self::Offline | Self::Syncing | Self::Blacklisted)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OverlayClsids {
    progress: Option<GUID>,
    pinned: Option<GUID>,
    cloud: Option<GUID>,
    blacklisted: Option<GUID>,
}

impl OverlayClsids {
    fn any(&self) -> bool {
        self.progress.is_some() || self.pinned.is_some() || self.cloud.is_some() || self.blacklisted.is_some()
    }
}

pub(crate) fn parse_guid(text: &str) -> Option<GUID> {
    let hex = text.trim().strip_prefix('{')?.strip_suffix('}')?.replace('-', "");
    if hex.len() != 32 { return None; }
    let v = u128::from_str_radix(&hex, 16).ok()?;
    Some(GUID::from_u128(v))
}

/// Verifies that a registered COM CLSID's `InprocServer32` DLL actually exists on disk, so stale registry
/// leftovers from an uninstalled Google Drive never activate overlays, threads, or context-menu hooks.
fn clsid_dll_exists(g: GUID) -> bool {
    let brace = format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        g.data1, g.data2, g.data3,
        g.data4[0], g.data4[1], g.data4[2], g.data4[3],
        g.data4[4], g.data4[5], g.data4[6], g.data4[7],
    );
    for root in [r"HKLM\SOFTWARE\Classes\CLSID", r"HKCU\Software\Classes\CLSID"] {
        if let Some(raw) = reg::get_text(&format!(r"{root}\{brace}\InprocServer32"), "") {
            let trimmed = raw.trim().trim_matches('"');
            if !trimmed.is_empty() && Path::new(trimmed).is_file() {
                return true;
            }
        }
    }
    false
}

fn discover_overlay_clsids() -> OverlayClsids {
    const KEY: &str = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\ShellIconOverlayIdentifiers";
    let mut out = OverlayClsids { progress: None, pinned: None, cloud: None, blacklisted: None };
    for sub in reg::subkeys(KEY) {
        let name = sub.trim();
        if !name.starts_with("GoogleDrive") { continue; }
        let Some(clsid_str) = reg::get_text(&format!(r"{KEY}\{sub}"), "") else { continue };
        let Some(guid) = parse_guid(&clsid_str).filter(|&g| clsid_dll_exists(g)) else { continue };
        match name {
            "GoogleDriveProgressOverlayIconHandler" => out.progress = Some(guid),
            "GoogleDrivePinnedOverlayIconHandler" => out.pinned = Some(guid),
            "GoogleDriveCloudOverlayIconHandler" => out.cloud = Some(guid),
            "GoogleDriveMirrorBlacklistedOverlayIconHandler" => out.blacklisted = Some(guid),
            _ => {}
        }
    }
    out
}

fn overlay_clsids() -> OverlayClsids {
    static CLSIDS: OnceLock<OverlayClsids> = OnceLock::new();
    *CLSIDS.get_or_init(discover_overlay_clsids)
}

/// Discovers the DriveFS context menu handler CLSID from the registry (never hardcoding a versioned DLL path).
pub(crate) fn context_menu_clsid() -> Option<GUID> {
    static CLSID: OnceLock<Option<GUID>> = OnceLock::new();
    *CLSID.get_or_init(|| {
        const KEY: &str = r"HKLM\SOFTWARE\Classes\Directory\shellex\ContextMenuHandlers";
        if let Some(s) = reg::get_text(&format!(r"{KEY}\DriveFS 28 or later"), "")
            && let Some(g) = parse_guid(&s).filter(|&g| clsid_dll_exists(g))
        {
            return Some(g);
        }
        for sub in reg::subkeys(KEY) {
            if sub.trim().starts_with("DriveFS")
                && let Some(s) = reg::get_text(&format!(r"{KEY}\{sub}"), "")
                && let Some(g) = parse_guid(&s).filter(|&g| clsid_dll_exists(g))
            {
                return Some(g);
            }
        }
        None
    })
}

/// Extracts Google Drive mount drive letters (e.g. `'G'`) and mirrored local roots from `PerAccountPreferences` JSON.
pub(crate) fn parse_drivefs_prefs_roots(json: &str) -> (Vec<char>, Vec<PathBuf>) {
    let mut drives = Vec::new();
    let mut folders = Vec::new();
    for key in ["\"mount_point_path\"", "\"my_drive_mirror_path\""] {
        let mut rest = json;
        while let Some(pos) = rest.find(key) {
            rest = &rest[pos + key.len()..];
            let Some(colon) = rest.find(':') else { break };
            let after = rest[colon + 1..].trim_start();
            let Some(after_q) = after.strip_prefix('"') else { continue };
            let mut val = String::new();
            let mut chars = after_q.chars();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(next) = chars.next() {
                        match next {
                            '\\' => val.push('\\'),
                            '"' => val.push('"'),
                            '/' => val.push('/'),
                            _ => { val.push('\\'); val.push(next); }
                        }
                    }
                } else if c == '"' {
                    break;
                } else {
                    val.push(c);
                }
            }
            let trimmed = val.trim();
            if trimmed.is_empty() { continue; }
            let b = trimmed.as_bytes();
            if b.len() == 1 && b[0].is_ascii_alphabetic() {
                let ch = (b[0] as char).to_ascii_uppercase();
                if !drives.contains(&ch) { drives.push(ch); }
            } else if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                let tail = &trimmed[2..];
                if tail.is_empty() || tail == "\\" || tail == "/" {
                    let ch = (b[0] as char).to_ascii_uppercase();
                    if !drives.contains(&ch) { drives.push(ch); }
                } else {
                    folders.push(PathBuf::from(trimmed.trim_end_matches(['\\', '/'])));
                }
            }
        }
    }
    (drives, folders)
}

struct DriveRootsCache {
    refreshed: Instant,
    drive_is_gdrive: [Option<bool>; 26],
    pref_drives: Vec<char>,
    mirror_roots: Vec<String>, // lowercased with trailing '\'
}

impl DriveRootsCache {
    fn new() -> Self {
        let (pref_drives, folders) = reg::get_text(r"HKCU\Software\Google\DriveFS", "PerAccountPreferences")
            .map(|s| parse_drivefs_prefs_roots(&s))
            .unwrap_or_default();
        let mirror_roots = folders
            .into_iter()
            .map(|p| {
                let mut s = p.to_string_lossy().to_lowercase();
                if !s.ends_with('\\') { s.push('\\'); }
                s
            })
            .collect();
        Self {
            refreshed: Instant::now(),
            drive_is_gdrive: [None; 26],
            pref_drives,
            mirror_roots,
        }
    }

    fn check_drive(&mut self, letter: char) -> bool {
        let idx = (letter.to_ascii_uppercase() as u8).wrapping_sub(b'A') as usize;
        if idx >= 26 { return false; }
        if let Some(hit) = self.drive_is_gdrive[idx] { return hit; }
        let is_gd = is_volume_google_drive(letter)
            || (self.pref_drives.contains(&letter.to_ascii_uppercase()) && is_fixed_drive(letter));
        self.drive_is_gdrive[idx] = Some(is_gd);
        is_gd
    }
}

fn is_fixed_drive(letter: char) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    let root = crate::w(&format!("{}:\\", letter.to_ascii_uppercase()));
    unsafe { GetDriveTypeW(root.as_ptr()) == 3 } // DRIVE_FIXED
}

fn is_volume_google_drive(letter: char) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
    let root = crate::w(&format!("{}:\\", letter.to_ascii_uppercase()));
    let mut vol = [0u16; 64];
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            vol.as_mut_ptr(),
            vol.len() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 { return false; }
    let end = vol.iter().position(|&c| c == 0).unwrap_or(vol.len());
    let label = String::from_utf16_lossy(&vol[..end]);
    label.eq_ignore_ascii_case("Google Drive")
}

static ROOTS_CACHE: Mutex<Option<DriveRootsCache>> = Mutex::new(None);

pub(crate) fn clear_drive_cache() {
    *ROOTS_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn drive_letter_of(path: &Path) -> Option<char> {
    let s = path.as_os_str().to_str()?;
    let b = s.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        Some((b[0] as char).to_ascii_uppercase())
    } else {
        None
    }
}

/// Cheaply returns `true` when `path` lies inside a Google Drive virtual drive or mirrored DriveFS folder.
/// Non-Google-Drive local folders (`C:\`, `D:\`, `F:\`, etc.) return `false` in O(1) without ever loading `drivefsext.dll`.
pub(crate) fn is_gdrive_path(path: &Path) -> bool {
    if !overlay_clsids().any() && context_menu_clsid().is_none() { return false; }
    let s = path.to_string_lossy();
    if s.is_empty() || s.starts_with(r"\\") || s.starts_with("::") || s.starts_with("shell:") { return false; }
    if crate::zipx::split_zip(path).is_some() { return false; }
    let Some(letter) = drive_letter_of(path) else { return false };
    let mut guard = ROOTS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = match guard.as_mut() {
        Some(c) if c.refreshed.elapsed() < DRIVE_CACHE_TTL => c,
        _ => guard.insert(DriveRootsCache::new()),
    };
    if cache.check_drive(letter) { return true; }
    if !cache.mirror_roots.is_empty() {
        let lower = s.to_lowercase();
        for root in &cache.mirror_roots {
            if lower.starts_with(root.as_str()) || lower == root.trim_end_matches('\\') {
                return true;
            }
        }
    }
    false
}

/// Normalized case-insensitive path key for the UI-thread status map.
fn path_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

static GDRIVE_GEN: AtomicU32 = AtomicU32::new(1);
fn cur_gen() -> u32 { GDRIVE_GEN.load(Relaxed) }

struct Ask {
    era: u32,
    epoch: u32,
    hwnd: isize,
    dir: PathBuf,
    row_hint: usize,
    path: PathBuf,
    is_dir: bool,
}

struct Found {
    era: u32,
    epoch: u32,
    dir: PathBuf,
    row_hint: usize,
    path: PathBuf,
    state: GDriveState,
}

struct WorkQueue {
    items: Mutex<Vec<Ask>>,
    more: Condvar,
}

impl WorkQueue {
    const fn new() -> Self {
        Self { items: Mutex::new(Vec::new()), more: Condvar::new() }
    }

    fn push(&self, a: Ask) {
        let mut g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        // Bound backlog if user scrolls rapidly through a huge Drive folder.
        if g.len() >= 1024 { g.drain(..512); }
        g.push(a);
        self.more.notify_one();
    }

    fn next(&self) -> Ask {
        let mut g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let live_era = wm::LISTING.current();
            let live_gen = cur_gen();
            while let Some(a) = g.pop() {
                if a.era == live_era && a.epoch == live_gen { return a; }
            }
            g = self.more.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct Inbox {
    items: VecDeque<Found>,
    wake_posted: bool,
}

static INBOX: Mutex<Inbox> = Mutex::new(Inbox { items: VecDeque::new(), wake_posted: false });

pub(crate) fn has_pending() -> bool {
    !INBOX.lock().unwrap_or_else(|e| e.into_inner()).items.is_empty()
}

fn on_wake_give_up(dead: bool) {
    if dead { clear_inbox(); } else { INBOX.lock().unwrap_or_else(|e| e.into_inner()).wake_posted = false; }
}

fn enqueue_found(hwnd: isize, item: Found) {
    if hwnd == 0 { return; }
    let should_post = {
        let mut g = INBOX.lock().unwrap_or_else(|e| e.into_inner());
        g.items.push_back(item);
        if !g.wake_posted { g.wake_posted = true; true } else { false }
    };
    if should_post { wm::wake_or_retry(hwnd, wm::WM_GDRIVE, has_pending, on_wake_give_up); }
}

pub(crate) fn clear_inbox() {
    let mut g = INBOX.lock().unwrap_or_else(|e| e.into_inner());
    g.wake_posted = false;
    g.items.clear();
}

struct OverlayHandlers {
    progress: Option<IShellIconOverlayIdentifier>,
    pinned: Option<IShellIconOverlayIdentifier>,
    cloud: Option<IShellIconOverlayIdentifier>,
    blacklisted: Option<IShellIconOverlayIdentifier>,
}

impl OverlayHandlers {
    unsafe fn create() -> Self {
        let ids = overlay_clsids();
        let make = |g: Option<GUID>, state: GDriveState| -> Option<IShellIconOverlayIdentifier> {
            let guid = g?;
            let h: IShellIconOverlayIdentifier = unsafe { CoCreateInstance(&guid, None, CLSCTX_INPROC_SERVER).ok()? };
            let mut buf = [0u16; 260];
            let mut idx = 0i32;
            let mut flags = 0u32;
            if unsafe { h.GetOverlayInfo(&mut buf, &mut idx, &mut flags) }.is_ok() {
                let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                let file = String::from_utf16_lossy(&buf[..end]);
                if !file.is_empty() {
                    icons::register_icon_source(state, file, idx);
                }
            }
            Some(h)
        };
        Self {
            progress: make(ids.progress, GDriveState::Syncing),
            pinned: make(ids.pinned, GDriveState::Offline),
            cloud: make(ids.cloud, GDriveState::Cloud),
            blacklisted: make(ids.blacklisted, GDriveState::Blacklisted),
        }
    }
}

/// Explicit raw-HRESULT `IsMemberOf` check: `S_OK` (0) = member, `S_FALSE` (1) = NOT member!
unsafe fn is_member_of(handler: &IShellIconOverlayIdentifier, path: PCWSTR, attr: u32) -> bool {
    use windows::core::Interface;
    // windows-rs wraps IsMemberOf -> Result<()> where both S_OK(0) and S_FALSE(1) return Ok(()).
    // Calling the vtable entry directly gives the exact HRESULT so S_FALSE(1) is never mistaken for S_OK(0).
    let hr = unsafe { (Interface::vtable(handler).IsMemberOf)(Interface::as_raw(handler), path, attr) };
    hr.0 == 0 // S_OK
}

impl OverlayHandlers {
    unsafe fn query(&self, path: &Path, is_dir: bool) -> GDriveState {
        let wide: Vec<u16> = crate::w(&path.to_string_lossy());
        let pcw = PCWSTR(wide.as_ptr());
        let attr = if is_dir { 0x10u32 } else { 0x80u32 };
        let checks: [(&Option<IShellIconOverlayIdentifier>, GDriveState); 4] = [
            (&self.progress, GDriveState::Syncing),
            (&self.pinned, GDriveState::Offline),
            (&self.cloud, GDriveState::Cloud),
            (&self.blacklisted, GDriveState::Blacklisted),
        ];
        for (handler, state) in checks {
            if let Some(h) = handler
                && unsafe { is_member_of(h, pcw, attr) }
            {
                return state;
            }
        }
        GDriveState::None
    }
}

fn spawn_and_ask(a: Ask) -> bool {
    if a.hwnd == 0 { return false; }
    static WORK: WorkQueue = WorkQueue::new();
    static STARTED: OnceLock<bool> = OnceLock::new();
    let started = *STARTED.get_or_init(|| {
        std::thread::Builder::new()
            .name("rx-gdrive-overlay".into())
            .spawn(|| unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                let handlers = OverlayHandlers::create();
                loop {
                    let req = WORK.next();
                    let state = handlers.query(&req.path, req.is_dir);
                    if wm::LISTING.is_live(req.era) && req.epoch == cur_gen() {
                        enqueue_found(req.hwnd, Found {
                            era: req.era,
                            epoch: req.epoch,
                            dir: req.dir,
                            row_hint: req.row_hint,
                            path: req.path,
                            state,
                        });
                    }
                }
            })
            .is_ok()
    });
    if started { WORK.push(a); }
    started
}

thread_local! {
    static STATUS: RefCell<HashMap<String, GDriveState>> = RefCell::new(HashMap::new());
    static PREV: RefCell<HashMap<String, GDriveState>> = RefCell::new(HashMap::new());
    static ASKED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// Paths recently toggled via right-click: `(path, state_before_toggle, started_at)`.
    /// Polled briefly until the item transitions to a settled state (or `TOGGLE_POLL_TTL` expires).
    static WATCHED: RefCell<Vec<(PathBuf, GDriveState, Instant)>> = const { RefCell::new(Vec::new()) };
}

/// Non-blocking status lookup for row `i` at `path`.
/// Returns cached status if ready; otherwise schedules a background query and returns the previous-reload status (if any).
pub(crate) fn state_soon(hwnd: HWND, dir: &Path, row_idx: usize, path: &Path, is_dir: bool) -> GDriveState {
    if !overlay_clsids().any() { return GDriveState::None; }
    let key = path_key(path);
    if let Some(st) = STATUS.with_borrow(|m| m.get(&key).copied()) {
        return st;
    }
    if !hwnd.is_null() {
        let newly_asked = ASKED.with_borrow_mut(|s| s.insert(key.clone()));
        if newly_asked {
            let ok = spawn_and_ask(Ask {
                era: wm::LISTING.current(),
                epoch: cur_gen(),
                hwnd: hwnd as isize,
                dir: dir.to_path_buf(),
                row_hint: row_idx,
                path: path.to_path_buf(),
                is_dir,
            });
            if !ok { ASKED.with_borrow_mut(|s| { s.remove(&key); }); }
        }
    }
    PREV.with_borrow(|m| m.get(&key).copied()).unwrap_or(GDriveState::Unknown)
}

/// `wm::WM_GDRIVE` / `gdrive::DRAIN_TIMER`: applies coalesced Google Drive overlay results and repaints changed rows.
pub(crate) unsafe fn drain(h: HWND) {
    let start = Instant::now();
    let live_era = wm::LISTING.current();
    let live_gen = cur_gen();
    let mut dirty = Vec::new();
    let mut col_dirty = false;
    let mut any_syncing = false;
    let mut processed = 0usize;

    while processed < MAX_PER_SLICE && start.elapsed() < SLICE_BUDGET {
        let found = {
            let mut g = INBOX.lock().unwrap_or_else(|e| e.into_inner());
            g.items.pop_front()
        };
        let Some(f) = found else { break };
        if f.era != live_era || f.epoch != live_gen { continue; }
        let key = path_key(&f.path);
        let prev = STATUS.with_borrow(|m| m.get(&key).copied())
            .or_else(|| PREV.with_borrow(|m| m.get(&key).copied()))
            .unwrap_or(GDriveState::Unknown);
        STATUS.with_borrow_mut(|m| { m.insert(key.clone(), f.state); });
        if f.state == GDriveState::Syncing { any_syncing = true; }
        if prev != f.state {
            col_dirty = true;
            let row_idx = ST.with(|c| {
                let st = c.try_borrow().ok()?;
                if st.dir != f.dir && !ui::searching() { return None; }
                let matches = |r: &Row| !r.hdr && crate::exact::row_path(&st.dir, &r.name) == f.path;
                if st.rows.get(f.row_hint).is_some_and(matches) {
                    Some(f.row_hint)
                } else {
                    st.rows.iter().position(matches)
                }
            });
            if let Some(idx) = row_idx {
                dirty.push(idx);
            } else if dual::is_visible() {
                unsafe { dual::invalidate_partner_list(); }
            }
        }
        processed += 1;
    }

    let more = {
        let mut g = INBOX.lock().unwrap_or_else(|e| e.into_inner());
        if g.items.is_empty() { g.wake_posted = false; false } else { true }
    };
    if more {
        if unsafe { SetTimer(h, DRAIN_TIMER, 15, None) } == 0
            && (h.is_null() || unsafe { PostMessageW(h, wm::WM_GDRIVE, 0, 0) } == 0)
        {
            INBOX.lock().unwrap_or_else(|e| e.into_inner()).wake_posted = false;
        }
    } else if !h.is_null() {
        unsafe { KillTimer(h, DRAIN_TIMER); }
    }

    if any_syncing && !h.is_null() {
        unsafe { SetTimer(h, SYNC_TIMER, SYNC_POLL_MS, None); }
    }

    let list = ST.with_borrow(|st| st.list);
    if !dirty.is_empty() {
        unsafe { listing::pictures::redraw_rows(list, &dirty); }
    }
    if col_dirty {
        columns::repaint();
    }
}

/// Called right before a folder loads (`same` = same directory reloaded).
pub(crate) fn before_load(same: bool) {
    let old = STATUS.take();
    ASKED.with_borrow_mut(HashSet::clear);
    if same {
        PREV.with_borrow_mut(|p| {
            for (k, v) in old { p.insert(k, v); }
        });
    } else {
        PREV.with_borrow_mut(HashMap::clear);
        WATCHED.with_borrow_mut(Vec::clear);
    }
}

/// Explicit refresh (F5 / toolbar reload / theme change): re-queries all visible items cleanly.
pub(crate) fn refresh() {
    GDRIVE_GEN.fetch_add(1, Relaxed);
    clear_drive_cache();
    let old = STATUS.take();
    PREV.with_borrow_mut(|p| {
        for (k, v) in old { p.insert(k, v); }
    });
    ASKED.with_borrow_mut(HashSet::clear);
    clear_inbox();
}

/// Stops the syncing follow-up timer (e.g. when navigating away from Google Drive).
pub(crate) unsafe fn stop_sync_timer(h: HWND) {
    if !h.is_null() { unsafe { KillTimer(h, SYNC_TIMER); } }
}

/// Schedules immediate + short-term follow-up status refreshes after toggling Offline/Streaming on `paths`.
pub(crate) fn after_toggle(h: HWND, paths: &[PathBuf]) {
    if h.is_null() || paths.is_empty() || !overlay_clsids().any() { return; }
    let now = Instant::now();
    WATCHED.with_borrow_mut(|w| {
        for p in paths {
            let key = path_key(p);
            let before = STATUS.with_borrow(|m| m.get(&key).copied())
                .or_else(|| PREV.with_borrow(|m| m.get(&key).copied()))
                .unwrap_or(GDriveState::Unknown);
            if let Some(existing) = w.iter_mut().find(|e| e.0 == *p) {
                existing.1 = before;
                existing.2 = now;
            } else {
                w.push((p.clone(), before, now));
            }
        }
    });
    unsafe { SetTimer(h, SYNC_TIMER, 250, None); }
}

fn recheck_paths(h: HWND, paths: &[PathBuf]) {
    let dir = cur_dir();
    let era = wm::LISTING.current();
    let epoch = cur_gen();
    for p in paths {
        let key = path_key(p);
        let old = STATUS.with_borrow_mut(|m| m.remove(&key));
        if let Some(st) = old {
            PREV.with_borrow_mut(|m| { m.insert(key.clone(), st); });
        }
        ASKED.with_borrow_mut(|s| { s.insert(key); });
        let row_hint = ST.with_borrow(|st| {
            st.rows.iter().position(|r| !r.hdr && crate::exact::row_path(&st.dir, &r.name) == *p).unwrap_or(0)
        });
        let _ = spawn_and_ask(Ask {
            era,
            epoch,
            hwnd: h as isize,
            dir: dir.clone(),
            row_hint,
            path: p.clone(),
            is_dir: p.is_dir(),
        });
    }
}

/// Periodic timer while any item is `Syncing` or was recently toggled via right-click.
pub(crate) unsafe fn on_sync_timer(h: HWND) {
    let dir = cur_dir();
    if !is_gdrive_path(&dir) && !ui::searching() {
        WATCHED.with_borrow_mut(Vec::clear);
        unsafe { KillTimer(h, SYNC_TIMER); }
        return;
    }
    let mut to_recheck: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // 1. Any currently Syncing rows in the active listing
    ST.with_borrow(|st| {
        for r in &st.rows {
            if r.hdr { continue; }
            let p = crate::exact::row_path(&st.dir, &r.name);
            let k = path_key(&p);
            if STATUS.with_borrow(|m| m.get(&k).copied() == Some(GDriveState::Syncing)) && seen.insert(k) {
                to_recheck.push(p);
            }
        }
    });

    // 2. Recently toggled paths (drop once settled to a new non-Syncing state or expired)
    WATCHED.with_borrow_mut(|w| {
        w.retain(|(p, before, started)| {
            if started.elapsed() >= TOGGLE_POLL_TTL { return false; }
            let k = path_key(p);
            let cur = STATUS.with_borrow(|m| m.get(&k).copied()).unwrap_or(GDriveState::Unknown);
            !(cur != GDriveState::Unknown && cur != GDriveState::Syncing && cur != *before)
        });
        for (p, _, _) in w.iter() {
            let k = path_key(p);
            if seen.insert(k) { to_recheck.push(p.clone()); }
        }
    });

    if to_recheck.is_empty() {
        unsafe { KillTimer(h, SYNC_TIMER); }
        return;
    }
    recheck_paths(h, &to_recheck);
    unsafe { SetTimer(h, SYNC_TIMER, SYNC_POLL_MS, None); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_drivefs_mount_and_mirror_preferences() {
        let json = r#"{"per_account_preferences":[{"key":"123","value":{"mount_point_path":"G"}},{"key":"456","value":{"mount_point_path":"H:\\","my_drive_mirror_path":"C:\\Users\\me\\My Drive"}}]}"#;
        let (drives, folders) = parse_drivefs_prefs_roots(json);
        assert_eq!(drives, vec!['G', 'H']);
        assert_eq!(folders, vec![PathBuf::from(r"C:\Users\me\My Drive")]);
    }

    #[test]
    fn parses_valid_and_rejects_invalid_guids() {
        assert!(parse_guid("{A8E52322-8734-481D-A7E2-27B309EF8D56}").is_some());
        assert!(parse_guid(" {EE15C2BD-CECB-49F8-A113-CA1BFC528F5B} ").is_some());
        assert!(parse_guid("not-a-guid").is_none());
        assert!(parse_guid("{short}").is_none());
    }

    #[test]
    fn non_gdrive_paths_are_rejected_fast() {
        assert!(!is_gdrive_path(Path::new("")));
        assert!(!is_gdrive_path(Path::new(THIS_PC)));
        assert!(!is_gdrive_path(Path::new(r"\\server\share")));
        assert!(!is_gdrive_path(Path::new(r"C:\Windows")));
    }

    #[test]
    fn state_badge_classification_is_exact() {
        assert!(!GDriveState::Unknown.has_badge());
        assert!(!GDriveState::None.has_badge());
        assert!(GDriveState::Cloud.has_badge());
        assert!(GDriveState::Offline.has_badge());
        assert!(GDriveState::Syncing.has_badge());
        assert!(GDriveState::Blacklisted.has_badge());
    }

    #[test]
    fn live_gdrive_overlay_and_icons_when_mounted() {
        let (Some(cloud_dir), Some(offline_dir)) = (
            std::env::var_os("WINRUST_TEST_GDRIVE_CLOUD").map(PathBuf::from),
            std::env::var_os("WINRUST_TEST_GDRIVE_OFFLINE").map(PathBuf::from),
        ) else {
            return;
        };
        if !cloud_dir.exists() || !offline_dir.exists() { return; }

        assert!(is_gdrive_path(&cloud_dir));
        assert!(is_gdrive_path(&offline_dir));

        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let handlers = OverlayHandlers::create();
            assert_eq!(handlers.query(&cloud_dir, true), GDriveState::Cloud);
            assert_eq!(handlers.query(&offline_dir, true), GDriveState::Offline);
            assert_eq!(handlers.query(Path::new(r"C:\Windows"), true), GDriveState::None);

            // Verify native overlay icon extraction + cropped menu bitmap creation under GDI+.
            let (mut tok, mut inp): (usize, windows_sys::Win32::Graphics::GdiPlus::GdiplusStartupInput) = (0, std::mem::zeroed());
            inp.GdiplusVersion = 1;
            assert_eq!(windows_sys::Win32::Graphics::GdiPlus::GdiplusStartup(&mut tok, &inp, std::ptr::null_mut()), 0);
            for state in [GDriveState::Cloud, GDriveState::Offline, GDriveState::Syncing] {
                let bmp = icons::menu_bitmap(state, 16);
                assert!(!bmp.is_null(), "menu_bitmap failed for {state:?}");
                windows_sys::Win32::Graphics::Gdi::DeleteObject(bmp as _);
            }
            windows_sys::Win32::Graphics::GdiPlus::GdiplusShutdown(tok);
        }
    }
}
