//! Native Win32 COM shortcut (`.lnk`) creator and reader (`IShellLinkW` + `IPersistFile`).
//! Replaces spawning hidden `powershell.exe -Command WScript.Shell` child processes.
use std::{
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::RPC_E_CHANGED_MODE,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize, IPersistFile, STGM_READ,
        },
        UI::Shell::{IShellLinkW, ShellLink},
    },
    core::{HSTRING, Interface, PCWSTR},
};

struct ComGuard(bool);

impl ComGuard {
    fn enter() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self(false))
        } else {
            Err(hr.message())
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn wide_path(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain([0]).collect()
}

/// Creates a `.lnk` shortcut at `lnk` pointing to `target` with optional `args`, using native COM (no PowerShell).
pub(crate) fn create_shortcut(lnk: &Path, target: &Path, args: &str) -> Result<(), String> {
    if let Some(parent) = lnk.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _com = ComGuard::enter()?;
    let target_w = wide_path(target);
    let work_w = target.parent().map(wide_path);
    let lnk_w = wide_path(lnk);
    unsafe {
        let link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(|e| e.message())?;
        link.SetPath(PCWSTR(target_w.as_ptr()))
            .map_err(|e| e.message())?;
        if let Some(dir) = work_w.as_ref() {
            let _ = link.SetWorkingDirectory(PCWSTR(dir.as_ptr()));
        }
        if !args.is_empty() {
            link.SetArguments(&HSTRING::from(args))
                .map_err(|e| e.message())?;
        }
        link.cast::<IPersistFile>()
            .map_err(|e| e.message())?
            .Save(PCWSTR(lnk_w.as_ptr()), true)
            .map_err(|e| e.message())?;
    }
    Ok(())
}

/// Reads the target path stored inside a `.lnk` file using native COM (no PowerShell).
pub(crate) fn read_shortcut_target(lnk: &Path) -> Option<PathBuf> {
    let _com = ComGuard::enter().ok()?;
    let lnk_w = wide_path(lnk);
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        link.cast::<IPersistFile>()
            .ok()?
            .Load(PCWSTR(lnk_w.as_ptr()), STGM_READ)
            .ok()?;
        let mut buf = [0u16; 1024];
        link.GetPath(&mut buf, std::ptr::null_mut(), 0).ok()?;
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        (n > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..n])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_create_and_read_round_trips() {
        let dir = std::env::temp_dir().join(format!("winrust-lnk-com-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("app.exe");
        std::fs::write(&target, b"").unwrap();
        let lnk = dir.join("WinRust Test.lnk");

        create_shortcut(&lnk, &target, "--updater").expect("creates .lnk via COM");
        assert!(lnk.is_file());
        let got = read_shortcut_target(&lnk).expect("reads .lnk target via COM");
        let got_canon = std::fs::canonicalize(&got).unwrap_or(got);
        let target_canon = std::fs::canonicalize(&target).unwrap_or(target);
        assert!(
            got_canon.to_string_lossy().eq_ignore_ascii_case(&target_canon.to_string_lossy()),
            "got {} expected {}",
            got_canon.display(),
            target_canon.display()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
