//! The taskbar Jump List of rust-explorer: the folders pinned to Quick access, in the same order (#3238). Windows keeps the
//! list with the exe's own app id, so none is set here; topbar shows the same list (its `jump.rs` reads the file).
use crate::pins;
use std::path::{Path, PathBuf};
use windows::{
    Win32::{
        Foundation::{HWND as WinHwnd, PROPERTYKEY},
        System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize, StructuredStorage::PROPVARIANT},
        UI::Shell::{Common::{IObjectArray, IObjectCollection}, DestinationList, EnumerableObjectCollection, ICustomDestinationList, IShellLinkW, PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow}, SHGSI_ICONLOCATION, SHGetStockIconInfo, SHSTOCKICONINFO, SIID_FOLDER, SIID_SERVERSHARE, SetCurrentProcessExplicitAppUserModelID, ShellLink},
    },
    core::{BSTR, GUID, HSTRING, Interface, PCWSTR, Result},
};
use winrust_common::launch::quoted_arg;

pub(crate) const APP_ID: &str = "WinRust.RustExplorer";
const FMTID_APP_USER_MODEL: GUID = GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3);
const PKEY_AUMID_RELAUNCH_COMMAND: PROPERTYKEY = PROPERTYKEY { fmtid: FMTID_APP_USER_MODEL, pid: 2 };
const PKEY_AUMID_RELAUNCH_ICON: PROPERTYKEY = PROPERTYKEY { fmtid: FMTID_APP_USER_MODEL, pid: 3 };
const PKEY_AUMID_RELAUNCH_DISPLAY_NAME: PROPERTYKEY = PROPERTYKEY { fmtid: FMTID_APP_USER_MODEL, pid: 4 };
const PKEY_AUMID_ID: PROPERTYKEY = PROPERTYKEY { fmtid: FMTID_APP_USER_MODEL, pid: 5 };
const TITLE: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9), pid: 2 };
const LONGEST_TIP: usize = 259; // MAX_PATH without its zero
const STARTUP_REFRESH_DELAY: std::time::Duration = std::time::Duration::from_millis(1500);
const DEFAULTS_SENTINEL: &str = "<defaults>";

/// Registers the process AppUserModelID so taskbar grouping, Jump List, and middle-click relaunch share one identity.
pub(crate) fn init_app_id() {
    unsafe { let _ = SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(APP_ID)); }
}

/// Builds the taskbar relaunch command line that always opens a fresh Explorer window (`"<exe>" --new-window`).
fn relaunch_command(exe: &Path) -> String {
    format!("{} --new-window", quoted_arg(&exe.to_string_lossy()))
}

/// Sets per-window AppUserModel relaunch metadata so Windows taskbar middle-click / Shift+click spawns a new window.
pub(crate) fn apply_taskbar_relaunch(hwnd: windows_sys::Win32::Foundation::HWND) {
    let Ok(exe) = std::env::current_exe() else { return };
    unsafe {
        let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(WinHwnd(hwnd as _)) else { return };
        let cmd = relaunch_command(&exe);
        let icon = format!("{},0", exe.to_string_lossy());
        let _ = store.SetValue(&PKEY_AUMID_ID, &PROPVARIANT::from(APP_ID));
        let _ = store.SetValue(&PKEY_AUMID_RELAUNCH_COMMAND, &PROPVARIANT::from(cmd.as_str()));
        let _ = store.SetValue(&PKEY_AUMID_RELAUNCH_DISPLAY_NAME, &PROPVARIANT::from("Rust Explorer"));
        let _ = store.SetValue(&PKEY_AUMID_RELAUNCH_ICON, &PROPVARIANT::from(icon.as_str()));
        let _ = store.Commit();
    }
}

/// Clears the per-window property store before `WM_DESTROY` as required by `SHGetPropertyStoreForWindow`.
pub(crate) fn clear_taskbar_relaunch(hwnd: windows_sys::Win32::Foundation::HWND) {
    unsafe {
        let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(WinHwnd(hwnd as _)) else { return };
        let empty = PROPVARIANT::default();
        for key in [PKEY_AUMID_ID, PKEY_AUMID_RELAUNCH_COMMAND, PKEY_AUMID_RELAUNCH_DISPLAY_NAME, PKEY_AUMID_RELAUNCH_ICON] {
            let _ = store.SetValue(&key, &empty);
        }
        let _ = store.Commit();
    }
}

#[derive(Debug, PartialEq)]
struct Item { title: String, path: String, args: String }

/// The entries for `pins`, without those whose arguments are in `removed`: Windows refuses the whole category if an entry
/// the user has just taken off the list comes back at once.
fn items(pins: &[PathBuf], title: impl Fn(&Path) -> String, removed: &[String]) -> Vec<Item> {
    pins.iter().map(|p| {
        let path = p.to_string_lossy().into_owned();
        Item { title: title(p), args: quoted_arg(&path), path }
    }).filter(|it| !removed.iter().any(|r| r.to_lowercase() == it.args.to_lowercase())).collect()
}

fn stamp_file() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("APPDATA"))
        .map(|base| PathBuf::from(base).join(r"WinRust\jumplist-stamp.txt"))
}

fn format_stamp(exe: &Path, heading: &str, pins_raw: Option<&str>) -> String {
    let body = pins_raw.unwrap_or(DEFAULTS_SENTINEL);
    format!("v1\n{}\n{}\n{}", exe.to_string_lossy().to_ascii_lowercase(), heading, body)
}

fn read_pins_raw(pins_path: Option<&Path>) -> Option<String> {
    pins_path.and_then(|p| std::fs::read_to_string(p).ok())
}

fn startup_needs_refresh(stamp_path: &Path, exe: &Path, heading: &str, pins_path: Option<&Path>) -> bool {
    let desired = format_stamp(exe, heading, read_pins_raw(pins_path).as_deref());
    std::fs::read_to_string(stamp_path).ok().as_deref() != Some(desired.as_str())
}

fn save_stamp(stamp_path: &Path, stamp: &str) {
    if let Some(parent) = stamp_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = stamp_path.with_extension(format!("{}.tmp", std::process::id()));
    if std::fs::write(&tmp, stamp.as_bytes()).is_ok() {
        if std::fs::rename(&tmp, stamp_path).is_err() {
            let _ = std::fs::write(stamp_path, stamp.as_bytes());
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::write(stamp_path, stamp.as_bytes());
    }
}

/// Writes the list again, on a thread of its own. A failure only leaves the taskbar menu without the folders.
pub(crate) fn refresh() {
    let _ = std::thread::Builder::new().spawn(|| unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let _ = write();
        if com { CoUninitialize(); }
    });
}

/// Refreshes the taskbar Jump List on startup only when the exe path, heading locale, or Quick access pins
/// actually changed since the last committed Jump List, waiting briefly so `ICustomDestinationList::CommitList`
/// never contends with `explorer.exe` while the taskbar is launching and activating our window.
pub(crate) fn refresh_on_startup() {
    let _ = std::thread::Builder::new().name("jumplist-startup".into()).spawn(|| {
        let Ok(exe) = std::env::current_exe() else { return };
        let pins_path = pins::file_path();
        if let Some(stamp_path) = stamp_file()
            && !startup_needs_refresh(&stamp_path, &exe, pins::heading(), pins_path.as_deref())
        {
            return;
        }
        std::thread::sleep(STARTUP_REFRESH_DELAY);
        unsafe {
            let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
            let _ = write();
            if com { CoUninitialize(); }
        }
    });
}

unsafe fn write() -> Result<()> { unsafe {
    let exe = std::env::current_exe()?;
    // The pins are read inside the lock: of two writers the later one then always has the newest list.
    let _guard = pins::EditLock::named(r"Local\WinRust.RustExplorer.JumpList")?;
    let pins_path = pins::file_path();
    let stamp = format_stamp(&exe, pins::heading(), read_pins_raw(pins_path.as_deref()).as_deref());
    let folders = pins::known_folders();
    let pins = pins::load(&folders);
    let list: ICustomDestinationList = CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER)?;
    list.SetAppID(&HSTRING::from(APP_ID))?;
    let mut slots = 0;
    let removed: IObjectArray = list.BeginList(&mut slots)?;
    let removed: Vec<String> = (0..removed.GetCount()?).filter_map(|i| removed.GetAt::<IShellLinkW>(i).ok()).map(|l| arguments(&l)).collect();
    let links: IObjectCollection = CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)?;
    for it in items(&pins, |p| pins::title(p, &folders), &removed) { links.AddObject(&link(&exe, &it)?)?; }
    // Refused when recent items are switched off in Windows. Committed even so, and without pins: no old list may stay.
    if links.GetCount()? > 0 { let _ = list.AppendCategory(&HSTRING::from(pins::heading()), &links); }
    list.CommitList()?;
    if let Some(stamp_path) = stamp_file() {
        save_stamp(&stamp_path, &stamp);
    }
    Ok(())
} }

unsafe fn link(exe: &Path, it: &Item) -> Result<IShellLinkW> { unsafe {
    let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
    link.SetPath(&HSTRING::from(exe))?;
    link.SetArguments(&HSTRING::from(&it.args))?;
    if it.path.encode_utf16().count() <= LONGEST_TIP { link.SetDescription(&HSTRING::from(&it.path))?; }
    // the stock icons: a folder's own one would have to be asked from a disk that may not answer
    let mut icon = SHSTOCKICONINFO { cbSize: size_of::<SHSTOCKICONINFO>() as u32, ..Default::default() };
    if SHGetStockIconInfo(if it.path.starts_with(r"\\") { SIID_SERVERSHARE } else { SIID_FOLDER }, SHGSI_ICONLOCATION, &mut icon).is_ok() {
        link.SetIconLocation(PCWSTR(icon.szPath.as_ptr()), icon.iIcon)?;
    }
    let store: IPropertyStore = link.cast()?;
    store.SetValue(&TITLE, &PROPVARIANT::from(BSTR::from(&it.title)))?;
    store.Commit()?;
    Ok(link)
} }

unsafe fn arguments(link: &IShellLinkW) -> String {
    let mut args = vec![0u16; 32768];
    let _ = unsafe { link.GetArguments(&mut args) };
    String::from_utf16_lossy(&args[..args.iter().position(|&c| c == 0).unwrap_or(args.len())])
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::{System::Com::{IPersistStream, STREAM_SEEK_SET, StructuredStorage::PropVariantToBSTR}, UI::Shell::SHCreateMemStream};

    fn paths(p: &[&str]) -> Vec<PathBuf> { p.iter().map(PathBuf::from).collect() }

    #[test]
    fn the_pins_keep_their_order_without_the_removed_ones() {
        let pins = paths(&[r"D:\Мои файлы", r"C:\", r"\\server\share\", r"E:\a"]);
        let args = |removed: &[String]| items(&pins, |_| String::new(), removed).into_iter().map(|i| i.args).collect::<Vec<_>>();
        assert_eq!(args(&[]), [r#""D:\Мои файлы""#, r#""C:\\""#, r#""\\server\share\\""#, r#""E:\a""#]);
        assert_eq!(args(&[r#""d:\мои ФАЙЛЫ""#.into(), r#""C:\\""#.into(), "other".into()]), [r#""\\server\share\\""#, r#""E:\a""#]);
        assert!(items(&[], |_| String::new(), &[]).is_empty());
    }

    /// Each entry's arguments, split as Windows does it, open the pinned folder.
    #[test]
    fn an_entry_opens_its_folder() {
        use windows::Win32::{Foundation::{HLOCAL, LocalFree}, UI::Shell::CommandLineToArgvW};
        for pin in paths(&[r"C:\", r"D:\Мои файлы\a, b", r"\\server", r"\\server\share\"]) {
            let line = HSTRING::from(format!("x.exe {}", items(std::slice::from_ref(&pin), |_| String::new(), &[])[0].args));
            let args: Vec<String> = unsafe {
                let mut n = 0;
                let v = CommandLineToArgvW(&line, &mut n);
                let args = (1..n as usize).map(|i| (*v.add(i)).to_string().unwrap()).collect();
                LocalFree(Some(HLOCAL(v as _)));
                args
            };
            assert_eq!(args, [pin.to_str().unwrap()]);
            assert!(pins::same_path(&pins::normalize(&crate::startup::parse_start_target(args.into_iter()).0).unwrap(), &pins::normalize(&pin).unwrap()));
        }
    }

    /// The link as Windows saves it in the list's file, read back the way topbar's `jump.rs` does.
    #[test]
    fn a_saved_entry_reads_back() {
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            let exe = std::env::current_exe().unwrap();
            let it = items(&paths(&[r"C:\"]), |_| "Диск".into(), &[]).remove(0);
            let stream = SHCreateMemStream(None).unwrap();
            link(&exe, &it).unwrap().cast::<IPersistStream>().unwrap().Save(&stream, true).unwrap();
            stream.Seek(0, STREAM_SEEK_SET, None).unwrap();
            let read: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            read.cast::<IPersistStream>().unwrap().Load(&stream).unwrap();
            let title = read.cast::<IPropertyStore>().unwrap().GetValue(&TITLE).unwrap();
            assert_eq!(PropVariantToBSTR(&title).unwrap().to_string(), "Диск");
            assert_eq!(arguments(&read), r#""C:\\""#);
            let (mut path, mut icon, mut index) = ([0u16; 1024], [0u16; 1024], 0);
            read.GetPath(&mut path, std::ptr::null_mut(), 0).unwrap();
            read.GetIconLocation(&mut icon, &mut index).unwrap();
            let text = |b: &[u16]| String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap()]).to_lowercase();
            assert_eq!(text(&path), exe.to_string_lossy().to_lowercase());
            assert!(text(&icon).ends_with(".dll"));
        }
    }

    #[test]
    fn taskbar_relaunch_properties_round_trip_on_window() {
        use windows_sys::Win32::{System::LibraryLoader::GetModuleHandleW, UI::WindowsAndMessaging::*};
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            let inst = GetModuleHandleW(std::ptr::null());
            let cls = crate::w("RxTaskbarRelaunchTest");
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(DefWindowProcW), hInstance: inst, lpszClassName: cls.as_ptr(), ..std::mem::zeroed() });
            let h = CreateWindowExW(0, cls.as_ptr(), crate::w("Rust Explorer").as_ptr(), WS_OVERLAPPEDWINDOW, 0, 0, 300, 200, std::ptr::null_mut(), std::ptr::null_mut(), inst, std::ptr::null());
            assert!(!h.is_null());
            apply_taskbar_relaunch(h);
            let store = SHGetPropertyStoreForWindow::<IPropertyStore>(WinHwnd(h as _)).unwrap();
            let read_str = |key: &PROPERTYKEY| {
                let v = store.GetValue(key).unwrap();
                PropVariantToBSTR(&v).unwrap().to_string()
            };
            assert_eq!(read_str(&PKEY_AUMID_ID), APP_ID);
            assert!(read_str(&PKEY_AUMID_RELAUNCH_COMMAND).ends_with(" --new-window"));
            assert_eq!(read_str(&PKEY_AUMID_RELAUNCH_DISPLAY_NAME), "Rust Explorer");
            assert!(read_str(&PKEY_AUMID_RELAUNCH_ICON).ends_with(",0"));
            clear_taskbar_relaunch(h);
            assert!(store.GetValue(&PKEY_AUMID_RELAUNCH_COMMAND).unwrap().is_empty());
            DestroyWindow(h);
        }
    }

    #[test]
    fn startup_refresh_is_skipped_only_when_exe_heading_and_pins_match() {
        let dir = std::env::temp_dir().join(format!("rx-jumplist-stamp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stamp_path = dir.join("jumplist-stamp.txt");
        let pins_path = dir.join("pins.txt");
        let exe = Path::new(r"C:\Apps\rust-explorer.exe");
        let exe_upper = Path::new(r"C:\APPS\RUST-EXPLORER.EXE");

        // Missing stamp always requests refresh.
        assert!(startup_needs_refresh(&stamp_path, exe, "Quick access", Some(&pins_path)));

        // Save stamp for default (missing pins file).
        save_stamp(&stamp_path, &format_stamp(exe, "Quick access", None));
        assert!(!startup_needs_refresh(&stamp_path, exe_upper, "Quick access", Some(&pins_path)));
        assert!(startup_needs_refresh(&stamp_path, Path::new(r"D:\Other\rs-files.exe"), "Quick access", Some(&pins_path)));
        assert!(startup_needs_refresh(&stamp_path, exe, "クイック アクセス", Some(&pins_path)));

        // Creating or modifying pins invalidates the stamp until saved again.
        std::fs::write(&pins_path, "# WinRust Quick access v1\nC:\\Users\n").unwrap();
        assert!(startup_needs_refresh(&stamp_path, exe, "Quick access", Some(&pins_path)));
        let raw = read_pins_raw(Some(&pins_path));
        save_stamp(&stamp_path, &format_stamp(exe, "Quick access", raw.as_deref()));
        assert!(!startup_needs_refresh(&stamp_path, exe, "Quick access", Some(&pins_path)));

        std::fs::write(&pins_path, "# WinRust Quick access v1\nC:\\Users\nD:\\Work\n").unwrap();
        assert!(startup_needs_refresh(&stamp_path, exe, "Quick access", Some(&pins_path)));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
