use super::*;

pub(crate) fn probe_latest() -> Result<Option<String>, String> {
    Ok(None)
}

/// The installed WinRust version being tracked.
pub(crate) fn tracked_version() -> String {
    i18n::install::installed_version().unwrap_or_else(|| current().to_string())
}

pub(super) fn is_standalone_updater() -> bool {
    let me = env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    let upd = i18n::install::updater_exe().canonicalize().ok();
    me.is_some() && me == upd
}

pub(super) fn probe() -> Result<Option<String>, String> {
    Ok(None)
}

pub(crate) fn manual_check(_confirm: impl FnOnce(&str) -> bool) -> Result<String, String> {
    Ok(i18n::install::official_updates_disabled_msg())
}

pub(super) fn check(_work: &Path, _approved: Option<&str>) -> Result<String, String> {
    Ok(i18n::install::official_updates_disabled_msg())
}

/// Removes any lingering official `WinRust-update` scheduled task, standalone updater binary, and toast registration
/// so upstream releases can never overwrite custom builds.
fn purge_official_updater() {
    let _ = crate::task::stop(TASK);
    let _ = crate::task::delete(TASK);
    let _ = fs::remove_file(start_lnk(UPDATER_LNK));
    let upd_exe = i18n::install::updater_exe();
    if upd_exe.is_file() && fs::remove_file(&upd_exe).is_err() {
        let old = PathBuf::from(format!("{}.old", upd_exe.display()));
        let _ = fs::remove_file(&old);
        let _ = fs::rename(&upd_exe, &old);
    }
    notify_ui::unregister_toast();
}

/// After install / uninstall: keeps an uninstaller copy and Installed Apps entry while at least one custom component
/// is installed, and ALWAYS deletes any official `WinRust-update` auto-update task.
pub(crate) fn updater_sync() {
    purge_official_updater();
    if PLUGINS.iter().any(|p| (p.installed)()) {
        soft("WinRust-Forge", enable());
    } else {
        let _ = run("reg", &["delete", ARP, "/f"]);
        let own = env::current_exe()
            .and_then(|p| p.canonicalize())
            .ok()
            .zip(home().canonicalize().ok())
            .is_some_and(|(me, h)| me.starts_with(h));
        let r = swap::remove_dir(&home(), if own { 1 } else { 50 });
        if !own {
            soft("WinRust", r);
        }
    }
}

pub(crate) fn set_notify_only(_on: bool) -> Result<String, String> {
    Err(i18n::install::official_updates_disabled_msg())
}

pub(crate) fn set_autoupdate(on: bool) -> Result<String, String> {
    if on {
        return Err(i18n::install::official_updates_disabled_msg());
    }
    let _ = run("reg", &["add", ARP, "/v", "AutoUpdate", "/t", "REG_DWORD", "/d", "0", "/f"]);
    purge_official_updater();
    Ok(i18n::install::official_updates_disabled_msg())
}

pub(crate) fn sync_updater_presence(_source_exe: &Path) {
    purge_official_updater();
}

pub(super) fn enable() -> Result<(), String> {
    purge_official_updater();
    let me = env::current_exe().map_err(|e| e.to_string())?;
    fs::create_dir_all(home()).map_err(|e| e.to_string())?;
    let same = me.canonicalize().ok().zip(self_exe().canonicalize().ok()).is_some_and(|(a, b)| a == b);
    if !same {
        place_own(&me, &self_exe(), &put)?;
    }
    soft("version.txt", fs::write(version_file(), current()).map_err(|e| e.to_string()));
    let exe = self_exe().display().to_string();
    let uninstall = format!("\"{exe}\" rollback --yes --ask");
    let vals = [
        ("DisplayName", "REG_SZ", "WinRust-Forge"),
        ("DisplayVersion", "REG_SZ", env!("CARGO_PKG_VERSION")),
        ("Publisher", "REG_SZ", "WinRust-Forge"),
        ("DisplayIcon", "REG_SZ", &exe),
        ("UninstallString", "REG_SZ", &uninstall),
        ("AutoUpdate", "REG_DWORD", "0"),
        ("NoModify", "REG_DWORD", "1"),
        ("NoRepair", "REG_DWORD", "1"),
    ];
    for (name, kind, data) in vals {
        soft(
            t!(
                "нет записи в «Установленных приложениях»",
                "no entry in Installed apps",
                ja: "インストール済みアプリに登録されませんでした"
            ),
            run("reg", &["add", ARP, "/v", name, "/t", kind, "/d", data, "/f"]),
        );
    }
    Ok(())
}
