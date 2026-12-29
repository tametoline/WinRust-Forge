use super::*;

pub(crate) fn probe_latest() -> Result<Option<String>, String> {
    let r = probe();
    match &r {
        Ok(Some(v)) => save_state(Some(v), &format!("Update available: {v}")),
        Ok(None) => save_state(None, "Up to date"),
        Err(e) => save_state(None, e),
    }
    r
}

/// The installed WinRust-Forge version being tracked.
pub(crate) fn tracked_version() -> String {
    i18n::install::installed_version().unwrap_or_else(|| current().to_string())
}

pub(super) fn is_standalone_updater() -> bool {
    let me = env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    let upd = i18n::install::updater_exe().canonicalize().ok();
    me.is_some() && me == upd
}

pub(super) fn probe() -> Result<Option<String>, String> {
    if !i18n::install::RELEASES_FIT_CPU {
        return Err(i18n::install::no_release_for_cpu());
    }
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let work = env::temp_dir().join(format!("winrust-vercheck-{}-{nonce}", std::process::id()));
    fs::create_dir(&work).map_err(|e| e.to_string())?;
    let base_ver = tracked_version();
    let r = available_version(BASE, &work, KEY, &base_ver, &CurlTransport);
    let _ = fs::remove_dir_all(&work);
    r
}

pub(crate) fn manual_check(confirm: impl FnOnce(&str) -> bool) -> Result<String, String> {
    let result = probe();
    let available = matches!(result, Ok(Some(_)));
    let applied = engine::manual_update(result, confirm, |v| autoupdate(Some(v)))?;
    Ok(applied.unwrap_or_else(|| if available {
        t!("Обновление отменено", "Update canceled", ar: "أُلغي التحديث", ja: "更新をキャンセルしました", tw: "已取消更新", uk: "Оновлення скасовано", es: "Actualización cancelada", de: "Update abgebrochen", pl: "Anulowano aktualizację").into()
    } else { String::new() }))
}

pub(super) fn check(work: &Path, approved: Option<&str>) -> Result<String, String> {
    if !i18n::install::RELEASES_FIT_CPU {
        return Ok(i18n::install::no_release_for_cpu());
    }
    let running = env::current_exe().ok().and_then(|p| p.canonicalize().ok()).zip(self_exe().canonicalize().ok());
    let running_own = if running.is_some_and(|(running, own)| running == own) {
        ver(current())
    } else if is_standalone_updater() {
        ver(&tracked_version())
    } else {
        None
    };
    let cfg = ReleaseConfig { base: BASE, approved, work, home: &home(), running_own: running_own.as_deref(), key: KEY };
    check_release(&cfg, &CurlTransport, &targets, &put)
}

/// After install / uninstall: keeps `WinRust.exe`, `WinRust-Forge Updater`, ARP entry, and hourly watcher task
/// while at least one plugin is installed, and cleans everything up once all plugins are uninstalled.
pub(crate) fn updater_sync() {
    if PLUGINS.iter().any(|p| (p.installed)()) {
        soft(
            t!(
                "автообновление не включено",
                "automatic updates were not enabled",
                ar: "لم تُفعّل التحديثات التلقائية",
                ja: "アップデーターの設定に失敗しました",
                pt: "as atualizações automáticas não foram ativadas",
                zh: "未启用自动更新",
                es: "no se activaron las actualizaciones automáticas",
                de: "automatische Updates wurden nicht aktiviert",
                fr: "les mises à jour automatiques n’étaient pas activées",
                tr: "otomatik güncellemeler etkinleştirilmedi",
                tw: "未啟用自動更新",
                uk: "автооновлення не ввімкнено",
                pl: "nie włączono automatycznych aktualizacji"
            ),
            enable(),
        );
    } else {
        let _ = crate::task::stop(TASK);
        let _ = crate::task::delete(TASK);
        let _ = fs::remove_file(start_lnk(UPDATER_LNK));
        let _ = fs::remove_file(start_lnk(LEGACY_UPDATER_LNK));
        let _ = fs::remove_file(i18n::install::updater_exe());
        notify_ui::unregister_toast();
        let _ = run("reg", &["delete", ARP, "/f"]);
        let own = env::current_exe()
            .and_then(|p| p.canonicalize())
            .ok()
            .zip(home().canonicalize().ok())
            .is_some_and(|(me, h)| me.starts_with(h));
        let r = swap::remove_dir(&home(), if own { 1 } else { 50 });
        if !own {
            soft("WinRust-Forge", r);
        }
    }
}

/// Persists and applies one of the 3 user-facing update modes (`NotifyOnly`, `AutoInstall`, `Off`)
/// and records `UpdatePrefAsked = 1` so the first-time preference prompt is not shown again.
pub(crate) fn apply_update_mode(mode: i18n::install::UpdateMode) -> Result<String, String> {
    use i18n::install::UpdateMode;
    let _ = run("reg", &["add", ARP, "/v", "UpdatePrefAsked", "/t", "REG_DWORD", "/d", "1", "/f"]);
    match mode {
        UpdateMode::NotifyOnly => {
            if !i18n::install::RELEASES_FIT_CPU {
                return Err(i18n::install::no_release_for_cpu());
            }
            run("reg", &["add", ARP, "/v", "AutoUpdate", "/t", "REG_DWORD", "/d", "1", "/f"])?;
            run("reg", &["add", ARP, "/v", "AutoUpdateNotifyOnly", "/t", "REG_DWORD", "/d", "1", "/f"])?;
            enable()?;
            let msg = t!(
                "Режим обновлений: только уведомления",
                "Update mode: Notify only",
                ja: "更新設定: 通知のみ（新バージョンをお知らせ）",
                zh: "更新模式：仅通知",
                tw: "更新模式：僅通知",
                ko: "업데이트 모드: 알림만 표시"
            ).to_string();
            log(&format!("autoupdate: {msg}"));
            Ok(msg)
        }
        UpdateMode::AutoInstall => {
            if !i18n::install::RELEASES_FIT_CPU {
                return Err(i18n::install::no_release_for_cpu());
            }
            run("reg", &["add", ARP, "/v", "AutoUpdate", "/t", "REG_DWORD", "/d", "1", "/f"])?;
            run("reg", &["add", ARP, "/v", "AutoUpdateNotifyOnly", "/t", "REG_DWORD", "/d", "0", "/f"])?;
            enable()?;
            let msg = t!(
                "Режим обновлений: автообновление",
                "Update mode: Automatic updates",
                ja: "更新設定: 自動更新（バックグラウンドで適用）",
                zh: "更新模式：自动更新",
                tw: "更新模式：自動更新",
                ko: "업데이트 모드: 자동 업데이트"
            ).to_string();
            log(&format!("autoupdate: {msg}"));
            Ok(msg)
        }
        UpdateMode::Off => {
            run("reg", &["add", ARP, "/v", "AutoUpdate", "/t", "REG_DWORD", "/d", "0", "/f"])?;
            let _ = crate::task::set_enabled(TASK, false);
            let msg = t!(
                "Режим обновлений: выкл.",
                "Update mode: Off",
                ja: "更新設定: オフ（自動確認なし）",
                zh: "更新模式：关闭",
                tw: "更新模式：關閉",
                ko: "업데이트 모드: 꺼짐"
            ).to_string();
            log(&format!("autoupdate: {msg}"));
            Ok(msg)
        }
    }
}

/// Switches between silent auto-install and notify-only (popup with Not now / Update now).
pub(crate) fn set_notify_only(on: bool) -> Result<String, String> {
    let _ = run("reg", &["add", ARP, "/v", "UpdatePrefAsked", "/t", "REG_DWORD", "/d", "1", "/f"]);
    run("reg", &["add", ARP, "/v", "AutoUpdateNotifyOnly", "/t", "REG_DWORD", "/d", if on { "1" } else { "0" }, "/f"])?;
    let msg = if on {
        t!("уведомления перед установкой включены", "notify before installing enabled", ar: "الإعلام قبل التثبيت مفعّل", ja: "インストール前の通知を有効にしました", pt: "notificação antes de instalar ativada", zh: "已启用安装前通知", es: "aviso antes de instalar activado", de: "Benachrichtigung vor der Installation aktiviert", fr: "notification avant installation activée", tr: "yüklemeden önce bildirim etkin", tw: "已啟用安裝前通知", ko: "설치 전 알림 사용", uk: "сповіщення перед встановленням увімкнено", pl: "włączono powiadamianie przed instalacją").to_string()
    } else {
        t!("тихая автоустановка включена", "silent auto-install enabled", ar: "التثبيت التلقائي الصامت مفعّل", ja: "サイレント自動インストールを有効にしました", pt: "instalação automática silenciosa ativada", zh: "已启用静默自动安装", es: "instalación automática silenciosa activada", de: "stille automatische Installation aktiviert", fr: "installation automatique silencieuse activée", tr: "sessiz otomatik yükleme etkin", tw: "已啟用靜默自動安裝", ko: "자동 무음 설치 사용", uk: "тихе автовстановлення увімкнено", pl: "włączono cichą automatyczną instalację").to_string()
    };
    log(&format!("autoupdate: {msg}"));
    Ok(msg)
}

/// Turns automatic updates on or off: persists `AutoUpdate` in HKLM and enables or disables the scheduled task.
pub(crate) fn set_autoupdate(on: bool) -> Result<String, String> {
    if on && !i18n::install::RELEASES_FIT_CPU {
        return Err(i18n::install::no_release_for_cpu());
    }
    let _ = run("reg", &["add", ARP, "/v", "UpdatePrefAsked", "/t", "REG_DWORD", "/d", "1", "/f"]);
    run("reg", &["add", ARP, "/v", "AutoUpdate", "/t", "REG_DWORD", "/d", if on { "1" } else { "0" }, "/f"])?;
    if on {
        enable()?;
        let msg = t!("автообновление включено", "automatic updates enabled", ar: "التحديثات التلقائية مفعّلة", ja: "自動更新チェックを有効にしました", pt: "atualizações automáticas ativadas", zh: "已启用自动更新", es: "actualizaciones automáticas activadas", tw: "已啟用自動更新", uk: "автооновлення ввімкнено", de: "Automatische Updates aktiviert", pl: "włączono automatyczne aktualizacje").to_string();
        log(&format!("autoupdate: {msg}"));
        Ok(msg)
    } else {
        if let Err(e) = crate::task::set_enabled(TASK, false) {
            log(&format!("autoupdate: disable task: {e}"));
            return Err(tf!("Проверка отключена, но задача не отключена: {e}", "Checks disabled, but could not disable the task: {e}", ar: "عُطّلت عمليات التحقق، لكن تعذر تعطيل المهمة: {e}", ja: "チェックは無効化されましたが、タスクの無効化に失敗しました: {e}", tw: "已關閉自動更新，但無法停用排程工作：{e}", uk: "Перевірку вимкнено, але завдання не вимкнено: {e}", es: "Comprobaciones desactivadas, pero no se pudo desactivar la tarea: {e}", de: "Prüfung deaktiviert, aber die Aufgabe konnte nicht deaktiviert werden: {e}", pl: "Sprawdzanie wyłączono, ale nie udało się wyłączyć zadania: {e}"));
        }
        let msg = t!("автообновление отключено", "automatic updates disabled", ar: "التحديثات التلقائية معطّلة", ja: "自動更新チェックを無効にしました", pt: "atualizações automáticas desativadas", zh: "已禁用自动更新", es: "actualizaciones automáticas desactivadas", tw: "已停用自動更新", uk: "автооновлення вимкнено", de: "Automatische Updates deaktiviert", pl: "wyłączono automatyczne aktualizacje").to_string();
        log(&format!("autoupdate: {msg}"));
        Ok(msg)
    }
}

/// Keeps `WinRust Updater.exe` and its `WinRust-Forge Updater` Start Menu shortcut up to date.
pub(crate) fn sync_updater_presence(source_exe: &Path) {
    let upd_exe = i18n::install::updater_exe();
    let lnk = start_lnk(UPDATER_LNK);
    let _ = fs::remove_file(start_lnk(LEGACY_UPDATER_LNK));
    if i18n::install::settings_installed() {
        let _ = fs::remove_file(&lnk);
        if upd_exe.is_file() && fs::remove_file(&upd_exe).is_err() {
            let old = PathBuf::from(format!("{}.old", upd_exe.display()));
            let _ = fs::remove_file(&old);
            let _ = fs::rename(&upd_exe, &old);
        }
        notify_ui::refresh_toast_if_registered();
        return;
    }
    if !PLUGINS.iter().any(|p| (p.installed)()) {
        return;
    }
    let plan = swap::plan_updater_sync(source_exe, &upd_exe, &lnk);
    match plan.binary {
        swap::BinarySync::Keep => {}
        swap::BinarySync::Copy => soft("WinRust Updater.exe", put(source_exe, &upd_exe)),
        swap::BinarySync::Swap => soft("WinRust Updater.exe", swap::swap_all(source_exe, std::slice::from_ref(&upd_exe))),
    }
    if plan.write_shortcut {
        let target = if upd_exe.is_file() { upd_exe } else { self_exe() };
        soft(UPDATER_LNK, shortcut(&lnk, &target, "--updater"));
    }
    notify_ui::refresh_toast_if_registered();
}

pub(super) fn register_watch_task() -> Result<(), String> {
    let upd_exe = i18n::install::updater_exe();
    let self_outdated = fs::read_to_string(version_file()).ok().is_some_and(|s| marker_outdated(&s, current()));
    let watch_exe = if !i18n::install::settings_installed() && upd_exe.is_file() && (!self_exe().is_file() || self_outdated) {
        upd_exe
    } else {
        self_exe()
    };
    // SYSTEM: writes Program Files without asking. The minute differs from PC to PC, so they do not all ask GitHub at once.
    crate::task::Task { name: TASK, exe: &watch_exe, args: "autoupdate watch", user: None, highest: true, when: crate::task::When::Hourly(now_secs() / 60 % 60) }.register()
}

pub(super) fn enable() -> Result<(), String> {
    let me = env::current_exe().map_err(|e| e.to_string())?;
    fs::create_dir_all(home()).map_err(|e| e.to_string())?;
    let same = me.canonicalize().ok().zip(self_exe().canonicalize().ok()).is_some_and(|(a, b)| a == b);
    // a long-ago downloaded installer must not replace a newer updater: version.txt would go on calling it current
    let newer = fs::read_to_string(version_file()).ok().filter(|s| self_exe().is_file() && marker_outdated(current(), s));
    if !same && newer.is_none() {
        place_own(&me, &self_exe(), &put)?;
        let marker = version_file();
        let existing = fs::read_to_string(&marker).ok();
        if existing.as_deref().is_none_or(|s| s.trim().is_empty() || marker_outdated(s, current())) {
            soft("version.txt", fs::write(&marker, current()).map_err(|e| e.to_string()));
        }
    }
    let exe = self_exe().display().to_string();
    let uninstall = format!("\"{exe}\" rollback --yes --ask");
    let vals = [
        ("DisplayName", "REG_SZ", "WinRust-Forge"),
        ("DisplayVersion", "REG_SZ", env!("CARGO_PKG_VERSION")),
        ("Publisher", "REG_SZ", "WinRust-Forge"),
        ("DisplayIcon", "REG_SZ", &exe),
        ("UninstallString", "REG_SZ", &uninstall),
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
    if let Some(v) = &newer {
        sync_arp_version(v);
    }
    // Before the user has explicitly answered the first-time preference prompt (including upgrades from v1.2.3
    // which previously wrote AutoUpdate=0), initialize to the safe Notify-Only default.
    if !i18n::install::update_pref_asked() && i18n::install::RELEASES_FIT_CPU {
        let _ = run("reg", &["add", ARP, "/v", "AutoUpdate", "/t", "REG_DWORD", "/d", "1", "/f"]);
        let _ = run("reg", &["add", ARP, "/v", "AutoUpdateNotifyOnly", "/t", "REG_DWORD", "/d", "1", "/f"]);
    }
    let installed_self = self_exe();
    sync_updater_presence(swap::updater_source(newer.is_some(), &installed_self, &me));
    if !autoupdate_enabled() {
        let _ = crate::task::set_enabled(TASK, false);
        return Ok(());
    }
    register_watch_task()
}
