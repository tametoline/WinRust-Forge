//! Optional default file manager registration for standalone `rust-explorer-app` (`rs-files.exe`).
//! Registers per-user `HKCU\Software\Classes\{Directory,Folder,Drive}\shell\open\command` while keeping the stock
//! Windows taskbar and Explorer shell completely intact. Existing bindings are exported once under admin-only
//! `%ProgramFiles%\winrust-files\` and restored cleanly on toggle-off or uninstall.
use super::*;
use crate::install::explorer::{folder_backup, folder_bindings};
use std::sync::atomic::AtomicBool;

const DF_STATE: &str = r"HKLM\SOFTWARE\plugin-launcher\rust-explorer-app";
const DF_USER_SID: &str = "UserSid";
const DF_ENABLED: &str = "DefaultFiler";

/// Pending GUI preference before `rust-explorer-app` is installed (or live state once installed).
static WANT_DEFAULT_FILER: AtomicBool = AtomicBool::new(false);
static WANT_INIT: AtomicBool = AtomicBool::new(false);
/// Cached live registry state (`default_filer_active()`) so `WM_PAINT` never hits the registry.
static ACTIVE_DEFAULT_FILER: AtomicBool = AtomicBool::new(false);

fn bak_path(i: usize) -> PathBuf {
    files_dir().join(format!("default-folders-{i}.reg"))
}

fn files_exe_path() -> PathBuf {
    files_dir().join(FILES_EXE)
}

fn export_sids() -> Vec<String> {
    RX_FOLDERS
        .iter()
        .enumerate()
        .filter_map(|(i, k)| {
            let bytes = fs::read(bak_path(i)).ok()?;
            let verb = k.strip_prefix("HKCU\\")?;
            folder_backup::export_sid(&bytes, verb)
        })
        .collect()
}

fn notify_assoc_changed() {
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHChangeNotify(event_id: i32, flags: u32, item1: *const core::ffi::c_void, item2: *const core::ffi::c_void);
    }
    const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
    const SHCNF_IDLIST: u32 = 0x0000;
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, std::ptr::null(), std::ptr::null()) };
}

fn active_sid_for_check() -> Option<String> {
    if let Some(s) = winrust_common::reg::get_text(DF_STATE, DF_USER_SID).filter(|s| winrust_common::reg::valid_sid(s)) {
        return Some(s);
    }
    if let Some(s) = init().ok().map(|s| s.sid.clone()).filter(|s| winrust_common::reg::valid_sid(s)) {
        return Some(s);
    }
    None
}

/// True when all three HKCU folder/drive `open` verbs currently point to `rs-files.exe`.
pub(crate) fn default_filer_active() -> bool {
    let exe = files_exe_path();
    let Some(sid) = active_sid_for_check() else { return false };
    RX_FOLDERS
        .iter()
        .all(|verb| folder_bindings::verb_uses_executable(&sid, verb, &exe).unwrap_or(false))
}

/// True when any leftover HKCU binding, backup export, or state key for `rust-explorer-app` default-filer remains.
pub(crate) fn default_filer_leftovers() -> bool {
    if winrust_common::reg::get_text(DF_STATE, DF_USER_SID).is_some()
        || reg_dword(DF_STATE, DF_ENABLED).is_some()
    {
        return true;
    }
    if (0..RX_FOLDERS.len()).any(|i| bak_path(i).is_file()) {
        return true;
    }
    let exe = files_exe_path();
    winrust_common::reg::subkeys("HKU").into_iter().any(|sid| {
        winrust_common::reg::valid_sid(&sid)
            && !matches!(sid.as_str(), "S-1-5-18" | "S-1-5-19" | "S-1-5-20")
            && RX_FOLDERS.iter().any(|v| folder_bindings::verb_uses_executable(&sid, v, &exe).unwrap_or(false))
    })
}

/// Cached O(1) view of whether `rs-files.exe` is currently registered in HKCU (refreshed by `sync_default_filer_ui()`).
pub(crate) fn default_filer_registered() -> bool {
    ACTIVE_DEFAULT_FILER.load(Relaxed)
}

/// Current toggle state shown in the installer UI and honored by `files_install()`.
/// - When `rust-explorer-app` is installed: reflects live registry registration (synced on first read).
/// - When not yet installed: defaults to `false` until the user turns it on (or persisted preference if set).
pub(crate) fn default_filer_wanted() -> bool {
    if !WANT_INIT.swap(true, Relaxed) {
        let active = default_filer_active();
        ACTIVE_DEFAULT_FILER.store(active, Relaxed);
        let on = if files_exe_path().is_file() {
            active
        } else {
            reg_dword(DF_STATE, DF_ENABLED) == Some(1)
        };
        WANT_DEFAULT_FILER.store(on, Relaxed);
    }
    WANT_DEFAULT_FILER.load(Relaxed)
}

/// Refreshes the cached UI toggle from live registry state (called on startup and after install/uninstall/toggle).
pub(crate) fn sync_default_filer_ui() {
    let active = default_filer_active();
    ACTIVE_DEFAULT_FILER.store(active, Relaxed);
    if files_exe_path().is_file() {
        WANT_DEFAULT_FILER.store(active, Relaxed);
        WANT_INIT.store(true, Relaxed);
    }
}

/// Toggles the default file manager setting.
/// If `rust-explorer-app` is already installed, applies or restores registry bindings immediately.
/// Otherwise stores the preference so the next `files_install()` applies it automatically.
pub(crate) fn set_default_filer(on: bool) -> Result<String, String> {
    WANT_DEFAULT_FILER.store(on, Relaxed);
    WANT_INIT.store(true, Relaxed);
    if !files_exe_path().is_file() {
        return Ok(if on {
            t!(
                "Будет зарегистрирован как проводник по умолчанию при установке.",
                "Will register as the default file manager on install.",
                ja: "インストール時に既定のファイラーとして登録されます。"
            ).into()
        } else {
            t!(
                "Регистрация проводником по умолчанию отключена.",
                "Default file manager registration disabled.",
                ja: "既定のファイラー登録をオフにしました。"
            ).into()
        });
    }
    if on {
        enable_default_filer()?;
        Ok(t!(
            "WinRust Explorer зарегистрирован как файловый менеджер по умолчанию.",
            "WinRust Explorer registered as default file manager.",
            ja: "WinRust Explorer を既定のファイラーに登録しました（タスクバーは純正のまま）。"
        ).into())
    } else {
        disable_default_filer()?;
        Ok(t!(
            "Стандартный Проводник Windows восстановлен для открытия папок.",
            "Restored stock Windows Explorer as default folder handler.",
            ja: "フォルダーの既定アプリを Windows 純正に戻しました。"
        ).into())
    }
}

/// Registers `rs-files.exe` as the per-user handler for `Directory`, `Folder`, and `Drive` `open` verbs.
/// Exports any pre-existing non-ours bindings first so they can be restored byte-for-byte.
pub(crate) fn enable_default_filer() -> Result<(), String> {
    let exe = files_exe_path();
    if !exe.is_file() {
        return Err(t!(
            "Сначала установите rust-explorer-app.",
            "Install rust-explorer-app first.",
            ja: "先にファイル マネージャー (rust-explorer-app) をインストールしてください。"
        ).into());
    }
    let session_sid = init()?.sid.as_str();
    let saved_sid = winrust_common::reg::get_text(DF_STATE, DF_USER_SID);
    let sid = folder_backup::resolve_target_sid(saved_sid.as_deref(), &export_sids(), Some(session_sid))
        .ok_or_else(|| t!(
            "копии привязок папок относятся к разным учётным записям",
            "folder backup exports belong to different user accounts",
            ja: "フォルダー関連付けのバックアップが異なるアカウントに属しています"
        ).to_string())?;
    folder_bindings::ensure_user_hive_loaded(&sid)?;
    fs::create_dir_all(files_dir()).map_err(|e| e.to_string())?;

    for (i, verb) in RX_FOLDERS.iter().enumerate() {
        let bak = bak_path(i);
        let exists = bak.try_exists().map_err(|e| format!("{}: {e}", bak.display()))?;
        if exists || (folder_bindings::folder_verb_exists(&sid, verb)? && !folder_bindings::verb_uses_executable(&sid, verb, &exe)?) {
            if !exists {
                folder_bindings::export_folder_binding(&i18n::reg::for_user(verb, &sid), &bak)?;
            }
            let bytes = fs::read(&bak).map_err(|e| format!("{}: {e}", bak.display()))?;
            let sub = verb.strip_prefix("HKCU\\").expect("per-user folder binding");
            folder_backup::retarget(&bytes, &sid, sub).map_err(|e| format!("{}: {e}", bak.display()))?;
        }
    }

    reg_create_key(DF_STATE)?;
    if !winrust_common::reg::set_text(DF_STATE, DF_USER_SID, &sid) {
        return Err(format!(r"{DF_STATE}\{DF_USER_SID}: failed to save user SID"));
    }
    reg_add_dword(DF_STATE, DF_ENABLED, 1)?;

    for verb in RX_FOLDERS {
        let key = i18n::reg::for_user(verb, &sid);
        let cmd_key = format!(r"{key}\command");
        reg_add_str(&cmd_key, "", &format!("\"{}\" \"%1\"", exe.display()))?;
        reg_add_str(&cmd_key, "DelegateExecute", "")?;
    }
    notify_assoc_changed();
    ACTIVE_DEFAULT_FILER.store(true, Relaxed);
    WANT_DEFAULT_FILER.store(true, Relaxed);
    WANT_INIT.store(true, Relaxed);
    log("rust-explorer-app: registered as default file manager");
    Ok(())
}

/// Restores any backed-up folder/drive `open` bindings (or removes our `rs-files.exe` verbs when none existed before).
pub(crate) fn disable_default_filer() -> Result<(), String> {
    let exe = files_exe_path();
    let saved_sid = winrust_common::reg::get_text(DF_STATE, DF_USER_SID);
    let exports = export_sids();
    let mut has_backup = false;
    for i in 0..RX_FOLDERS.len() {
        let bak = bak_path(i);
        has_backup |= bak.try_exists().map_err(|e| format!("{}: {e}", bak.display()))?;
    }
    let session_sid = init().ok().map(|s| s.sid.as_str());
    let target_sid = folder_backup::resolve_target_sid(saved_sid.as_deref(), &exports, session_sid);
    let mut skip_sids = exports;
    let mut errs = Vec::new();
    let mut changed = has_backup || saved_sid.is_some() || reg_dword(DF_STATE, DF_ENABLED).is_some();

    if target_sid.is_none() && skip_sids.is_empty() && has_backup {
        return Err(init().err().unwrap_or_else(|| "cannot resolve user SID for folder backup".into()));
    }
    if let Some(sid) = target_sid.as_deref() {
        skip_sids.push(sid.to_string());
        if let Err(e) = folder_bindings::ensure_user_hive_loaded(sid) {
            errs.push(e);
        } else {
            for (i, verb) in RX_FOLDERS.iter().enumerate() {
                if folder_bindings::verb_uses_executable(sid, verb, &exe).unwrap_or(false) {
                    changed = true;
                }
                if let Err(e) = folder_bindings::restore_folder_binding_for(sid, verb, &bak_path(i), &exe) {
                    errs.push(e);
                }
            }
        }
    }
    // Also clean up any remaining HKU bindings pointing to our rs-files.exe.
    for sid in winrust_common::reg::subkeys("HKU") {
        if !winrust_common::reg::valid_sid(&sid)
            || matches!(sid.as_str(), "S-1-5-18" | "S-1-5-19" | "S-1-5-20")
            || skip_sids.iter().any(|s| s.eq_ignore_ascii_case(&sid))
        {
            continue;
        }
        for verb in RX_FOLDERS {
            match folder_bindings::verb_uses_executable(&sid, verb, &exe) {
                Ok(true) => {
                    changed = true;
                    if let Err(e) = folder_bindings::clear_folder_binding(&sid, verb) {
                        errs.push(e);
                    }
                }
                Ok(false) => {}
                Err(e) => WARN.lock().unwrap().push(e),
            }
        }
    }
    if !errs.is_empty() {
        return Err(errs.join("; "));
    }
    for i in 0..RX_FOLDERS.len() {
        let _ = fs::remove_file(bak_path(i));
    }
    let _ = reg_del_tree(DF_STATE);
    ACTIVE_DEFAULT_FILER.store(false, Relaxed);
    WANT_DEFAULT_FILER.store(false, Relaxed);
    WANT_INIT.store(true, Relaxed);
    if changed {
        notify_assoc_changed();
        log("rust-explorer-app: restored default folder handler");
    }
    Ok(())
}
