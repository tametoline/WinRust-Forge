//! Read-only Restart Manager + NtQueryInformationFile(FileProcessIdsUsingFileInformation) lookup.
//! Identifies processes holding either file handles OR directory/CWD handles (including console/background apps).
//! Only a confirmed, revalidated application window can receive WM_CLOSE. No handles with process termination rights.
use std::{
    collections::HashSet,
    ffi::c_void,
    fs,
    os::windows::{ffi::OsStrExt, fs::MetadataExt, io::{AsRawHandle, FromRawHandle, OwnedHandle}},
    path::{Path, PathBuf},
    ptr,
    sync::{Mutex, OnceLock, mpsc},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS, FILETIME, HANDLE, HWND, INVALID_HANDLE_VALUE, WAIT_TIMEOUT},
    Security::{GetLengthSid, IsValidSid, SECURITY_MAX_SID_SIZE, TOKEN_USER, TokenUser, TokenSessionId, GetTokenInformation, IsWellKnownSid, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenElevation, TokenIntegrityLevel, WinMediumLabelSid},
    Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    },
    System::{
        LibraryLoader::{GetModuleHandleW, GetProcAddress},
        RestartManager::*,
        Threading::{GetCurrentProcess, GetProcessId, GetProcessTimes, IsProcessCritical, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    },
    UI::WindowsAndMessaging::*,
};
use winrust_common::window_list;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub pid: u32,
    /// Raw creation FILETIME, not rounded to seconds.
    pub born: u64,
}

#[derive(PartialEq, Eq)]
struct Account {
    session: u32,
    sid: Vec<u8>,
}

// TokenUser's SID points into the buffer returned by Windows. Copy its bytes before moving the buffer.
#[repr(C)]
struct UserBuffer {
    user: TOKEN_USER,
    storage: [u8; SECURITY_MAX_SID_SIZE as usize],
}

fn account(process: HANDLE) -> Option<Account> {
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 { return None; }
        let token = OwnedHandle::from_raw_handle(token);
        let (mut session, mut len) = (0u32, 0u32);
        let n = size_of::<u32>() as u32;
        if GetTokenInformation(token.as_raw_handle(), TokenSessionId, (&raw mut session).cast(), n, &mut len) == 0 || len != n {
            return None;
        }
        let mut buf = UserBuffer { user: TOKEN_USER::default(), storage: [0; SECURITY_MAX_SID_SIZE as usize] };
        if GetTokenInformation(token.as_raw_handle(), TokenUser, (&raw mut buf).cast(), size_of::<UserBuffer>() as u32, &mut len) == 0 {
            return None;
        }
        let sid = buf.user.User.Sid;
        if sid.is_null() || IsValidSid(sid) == 0 { return None; }
        let bytes = GetLengthSid(sid);
        if bytes == 0 || bytes > SECURITY_MAX_SID_SIZE { return None; }
        Some(Account { session, sid: std::slice::from_raw_parts(sid.cast::<u8>(), bytes as usize).to_vec() })
    }
}

fn open_identity(pid: u32) -> Option<(Identity, OwnedHandle)> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() { return None; }
        let handle = OwnedHandle::from_raw_handle(h);
        let (mut created, mut exit, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        if GetProcessId(h) != pid || GetProcessTimes(h, &mut created, &mut exit, &mut kernel, &mut user) == 0 {
            return None;
        }
        let born = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        Some((Identity { pid, born }, handle))
    }
}

impl Identity {
    /// Keep a window owner's identity pinned while acting on a Restart Manager result.
    /// No terminate access. A reused PID, another account or another session is ineligible.
    pub fn user_process(self) -> Option<OwnedHandle> {
        let (id, handle) = open_identity(self.pid)?;
        let h = handle.as_raw_handle();
        if self != id || self.born == 0 || account(h)? != account(unsafe { GetCurrentProcess() })? { return None; }
        (unsafe { WaitForSingleObject(h, 0) } == WAIT_TIMEOUT).then_some(handle)
    }

}


#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Owner {
    pub name: String,
    pub id: Identity,
    window: isize,
    host: Identity,
    pub can_close: bool,
}

fn main_window(h: HWND, pid: u32) -> bool {
    let mut current = 0;
    unsafe {
        if GetWindowThreadProcessId(h, &mut current) == 0 || current != pid || IsWindowVisible(h) == 0 { return false; }
        let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
        window_list::app_style(ex) && ex & WS_EX_NOACTIVATE == 0
            && window_list::owner_allows(!GetWindow(h, GW_OWNER).is_null(), ex)
            && window_list::listed(GetWindowTextLengthW(h) > 0, ex, GetWindowLongW(h, GWL_STYLE) as u32)
    }
}

fn title_score(title: &str, file: &Path) -> u8 {
    let title = title.to_lowercase();
    let matched = |name: Option<&std::ffi::OsStr>| name.is_some_and(|n| !n.is_empty() && title.contains(&n.to_string_lossy().to_lowercase()));
    if matched(file.file_name()) { 2 } else { u8::from(matched(file.file_stem())) }
}

fn find_window(id: Identity, file: &Path) -> Option<(isize, Identity)> {
    use winrust_common::proc;
    unsafe extern "system" fn collect(h: HWND, data: isize) -> i32 {
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(h, &mut pid);
            if pid != std::process::id() && main_window(h, pid) {
                (*(data as *mut Vec<(HWND, u32)>)).push((h, pid));
            }
        }
        1
    }
    let mut windows: Vec<(HWND, u32)> = Vec::new();
    unsafe { EnumWindows(Some(collect), (&raw mut windows) as isize); }
    let score = |h| {
        let mut title = [0u16; 512];
        let len = unsafe { GetWindowTextW(h, title.as_mut_ptr(), title.len() as i32) };
        title_score(&String::from_utf16_lossy(&title[..len as usize]), file)
    };
    if let Some(&(hwnd, _)) = windows.iter().rev().filter(|(_, pid)| *pid == id.pid).max_by_key(|(h, _)| score(*h)) {
        return Some((hwnd as isize, id));
    }
    let links = proc::parent_ids();
    let parent = links.get(&id.pid).copied().unwrap_or(0);
    let image = std::path::PathBuf::from(proc::exe_path(id.pid)?.to_lowercase());
    // A worker may own the lock while its parent or a sibling hosts the document.
    // Require the same application directory and a matching document title.
    windows.into_iter().rev().filter_map(|(h, pid)| {
        let related = pid == parent || links.get(&pid).is_some_and(|&p| p == id.pid || (parent != 0 && p == parent));
        if !related { return None; }
        let title = score(h);
        if title == 0 || Path::new(&proc::exe_path(pid)?.to_lowercase()).parent() != image.parent() { return None; }
        let (host, _guard) = open_identity(pid)?;
        if (pid == parent && host.born > id.born) || !ordinary(&host.user_process()?) { return None; }
        Some(((title, pid == parent), (h as isize, host)))
    }).max_by_key(|v| v.0).map(|v| v.1)
}

fn ordinary(process: &OwnedHandle) -> bool {
    unsafe {
        let h = process.as_raw_handle();
        let mut critical = 0;
        let mut token = ptr::null_mut();
        if IsProcessCritical(h, &mut critical) == 0 || critical != 0 || OpenProcessToken(h, TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let token = OwnedHandle::from_raw_handle(token);
        let (mut elevated, mut used) = (0u32, 0u32);
        let mut label = [0usize; 32];
        GetTokenInformation(token.as_raw_handle(), TokenElevation, (&raw mut elevated).cast(), 4, &mut used) != 0 && elevated == 0
            && GetTokenInformation(token.as_raw_handle(), TokenIntegrityLevel, label.as_mut_ptr().cast(), size_of_val(&label) as u32, &mut used) != 0
            && IsWellKnownSid((*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid, WinMediumLabelSid) != 0
    }
}

fn can_target(pid: u32, kind: RM_APP_TYPE) -> bool {
    pid != 0 && pid != std::process::id() && (kind == RmMainWindow || kind == RmOtherWindow)
}

/// Formats a readable process display name combining friendly `app_name` and `exe_name` without duplication.
fn format_process_name(app_name: &str, exe_name: Option<&str>, pid: u32) -> String {
    let app = app_name.trim();
    let exe = exe_name.map(str::trim).filter(|s| !s.is_empty());
    match (app.is_empty(), exe) {
        (true, Some(e)) => e.to_string(),
        (true, None) => format!("PID {pid}"),
        (false, Some(e)) => {
            let app_lo = app.to_lowercase();
            let exe_lo = e.to_lowercase();
            let stem_lo = Path::new(e)
                .file_stem()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if app_lo == exe_lo || app_lo.contains(&exe_lo) || (!stem_lo.is_empty() && app_lo == stem_lo) {
                if app_lo == stem_lo { e.to_string() } else { app.to_string() }
            } else {
                format!("{app} ({e})")
            }
        }
        (false, None) => app.to_string(),
    }
}

fn exe_basename(pid: u32) -> Option<String> {
    let full = winrust_common::proc::exe_path(pid)?;
    Path::new(&full)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
}

impl Owner {
    #[cfg(test)]
    pub(crate) fn sample() -> Self {
        let id = Identity { pid: 0, born: 0 };
        Self { name: String::from("Editor"), id, window: 1, host: id, can_close: true }
    }

    fn from_info(info: &RM_PROCESS_INFO, file: &Path) -> Self {
        let ticks = info.Process.ProcessStartTime;
        let id = Identity {
            pid: info.Process.dwProcessId,
            born: (u64::from(ticks.dwHighDateTime) << 32) | u64::from(ticks.dwLowDateTime),
        };
        let raw_name = String::from_utf16_lossy(info.strAppName.split(|&v| v == 0).next().unwrap_or_default());
        let name = format_process_name(&raw_name, exe_basename(id.pid).as_deref(), id.pid);
        let mut result = Self { name, id, window: 0, host: id, can_close: false };
        if id.pid == std::process::id() || ![RmMainWindow, RmOtherWindow, RmUnknownApp].contains(&info.ApplicationType) { return result; }
        if let Some(process) = id.user_process() {
            if let Some((window, host)) = find_window(id, file) {
                result.window = window;
                result.host = host;
                result.can_close = host == id && can_target(id.pid, info.ApplicationType) && ordinary(&process);
            }
        }
        result
    }

    /// Builds an `Owner` for a PID discovered via `NtQueryInformationFile(FileProcessIdsUsingFileInformation)`
    /// (for example, a terminal/app holding a folder's CWD handle or a process Restart Manager didn't report).
    fn from_pid(pid: u32, file: &Path) -> Self {
        let exe = exe_basename(pid);
        let (id, process_opt) = match open_identity(pid) {
            Some((id, _)) => (id, id.user_process()),
            None => (Identity { pid, born: 0 }, None),
        };
        let mut window_title = String::new();
        let mut window = 0isize;
        let mut host = id;
        let mut can_close = false;
        if pid != std::process::id() && let Some(process) = process_opt {
            if let Some((w, h)) = find_window(id, file) {
                window = w;
                host = h;
                can_close = h == id && ordinary(&process);
                let mut buf = [0u16; 128];
                let len = unsafe { GetWindowTextW(w as HWND, buf.as_mut_ptr(), buf.len() as i32) };
                if len > 0 {
                    let t = String::from_utf16_lossy(&buf[..len as usize]);
                    // Keep short app titles cleanly; long document titles still have exe name appended.
                    if t.chars().count() <= 40 {
                        window_title = t;
                    }
                }
            }
        }
        let name = format_process_name(&window_title, exe.as_deref(), pid);
        Self { name, id, window, host, can_close }
    }

    pub fn has_window(&self) -> bool { self.window != 0 }

    pub fn switch_to(&self) -> bool {
        let Some(_process) = self.id.user_process() else { return false };
        let h = self.window as HWND;
        let Some(_host) = self.host.user_process() else { return false };
        if !main_window(h, self.host.pid) { return false; }
        unsafe {
            if IsIconic(h) != 0 { ShowWindowAsync(h, SW_RESTORE); }
            SetForegroundWindow(h) != 0
        }
    }

    /// Called only after the second click. Never retarget a replacement window.
    pub fn request_close(&self) -> bool {
        if !self.can_close || self.id != self.host || self.id.pid == std::process::id() { return false; }
        let Some(process) = self.id.user_process() else { return false };
        let h = self.window as HWND;
        ordinary(&process) && main_window(h, self.id.pid) && unsafe { PostMessageW(h, WM_CLOSE, 0, 0) != 0 }
    }
}

#[repr(C)]
struct IoStatusBlock {
    status_or_pointer: usize,
    information: usize,
}

type NtQueryInformationFileFn = unsafe extern "system" fn(
    file_handle: HANDLE,
    io_status_block: *mut IoStatusBlock,
    file_information: *mut c_void,
    length: u32,
    file_information_class: u32,
) -> i32;

fn nt_query_info_file() -> Option<NtQueryInformationFileFn> {
    static FN: OnceLock<Option<NtQueryInformationFileFn>> = OnceLock::new();
    *FN.get_or_init(|| unsafe {
        let ntdll: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
        let h = GetModuleHandleW(ntdll.as_ptr());
        if h.is_null() { return None; }
        let proc = GetProcAddress(h, c"NtQueryInformationFile".as_ptr().cast())?;
        Some(std::mem::transmute::<_, NtQueryInformationFileFn>(proc))
    })
}

/// Queries the Windows kernel (`NtQueryInformationFile` / `FileProcessIdsUsingFileInformation = 47`)
/// for every process ID currently holding an open handle to `path` (works for BOTH files AND directories/CWDs,
/// with zero admin privileges and <1ms overhead).
fn pids_using_path_raw(path: &Path) -> Vec<u32> {
    const FILE_PROCESS_IDS_USING_FILE_INFORMATION: u32 = 47;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;
    let Some(nt_query) = nt_query_info_file() else { return Vec::new() };
    let wide = crate::jobs::long_path(path);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Vec::new();
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    // FILE_PROCESS_IDS_USING_FILE_INFORMATION layout:
    //   ULONG NumberOfProcessIdsInList (4 bytes + 4-byte align pad on x64 -> 1 usize)
    //   ULONG_PTR ProcessIdList[count] (starts at buf[1])
    let mut words = 64usize;
    for _ in 0..8 {
        let mut buf = vec![0usize; words];
        let mut iosb = IoStatusBlock { status_or_pointer: 0, information: 0 };
        let status = unsafe {
            nt_query(
                handle.as_raw_handle(),
                &mut iosb,
                buf.as_mut_ptr().cast(),
                (buf.len() * size_of::<usize>()) as u32,
                FILE_PROCESS_IDS_USING_FILE_INFORMATION,
            )
        };
        if status >= 0 {
            let count = unsafe { *(buf.as_ptr() as *const u32) } as usize;
            let avail = buf.len().saturating_sub(1);
            let n = count.min(avail);
            return buf[1..1 + n]
                .iter()
                .filter_map(|&pid| u32::try_from(pid).ok().filter(|&p| p != 0))
                .collect();
        }
        if status == STATUS_INFO_LENGTH_MISMATCH && words < 16_384 {
            words *= 2;
            continue;
        }
        break;
    }
    Vec::new()
}

// Collect both files (for Restart Manager + NtQuery) and directories (for NtQuery CWD/handle checks).
// Never follow junctions/symlinks, and stop promptly at `deadline`.
fn collect_resources(path: &Path, dirs: &mut Vec<PathBuf>, files: &mut Vec<(PathBuf, Vec<u16>)>, deadline: Instant) {
    let Ok(meta) = fs::symlink_metadata(path) else { return };
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 { return; }
    if meta.is_dir() {
        if dirs.len() < 256 {
            dirs.push(path.to_path_buf());
        }
        let Ok(entries) = fs::read_dir(path) else { return };
        for entry in entries.flatten() {
            if files.len() + dirs.len() >= 512 || Instant::now() >= deadline { break; }
            collect_resources(&entry.path(), dirs, files, deadline);
        }
    } else {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        files.push((path.to_path_buf(), wide));
    }
}

struct Session(u32);
impl Drop for Session {
    fn drop(&mut self) { unsafe { RmEndSession(self.0); } }
}

fn query_rm(files: &[(PathBuf, Vec<u16>)], root: &Path, deadline: Instant) -> Vec<Owner> {
    if files.is_empty() || Instant::now() >= deadline { return Vec::new(); }
    let paths: Vec<_> = files.iter().map(|(_, w)| w.as_ptr()).collect();
    let mut key = [0; CCH_RM_SESSION_KEY as usize + 1];
    let mut handle = 0;
    unsafe {
        if RmStartSession(&mut handle, 0, key.as_mut_ptr()) != ERROR_SUCCESS { return Vec::new(); }
        let _session = Session(handle);
        if Instant::now() >= deadline || RmRegisterResources(handle, paths.len() as u32, paths.as_ptr(), 0, ptr::null(), 0, ptr::null()) != ERROR_SUCCESS {
            return Vec::new();
        }
        let mut infos = vec![RM_PROCESS_INFO::default(); 8];
        while Instant::now() < deadline {
            let (mut needed, mut count, mut reasons) = (0, infos.len() as u32, 0);
            match RmGetList(handle, &mut needed, &mut count, infos.as_mut_ptr(), &mut reasons) {
                ERROR_MORE_DATA if needed as usize > infos.len() => infos.resize(needed as usize, RM_PROCESS_INFO::default()),
                ERROR_SUCCESS => {
                    infos.truncate(count as usize);
                    infos.sort_by_key(|info| info.Process.dwProcessId);
                    infos.dedup_by_key(|info| info.Process.dwProcessId);
                    return infos.iter().take_while(|_| Instant::now() < deadline).map(|i| Owner::from_info(i, root)).collect();
                }
                _ => break,
            }
        }
    }
    Vec::new()
}

fn query(path: &Path, deadline: Instant) -> Vec<Owner> {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    collect_resources(path, &mut dirs, &mut files, deadline);
    if dirs.is_empty() && files.is_empty() || Instant::now() >= deadline { return Vec::new(); }

    let self_pid = std::process::id();
    let mut owners = query_rm(&files, path, deadline);
    let mut seen: HashSet<u32> = owners.iter().map(|o| o.id.pid).collect();

    // Supplement Restart Manager with kernel handle inspection so directory/CWD locks (PowerShell, cmd,
    // terminals, IDEs, watchers) and handles RM omits are also identified by exact process name + PID.
    let mut kernel_pids: Vec<u32> = Vec::new();
    for dir in &dirs {
        if Instant::now() >= deadline { break; }
        kernel_pids.extend(pids_using_path_raw(dir));
    }
    for (file, _) in &files {
        if Instant::now() >= deadline { break; }
        kernel_pids.extend(pids_using_path_raw(file));
    }
    kernel_pids.sort_unstable();
    kernel_pids.dedup();
    for pid in kernel_pids {
        if Instant::now() >= deadline { break; }
        if pid == 0 || pid == self_pid || !seen.insert(pid) { continue; }
        owners.push(Owner::from_pid(pid, path));
    }
    owners.sort_by_key(|o| o.id.pid);
    owners.dedup_by_key(|o| o.id.pid);
    owners
}

/// Synchronous bounded lookup for worker threads (never call on the UI thread).
pub(super) fn query_quick(path: &Path, timeout: Duration) -> Vec<Owner> {
    query(path, Instant::now() + timeout)
}

pub(super) fn lookup(path: &Path, deadline: Instant) -> mpsc::Receiver<Vec<Owner>> {
    // A system call itself cannot be interrupted. Drop late answers and never stack blocked sessions.
    static ACTIVE: Mutex<()> = Mutex::new(());
    let (tx, rx) = mpsc::channel();
    let path = path.to_owned();
    let _ = std::thread::Builder::new().spawn(move || {
        let Ok(_busy) = ACTIVE.try_lock() else { return };
        let owners = query(&path, deadline);
        if Instant::now() < deadline { let _ = tx.send(owners); }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_title_ranks_full_name_before_stem_and_unrelated_tabs() {
        let p = Path::new(r"D:\工作簿1.xlsx");
        assert_eq!(title_score("工作簿1.XLSX - Editor", p), 2);
        assert_eq!(title_score("工作簿1 - Editor", p), 1);
        assert_eq!(title_score("其他工作表", p), 0);
    }
    #[test]
    fn never_target_self_services_or_the_system_shell() {
        let other = std::process::id() + 1;
        assert!(can_target(other, RmMainWindow));
        assert!(!can_target(std::process::id(), RmMainWindow));
        for kind in [RmService, RmCritical, RmExplorer, RmUnknownApp, RmConsole] {
            assert!(!can_target(other, kind));
        }
    }

    #[test]
    fn format_process_name_includes_exe_without_duplication() {
        assert_eq!(format_process_name("Visual Studio Code", Some("Code.exe"), 100), "Visual Studio Code (Code.exe)");
        assert_eq!(format_process_name("FL64", Some("FL64.exe"), 100), "FL64.exe");
        assert_eq!(format_process_name("FL64.exe", Some("FL64.exe"), 100), "FL64.exe");
        assert_eq!(format_process_name("", Some("pwsh.exe"), 100), "pwsh.exe");
        assert_eq!(format_process_name("", None, 4242), "PID 4242");
    }

    #[test]
    fn nt_query_detects_open_file_and_directory_handles() {
        let dir = std::env::temp_dir().join(format!("rx-inuse-ntq-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("held.bin");
        let _open_file = fs::OpenOptions::new().create(true).truncate(true).write(true).open(&file).unwrap();
        let pid = std::process::id();

        let file_pids = pids_using_path_raw(&file);
        assert!(file_pids.contains(&pid), "NtQueryInformationFile must detect open file handle: {file_pids:?}");

        // Hold an open directory handle (identical to a process CWD or directory watcher)
        let wide_dir = crate::jobs::long_path(&dir);
        let dir_handle = unsafe {
            CreateFileW(
                wide_dir.as_ptr(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                ptr::null_mut(),
            )
        };
        assert_ne!(dir_handle, INVALID_HANDLE_VALUE);
        let _dir_guard = unsafe { OwnedHandle::from_raw_handle(dir_handle) };
        let dir_pids = pids_using_path_raw(&dir);
        assert!(dir_pids.contains(&pid), "NtQueryInformationFile must detect open directory handle: {dir_pids:?}");

        drop(_open_file);
        drop(_dir_guard);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_creation_time_even_if_the_pid_and_user_still_match() {
        let (id, _handle) = open_identity(std::process::id()).unwrap();
        assert!(id.user_process().is_some());
        assert!(Identity { born: id.born + 1, ..id }.user_process().is_none());
    }
}
