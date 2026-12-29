#![allow(unsafe_op_in_unsafe_fn)]
use super::*;
use super::nav_pins::NAV;
use std::cell::{Cell, RefCell};
use std::sync::{Mutex, OnceLock, atomic::{AtomicBool, AtomicU32}};
use std::time::{Duration, Instant};

/// The installed Linux distributions, from the registry: asking the \\wsl.localhost share would start them.
pub(crate) fn wsl_distros() -> Vec<String> {
    use windows_sys::Win32::System::Registry::*;
    const LXSS: &str = r"Software\Microsoft\Windows\CurrentVersion\Lxss";
    let (mut out, mut k) = (vec![], ptr::null_mut());
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, w(LXSS).as_ptr(), 0, KEY_READ, &mut k) != 0 { return out; }
        for i in 0.. {
            let (mut name, mut n) = ([0u16; 64], 64u32);
            if RegEnumKeyExW(k, i, name.as_mut_ptr(), &mut n, ptr::null(), ptr::null_mut(), ptr::null_mut(), ptr::null_mut()) != 0 { break; }
            let key = format!(r"HKCU\{LXSS}\{}", String::from_utf16_lossy(&name[..n as usize]));
            out.extend(winrust_common::reg::get_text(&key, "DistributionName").filter(|d| !d.starts_with("docker-desktop")));
        }
        RegCloseKey(k);
    }
    out
}

pub(crate) struct Drive { pub(crate) root: String, pub(crate) title: String, pub(crate) kind: &'static str, pub(crate) cap: Option<(u64, u64)>, pub(crate) icon: SHSTOCKICONID, pub(crate) sys: i32 } // sys: the row's icon in the system image list (the drive's own, else the stock one), -1 = none

/// Background update posted back to the UI thread via `wm::DRIVES_UPDATE`.
pub(crate) enum DriveUpdate {
    /// Volume label, free/total bytes, and shell icon for a single drive (queried off the UI thread).
    Meta {
        root: String,
        label: Option<String>,
        cap: Option<(u64, u64)>,
        sys: Option<i32>,
    },
    /// Whether any portable MTP/PTP device is attached (queried off the UI thread).
    Portable(bool),
}

#[derive(Clone)]
struct CachedDrive {
    label: Option<String>,
    cap: Option<(u64, u64)>,
    sys: Option<i32>,
}

/// Process-wide cache of previously probed drive metadata so instant UI rebuilds never block on sleeping HDDs.
static DRIVE_CACHE: OnceLock<Mutex<HashMap<String, CachedDrive>>> = OnceLock::new();
/// One bit per drive letter `A..Z` currently being probed on a worker thread (prevents piling threads on a hung USB disk).
static IN_FLIGHT_DRIVES: AtomicU32 = AtomicU32::new(0);
/// Prevents overlapping portable-device COM probes.
static PORTABLE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
/// Last asynchronously observed portable-device presence.
static HAS_PORTABLE: AtomicBool = AtomicBool::new(false);

const ACTIVE_CAP_POLL_INTERVAL: Duration = Duration::from_secs(5);
const THIS_PC_CAP_POLL_INTERVAL: Duration = Duration::from_secs(15);

thread_local! {
    pub(crate) static DRIVES: RefCell<Vec<Drive>> = const { RefCell::new(Vec::new()) };
    static LAST_ACTIVE_CAP_POLL: Cell<Option<Instant>> = const { Cell::new(None) };
    static LAST_PC_CAP_POLL: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn drive_cache() -> &'static Mutex<HashMap<String, CachedDrive>> {
    DRIVE_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn has_portable_cached() -> bool {
    HAS_PORTABLE.load(Relaxed)
}

fn drive_bit(root: &str) -> Option<u32> {
    let b = root.as_bytes().first().copied()?.to_ascii_uppercase();
    b.is_ascii_uppercase().then(|| 1u32 << (b - b'A'))
}

fn format_drive_title(kind: &str, root: &str, label: Option<&str>) -> String {
    let letter = root.as_bytes().first().copied().map(|b| (b as char).to_ascii_uppercase()).unwrap_or('?');
    let name = match label {
        Some(l) if !l.is_empty() => l,
        _ => kind,
    };
    format!("{name} ({letter}:)")
}

/// Extracts the drive root (`"C:\\"`) from an absolute local path, or `None` for virtual/UNC paths.
pub(crate) fn drive_root_of(dir: &Path) -> Option<String> {
    let s = dir.to_string_lossy();
    let trimmed = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(format!("{}:\\", (bytes[0] as char).to_ascii_uppercase()))
    } else {
        None
    }
}

/// Zero-blocking-disk drive list built purely from kernel mount masks, cached metadata, and stock icons.
/// Safe to call on the UI thread at startup, on `WM_DEVICECHANGE`, and when rebuilding the sidebar; real
/// volume labels, capacities, and custom icons arrive asynchronously via `request_all_drives_async`.
pub(crate) fn drive_inventory_fast() -> Vec<Drive> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    let mut drives = Vec::new();
    let cache_snap = drive_cache().lock().ok().map(|m| m.clone()).unwrap_or_default();
    let mask = unsafe { GetLogicalDrives() };
    // Prune unmounted drive letters from the cache so re-inserted media does not keep stale labels/capacities.
    if let Ok(mut cache) = drive_cache().lock() {
        cache.retain(|root, _| drive_bit(root).is_some_and(|b| mask & b != 0));
    }
    unsafe {
        for i in 0..26u32 {
            if mask & (1 << i) == 0 { continue; }
            let letter = (b'A' + i as u8) as char;
            let root = format!("{letter}:\\");
            let path = w(&root);
            let (kind, icon) = match GetDriveTypeW(path.as_ptr()) {
                2 => (t!("Съёмный диск", "Removable drive", ar: "محرك أقراص قابل للإزالة", ja: "リムーバブル ドライブ", pt: "Unidade removível", zh: "可移动驱动器", es: "Unidad extraíble", tw: "卸除式磁碟機", uk: "Знімний диск", fr: "Lecteur amovible", de: "Wechseldatenträger", tr: "Çıkarılabilir sürücü", pl: "Dysk wymienny"), SIID_DRIVEREMOVE),
                3 => (t!("Локальный диск", "Local disk", ar: "قرص محلي", ja: "ローカル ディスク", pt: "Disco local", zh: "本地磁盘", es: "Disco local", de: "Lokaler Datenträger", fr: "Disque local", tr: "Yerel disk", tw: "本機磁碟", uk: "Локальний диск", pl: "Dysk lokalny"), SIID_DRIVEFIXED),
                4 => (t!("Сетевой диск", "Network drive", ar: "محرك أقراص الشبكة", ja: "ネットワーク ドライブ", pt: "Unidade de rede", zh: "网络驱动器", es: "Unidad de red", tw: "網路磁碟機", uk: "Мережевий диск", fr: "Lecteur réseau", de: "Netzlaufwerk", tr: "Ağ sürücüsü", pl: "Dysk sieciowy"), SIID_DRIVENET),
                5 => (t!("Оптический диск", "Optical drive", ar: "محرك الأقراص الضوئية", ja: "光学ドライブ", pt: "Unidade ótica", zh: "光驱", es: "Unidad óptica", tw: "光碟機", uk: "Оптичний дисковод", fr: "Lecteur optique", de: "Optisches Laufwerk", tr: "Optik sürücü", pl: "Napęd optyczny"), SIID_DRIVECD),
                6 => (t!("RAM-диск", "RAM disk", ar: "قرص RAM", ja: "RAM ディスク", pt: "Disco RAM", zh: "内存盘", es: "Disco RAM", tw: "RAM 磁碟", uk: "RAM-диск", fr: "Disque RAM", de: "RAM-Datenträger", tr: "RAM diski", pl: "Dysk RAM"), SIID_DRIVEFIXED),
                _ => continue,
            };
            if icon == SIID_DRIVENET {
                // the local redirector's table, not the server: a dead share answers at once (#1109)
                let (local, mut remote) = (w(&format!("{letter}:")), [0u16; 300]);
                let mut len = remote.len() as u32;
                let mut label = String::new();
                if windows_sys::Win32::NetworkManagement::WNet::WNetGetConnectionW(local.as_ptr(), remote.as_mut_ptr(), &mut len) == 0 {
                    let remote = wstr(remote.as_ptr());
                    label = share_label(&remote).or_else(|| share_title(&remote)).unwrap_or_default();
                }
                let title = format_drive_title(kind, &root, Some(&label));
                let sys = stock_icon(icon);
                drives.push(Drive { root, title, kind, cap: None, icon, sys });
                continue;
            }
            let cached = cache_snap.get(&root);
            let title = format_drive_title(kind, &root, cached.and_then(|c| c.label.as_deref()));
            let cap = cached.and_then(|c| c.cap);
            let sys = cached.and_then(|c| c.sys).filter(|&i| i >= 0).unwrap_or_else(|| stock_icon(icon));
            drives.push(Drive { root, title, kind, cap, icon, sys });
        }
    }
    drives
}

struct DriveProbeGuard(u32);
impl Drop for DriveProbeGuard {
    fn drop(&mut self) {
        IN_FLIGHT_DRIVES.fetch_and(!self.0, Relaxed);
    }
}

/// Probes a single non-network drive on its own background worker thread so a sleeping or stalling HDD never
/// blocks the UI thread or delays fast SSDs. Duplicate probes for the same letter are dropped while in flight.
fn spawn_drive_probe(h: HWND, root: String, full_meta: bool) {
    if h.is_null() { return; }
    let Some(bit) = drive_bit(&root) else { return };
    if IN_FLIGHT_DRIVES.fetch_or(bit, Relaxed) & bit != 0 {
        return; // a probe for this exact drive letter is already running (e.g. spinning up)
    }
    let hw = h as isize;
    let res = std::thread::Builder::new()
        .name(format!("drive-probe-{}", &root[..1]))
        .spawn(move || {
            let _guard = DriveProbeGuard(bit);
            use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
            let (label, cap, sys) = if full_meta {
                let _com = unsafe { crate::actions::ComGuard::init_sta() };
                let path = w(&root);
                let mut vol_buf = [0u16; 64];
                let vol_ok = unsafe {
                    GetVolumeInformationW(
                        path.as_ptr(),
                        vol_buf.as_mut_ptr(),
                        vol_buf.len() as u32,
                        ptr::null_mut(),
                        ptr::null_mut(),
                        ptr::null_mut(),
                        ptr::null_mut(),
                        0,
                    ) != 0
                };
                let (label, cap) = if vol_ok {
                    (Some(wstr(vol_buf.as_ptr())), capacity(&root))
                } else {
                    (None, None)
                };
                let sys = Some(own_icon(&path)).filter(|&i| i >= 0);
                (label, cap, sys)
            } else {
                (None, capacity(&root), None)
            };
            if let Ok(mut cache) = drive_cache().lock() {
                let entry = cache.entry(root.clone()).or_insert(CachedDrive { label: None, cap: None, sys: None });
                if label.is_some() { entry.label = label.clone(); }
                if cap.is_some() { entry.cap = cap; }
                if sys.is_some() { entry.sys = sys; }
            }
            let _ = wm::DRIVES_UPDATE.post(hw, DriveUpdate::Meta { root, label, cap, sys });
        });
    if res.is_err() {
        IN_FLIGHT_DRIVES.fetch_and(!bit, Relaxed);
    }
}

/// Schedules background probes for all mounted non-network drives (parallel per letter, deduplicated).
pub(crate) fn request_all_drives_async(h: HWND, full_meta: bool) {
    if h.is_null() { return; }
    let roots: Vec<String> = DRIVES.with_borrow(|drives| {
        drives
            .iter()
            .filter(|d| d.icon != SIID_DRIVENET && (full_meta || d.cap.is_some()))
            .map(|d| d.root.clone())
            .collect()
    });
    for root in roots {
        spawn_drive_probe(h, root, full_meta);
    }
}

/// Schedules an async capacity-only probe for the single local drive containing `dir` (never pokes other HDDs).
pub(crate) fn request_drive_capacity_async(h: HWND, dir: &Path) {
    if h.is_null() { return; }
    let Some(root) = drive_root_of(dir) else { return };
    let local = DRIVES.with_borrow(|drives| {
        drives.iter().any(|d| d.root.eq_ignore_ascii_case(&root) && d.icon != SIID_DRIVENET)
    });
    if local {
        spawn_drive_probe(h, root, false);
    }
}

/// Periodically schedules async free-space refreshes without waking idle/sleeping HDDs:
/// - On `This PC`, refreshes all drives every 15s (off the UI thread).
/// - In normal folders, refreshes ONLY the active drive (and dual-pane partner drive) every 5s.
pub(crate) fn poll_capacity_async(h: HWND, dir: &Path, partner_dir: Option<&Path>, on_this_pc: bool) {
    if h.is_null() { return; }
    let now = Instant::now();
    if on_this_pc {
        if LAST_PC_CAP_POLL.get().is_none_or(|t| now.duration_since(t) >= THIS_PC_CAP_POLL_INTERVAL) {
            LAST_PC_CAP_POLL.set(Some(now));
            request_all_drives_async(h, false);
        }
        return;
    }
    if LAST_ACTIVE_CAP_POLL.get().is_none_or(|t| now.duration_since(t) >= ACTIVE_CAP_POLL_INTERVAL) {
        LAST_ACTIVE_CAP_POLL.set(Some(now));
        request_drive_capacity_async(h, dir);
        if let Some(pdir) = partner_dir
            && drive_root_of(pdir) != drive_root_of(dir)
        {
            request_drive_capacity_async(h, pdir);
        }
    }
}

/// Probes MTP/PTP portable devices on a background STA thread so startup and `WM_DEVICECHANGE` never block UI.
pub(crate) fn schedule_portable_probe(h: HWND) {
    if h.is_null() || PORTABLE_IN_FLIGHT.swap(true, Relaxed) { return; }
    let hw = h as isize;
    let res = std::thread::Builder::new()
        .name("portable-probe".into())
        .spawn(move || {
            struct Guard;
            impl Drop for Guard { fn drop(&mut self) { PORTABLE_IN_FLIGHT.store(false, Relaxed); } }
            let _g = Guard;
            let _com = unsafe { crate::actions::ComGuard::init_sta() };
            let has = crate::sh::has_portable_devices();
            HAS_PORTABLE.store(has, Relaxed);
            let _ = wm::DRIVES_UPDATE.post(hw, DriveUpdate::Portable(has));
        });
    if res.is_err() {
        PORTABLE_IN_FLIGHT.store(false, Relaxed);
    }
}

/// Pure helper that merges a single background drive probe into `drives`.
/// Returns `(changed_ui, icon_changed)`.
fn apply_drive_meta(drives: &mut [Drive], root: &str, label: Option<&str>, cap: Option<(u64, u64)>, sys: Option<i32>) -> (bool, bool) {
    let Some(d) = drives.iter_mut().find(|d| d.root.eq_ignore_ascii_case(root)) else {
        return (false, false);
    };
    let mut changed = false;
    let mut icon_changed = false;
    if let Some(lbl) = label {
        let next_title = format_drive_title(d.kind, &d.root, Some(lbl));
        if d.title != next_title {
            d.title = next_title;
            changed = true;
        }
    }
    if let Some(c) = cap {
        let visually_diff = d.cap.is_none_or(|old| old != c && shown(old) != shown(c));
        if visually_diff {
            d.cap = Some(c);
            changed = true;
        }
    }
    if let Some(ic) = sys && ic >= 0 && d.sys != ic {
        d.sys = ic;
        changed = true;
        icon_changed = true;
    }
    (changed, icon_changed)
}

/// Applies an asynchronous `DriveUpdate` delivered to the main window on `WM_DRIVES`.
pub(crate) unsafe fn apply_drive_update(h: HWND, upd: DriveUpdate) {
    match upd {
        DriveUpdate::Meta { root, label, cap, sys } => {
            let (changed, icon_changed, new_info) = DRIVES.with_borrow_mut(|drives| {
                let (c, ic) = apply_drive_meta(drives, &root, label.as_deref(), cap, sys);
                let info = drives.iter().find(|d| d.root.eq_ignore_ascii_case(&root)).map(|d| (d.title.clone(), d.cap, d.sys));
                (c, ic, info)
            });
            if !changed { return; }
            if let Some((title, new_cap, new_sys)) = new_info {
                NAV.with_borrow_mut(|nav| {
                    for it in nav.iter_mut() {
                        if it.path.to_str().is_some_and(|p| p.eq_ignore_ascii_case(&root)) {
                            it.title = title.clone();
                            it.cap = new_cap;
                        }
                    }
                });
                nav_dirty();
                if showing_drives() {
                    let list = ST.with_borrow_mut(|st| {
                        if icon_changed {
                            for r in &mut st.rows {
                                if !r.hdr && r.grp == 0 && r.name.eq_ignore_ascii_case(&root) {
                                    r.icon = new_sys;
                                }
                            }
                        }
                        st.list
                    });
                    if !list.is_null() {
                        InvalidateRect(list, ptr::null(), 0);
                    }
                }
                if showing_drives() || cur_dir().parent().is_none() {
                    details::refresh();
                }
            }
        }
        DriveUpdate::Portable(has) => {
            HAS_PORTABLE.store(has, Relaxed);
            let shown_now = NAV.with_borrow(|nav| nav.iter().any(|it| it.path.as_os_str() == crate::sh::PORTABLE));
            if !section_folded(Section::Network) && shown_now != has {
                nav_rebuild();
            }
        }
    }
    let _ = h;
}

/// (free, total) bytes of the drive with root `root`; None when Windows cannot tell.
fn capacity(root: &str) -> Option<(u64, u64)> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let (mut free, mut total) = (0u64, 0u64);
    let ok = unsafe { GetDiskFreeSpaceExW(w(root).as_ptr(), &mut free, &mut total, ptr::null_mut()) };
    (ok != 0 && total > 0).then_some((free, total))
}

/// What a drive's capacity looks like: the sizes in words, and the bar. Every program that writes anything moves the free
/// space, and most of the time none of this changes.
fn shown(cap: (u64, u64)) -> (String, String, String, u128) {
    (size_text(cap.0), size_text(cap.1), free_text(cap), cap.0 as u128 * 1000 / cap.1.max(1) as u128)
}

/// Takes the new capacity of each drive that had one, if it looks different; true if any does. A drive without one is not
/// asked: a network share can stall the UI, and an empty reader gets its own refresh when a card goes in. A failed read keeps
/// the old value.
#[cfg(test)]
fn update_capacity(drives: &mut [Drive], read: impl Fn(&str) -> Option<(u64, u64)>) -> bool {
    let mut changed = false;
    for d in drives.iter_mut().filter(|d| d.cap.is_some()) {
        if let Some(cap) = read(&d.root).filter(|&c| d.cap != Some(c) && d.cap.map(shown) != Some(shown(c))) {
            d.cap = Some(cap);
            changed = true;
        }
    }
    changed
}

/// `\\server\share` as Explorer names a mapped drive: `share (\\server)`.
pub(crate) fn share_title(remote: &str) -> Option<String> {
    let (server, share) = remote.strip_prefix(r"\\")?.trim_end_matches('\\').split_once('\\')?;
    (!server.is_empty() && !share.is_empty()).then(|| format!(r"{share} (\\{server})"))
}

/// The name the user gave a mapped drive in Explorer (#1932). It is kept per share, not per letter.
fn share_label(remote: &str) -> Option<String> {
    winrust_common::reg::get_text(&share_label_key(remote), "_LabelFromReg").filter(|l| !l.trim().is_empty())
}

/// Explorer names the share's key after its path, with `#` for each `\`: `\\nas\leo` -> `##nas#leo`.
fn share_label_key(remote: &str) -> String {
    format!(r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\MountPoints2\{}", remote.trim_end_matches('\\').replace('\\', "#"))
}

/// System image-list index of a drive root's own icon (`root` is a NUL-terminated wide string); -1 = the shell has none.
pub(crate) fn own_icon(root: &[u16]) -> i32 {
    let mut fi: SHFILEINFOW = unsafe { std::mem::zeroed() };
    let ok = unsafe { SHGetFileInfoW(root.as_ptr(), 0, &mut fi, size_of::<SHFILEINFOW>() as u32, SHGFI_SYSICONINDEX | SHGFI_SMALLICON) };
    if ok != 0 { fi.iIcon } else { -1 }
}

/// System image-list index of a stock icon; -1 = none.
pub(crate) fn stock_icon(id: SHSTOCKICONID) -> i32 {
    let mut info = SHSTOCKICONINFO { cbSize: size_of::<SHSTOCKICONINFO>() as u32, ..Default::default() };
    if unsafe { SHGetStockIconInfo(id, SHGSI_SYSICONINDEX, &mut info) } >= 0 { info.iSysImageIndex } else { -1 }
}

/// The icon a drive row shows: its own, else the stock icon of its kind (both looked up once, in drive_inventory).
pub(crate) fn drive_icon(d: &Drive) -> i32 { d.sys }

/// The system image list's small icons (the same list the file list draws from).
pub(crate) fn small_icons() -> isize {
    thread_local! { static IL: Cell<isize> = const { Cell::new(0) }; }
    if IL.get() == 0 {
        let mut fi: SHFILEINFOW = unsafe { std::mem::zeroed() };
        IL.set(unsafe { SHGetFileInfoW(w("C:\\").as_ptr(), 0, &mut fi, size_of::<SHFILEINFOW>() as u32, SHGFI_SYSICONINDEX | SHGFI_SMALLICON) } as isize);
    }
    IL.get()
}

/// Section headings for This PC in group-id order: 0 = Devices and drives, 1 = Favorites.
pub fn this_pc_group_titles() -> Vec<String> {
    vec![
        t!(
            "Устройства и диски", "Devices and drives",
            ar: "الأجهزة ومحركات الأقراص", ja: "デバイスとドライブ", pt: "Dispositivos e unidades",
            zh: "设备和驱动器", cs: "Zařízení a jednotky", es: "Dispositivos y unidades",
            de: "Geräte und Laufwerke", fr: "Périphériques et lecteurs", tr: "Aygıtlar ve sürücüler",
            tw: "裝置和磁碟機", ko: "장치 및 드라이브", uk: "Пристрої та диски", pl: "Urządzenia i dyski"
        ).into(),
        labels::favorites_label().into(),
    ]
}

/// True when `r` is a Favorite folder row on This PC (group 1), rather than a drive or heading.
pub fn is_pc_favorite(r: &Row) -> bool { !r.hdr && r.grp == 1 }

pub fn drive_rows() -> Vec<Row> {
    let mut rows: Vec<Row> = DRIVES.with_borrow(|drives| drives.iter().map(|d| {
        Row { display_date: None, name: d.root.clone(), dir: true, size: 0, time: 0, icon: drive_icon(d), thumb: -1, hdr: false, grp: 0 }
    }).collect());
    for p in labels::folders() {
        if !p.as_os_str().is_empty() {
            rows.push(Row { display_date: None, name: p.to_string_lossy().into_owned(), dir: true, size: SIZE_UNKNOWN, time: 0, icon: -1, thumb: -1, hdr: false, grp: 1 });
        }
    }
    rows
}

/// Title, kind and (free, total) bytes of the drive with root `root`, from the last drive_inventory.
pub(crate) fn drive_info(root: &str) -> Option<(String, &'static str, Option<(u64, u64)>)> {
    DRIVES.with_borrow(|drives| drives.iter().find(|d| d.root == root).map(|d| (d.title.clone(), d.kind, d.cap)))
}

/// Classify from the sidebar's inventory without asking the filesystem again.
pub(crate) fn known_local_drive(letter: u8) -> bool {
    DRIVES.with_borrow(|drives| drives.iter().any(|d| d.root.as_bytes()[0].eq_ignore_ascii_case(&letter) && d.icon != SIID_DRIVENET))
}

pub fn drive_text(root: &str, column: i32) -> String {
    DRIVES.with_borrow(|drives| drives.iter().find(|d| d.root == root).map_or_else(String::new, |d| match column {
        0 => d.title.clone(),
        1 => d.cap.map_or_else(String::new, |(free, _)| size_text(free)),
        2 => d.kind.into(),
        _ => d.cap.map_or_else(String::new, |(_, total)| size_text(total)),
    }))
}

/// Not a folder: the left-pane row that opens the "Map network drive" dialog.
pub const MAPDRIVE: &str = "::mapdrive";
/// Not a folder either: the row that folds and unfolds the labelled folders below it.
pub const FAVORITES: &str = "::favorites";
/// Rows below "Favorites"; no other row has this glyph.
pub(crate) const FAVORITE_GLYPH: &str = "\u{E735}";
/// A row of the pane that is no folder: nothing can be dropped on it and it has no menu.
pub fn command_row(p: &Path) -> bool { p.as_os_str() == MAPDRIVE || p.as_os_str() == SAVENET || p.as_os_str() == RECENT || p.as_os_str() == FAVORITES }

/// Whether a left-pane row can be opened in a new tab (middle click): section headings, command rows and Recycle Bin cannot.
pub(crate) fn can_open_nav_in_tab(p: &Path) -> bool {
    !p.as_os_str().is_empty() && !command_row(p) && !crate::is_bin(p)
}

pub fn nav_path(i: usize) -> Option<PathBuf> {
    NAV.with_borrow(|n| n.get(i).map(|x| x.path.clone()).filter(|p| !p.as_os_str().is_empty()))
}

pub fn nav_dirty() {
    let h = NAVWND.get() as HWND;
    if !h.is_null() { unsafe { InvalidateRect(h, ptr::null(), 0) }; }
}

#[cfg(test)]
mod share_title_tests {
    #[test]
    fn a_mapped_drive_is_named_like_in_explorer() {
        assert_eq!(super::share_title(r"\\nas\leo").as_deref(), Some(r"leo (\\nas)"));
        assert_eq!(super::share_title(r"\\nas"), None);
    }

    #[test]
    fn a_share_s_own_name_is_read_from_its_key() {
        for remote in [r"\\nas\leo", r"\\nas\leo\"] {
            assert!(super::share_label_key(remote).ends_with(r"\Explorer\MountPoints2\##nas#leo"));
        }
        assert!(super::share_label_key(r"\\nas\leo\photos").ends_with(r"\##nas#leo#photos"));
    }
}

#[cfg(test)]
mod capacity_tests {
    use super::{Drive, update_capacity};

    fn drive(root: &str, cap: Option<(u64, u64)>) -> Drive {
        Drive { root: root.into(), title: String::new(), kind: "", cap, icon: 0, sys: -1 }
    }

    #[test]
    fn only_drives_with_a_capacity_are_read_again() {
        let mut drives = vec![drive("C:\\", Some((50, 100))), drive("N:\\", None)];
        assert!(update_capacity(&mut drives, |root| { assert_eq!(root, "C:\\"); Some((40, 100)) }));
        assert_eq!((drives[0].cap, drives[1].cap), (Some((40, 100)), None));
        assert!(!update_capacity(&mut drives, |_| Some((40, 100)))); // the same: nothing to repaint
        assert!(!update_capacity(&mut drives, |_| None)); // a failed read keeps what is shown
        assert_eq!(drives[0].cap, Some((40, 100)));
    }

    #[test]
    fn a_few_bytes_that_no_text_shows_are_no_change() {
        const GB: u64 = 1 << 30;
        let mut drives = vec![drive("C:\\", Some((50 * GB, 100 * GB)))];
        assert!(!update_capacity(&mut drives, |_| Some((50 * GB + 4096, 100 * GB))));
        assert!(update_capacity(&mut drives, |_| Some((49 * GB, 100 * GB))));
    }

    #[test]
    fn drive_root_of_extracts_uppercase_root_and_skips_virtual_or_unc() {
        use std::path::Path;
        assert_eq!(super::drive_root_of(Path::new(r"k:\Video\Clips")).as_deref(), Some(r"K:\"));
        assert_eq!(super::drive_root_of(Path::new(r"\\?\c:\Users")).as_deref(), Some(r"C:\"));
        assert_eq!(super::drive_root_of(Path::new(r"\\nas\share")), None);
        assert_eq!(super::drive_root_of(Path::new(crate::THIS_PC)), None);
    }

    #[test]
    fn apply_drive_meta_updates_label_capacity_and_icon_incrementally() {
        const GB: u64 = 1 << 30;
        let mut drives = vec![Drive {
            root: "K:\\".into(),
            title: "Local disk (K:)".into(),
            kind: "Local disk",
            cap: None,
            icon: 0,
            sys: 1,
        }];
        let (changed, icon_changed) = super::apply_drive_meta(&mut drives, "K:\\", Some("HDD"), Some((400 * GB, 2000 * GB)), Some(7));
        assert!(changed && icon_changed);
        assert_eq!(drives[0].title, "HDD (K:)");
        assert_eq!(drives[0].cap, Some((400 * GB, 2000 * GB)));
        assert_eq!(drives[0].sys, 7);
        // Same visual metadata causes no redundant repaint.
        let (changed2, icon_changed2) = super::apply_drive_meta(&mut drives, "k:\\", Some("HDD"), Some((400 * GB + 1024, 2000 * GB)), Some(7));
        assert!(!changed2 && !icon_changed2);
    }
}

#[cfg(test)]
mod nav_tab_tests {
    use super::{FAVORITES, MAPDRIVE, can_open_nav_in_tab};
    use std::path::Path;

    #[test]
    fn navigable_sidebar_rows_can_open_in_a_new_tab() {
        for p in [
            r"C:\Users\me",
            r"C:\Users\me\Desktop",
            r"C:\Users\me\OneDrive",
            r"C:\",
            r"Z:\",
            r"\\wsl.localhost\Ubuntu\",
            r"\\server\share",
            crate::THIS_PC,
            crate::HOME,
            crate::sh::PORTABLE,
        ] {
            assert!(can_open_nav_in_tab(Path::new(p)), "expected tab-openable: {p}");
        }
    }

    #[test]
    fn non_tab_sidebar_rows_are_rejected() {
        for p in ["", MAPDRIVE, FAVORITES, crate::ui::RECENT, crate::BIN] {
            assert!(!can_open_nav_in_tab(Path::new(p)), "expected non-tab row: {p}");
        }
        assert!(!can_open_nav_in_tab(&Path::new(r"C:\Users\me\Desktop").join(crate::BIN)));
    }
}
