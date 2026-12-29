//! Install logic for WinRust-Forge: installs standalone `rust-explorer-app`, `photoview`, and `player`
//! using pure Win32 APIs (no PowerShell, no IFEO registry hijacking, no shell replacement).
use crate::*;
pub(crate) mod explorer;
mod owned;
mod put;
mod session;
mod shortcut;
mod sid;
mod sweep;
mod tools;
mod winreg;
pub(crate) use {explorer::RX_FOLDERS, put::*, session::*, sid::*, tools::*, winreg::*};

pub(crate) fn user_local_appdata() -> Option<PathBuf> {
    winrust_common::launch::user_profile().map(|p| p.join(r"AppData\Local"))
}

pub(crate) fn user_roaming_appdata() -> Option<PathBuf> {
    winrust_common::launch::user_profile().map(|p| p.join(r"AppData\Roaming"))
}

pub(crate) fn out(prog: &str, args: &[&str]) -> Result<String, String> {
    let owned: Vec<String> = if prog == "reg" { i18n::reg::user_args(args) } else { args.iter().map(|a| a.to_string()).collect() };
    let resolved = winrust_common::launch::system_program(prog);
    let o = Command::new(&resolved)
        .args(&owned)
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|e| format!("{prog}: {e}"))?;
    let stdout = winrust_common::oem_to_utf8(&o.stdout);
    let stderr = winrust_common::oem_to_utf8(&o.stderr);
    if o.status.success() {
        Ok(stdout)
    } else {
        Err(format!("{prog} {}: {}{}", owned.join(" "), stdout.trim(), stderr.trim()))
    }
}

pub(crate) fn run(prog: &str, args: &[&str]) -> Result<(), String> {
    out(prog, args).map(|_| ())
}

// Non-fatal failures of one install: shown as a count in the status line, spelled out in install.log.
pub(crate) static WARN: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub(crate) fn soft(what: &str, r: Result<(), String>) {
    if let Err(e) = r {
        WARN.lock().unwrap().push(format!("{what}: {e}"));
    }
}

pub(crate) fn program_data() -> PathBuf {
    PathBuf::from(winrust_common::launch::program_data_dir())
}

/// Start Menu shortcut path under all-users Start Menu Programs.
pub(crate) fn start_lnk(name: &str) -> PathBuf {
    program_data().join(format!(r"Microsoft\Windows\Start Menu\Programs\{name}.lnk"))
}

/// Creates a `.lnk` shortcut via native Win32 COM (`IShellLinkW`, zero PowerShell).
pub(crate) fn shortcut(lnk: &Path, target: &Path, args: &str) -> Result<(), String> {
    shortcut::create_shortcut(lnk, target, args)
}

/// Reads a `.lnk` target path via native Win32 COM (`IShellLinkW`, zero PowerShell).
pub(crate) fn shortcut_target(lnk: &Path) -> Option<PathBuf> {
    shortcut::read_shortcut_target(lnk)
}

pub(crate) fn log(s: &str) {
    let d = program_data().join("plugin-launcher");
    if fs::symlink_metadata(&d).is_ok_and(|m| m.file_type().is_symlink()) {
        let _ = fs::remove_dir(&d);
    }
    let _ = fs::create_dir_all(&d);
    let file = d.join("install.log");
    if fs::symlink_metadata(&file).is_ok_and(|m| m.file_type().is_symlink()) {
        let _ = fs::remove_file(&file);
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(file) {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let _ = writeln!(f, "[{t}] {s}");
    }
}

pub(crate) fn reg_dword(key: &str, name: &str) -> Option<u32> {
    i18n::reg::get_dword(key, name)
}

/// A REG_SZ (or any string-like) value as text.
pub(crate) fn reg_str(key: &str, name: &str) -> Option<String> {
    i18n::reg::get_text(key, name)
}

include!(concat!(env!("OUT_DIR"), "/payload.rs")); // PAYLOAD: the exes listed in payload.txt, embedded by build.rs

/// Update without rebuilding the launcher: from a cargo `target\release` build an exe in the repository's `payload\`
/// wins over the embedded copy (two levels up).
pub(crate) fn disk_payload() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    let d = exe.parent()?;
    d.ends_with(r"target\release").then(|| d.join(r"..\..\payload")).filter(|p| p.is_dir())
}

/// Unpacks the `need`ed bundled plugins into an admin-only staging directory under Program Files, runs `f`, then cleans up.
pub(crate) fn with_payload<T>(need: &[&str], f: impl FnOnce(&Path) -> Result<T, String>) -> Result<T, String> {
    let d = program_files().join(format!("plugin-launcher-tmp-{}", std::process::id()));
    fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
    let disk = disk_payload();
    let unpack = |n: &&str| -> Result<(), String> {
        let bytes = PAYLOAD.iter().find(|(m, _)| m == n).ok_or(tf!("нет {n} в сборке", "{n} is missing from the build", ar: "{n} مفقود من الإصدار", ja: "{n} がビルドに含まれていません", pt: "{n} não está na compilação", zh: "构建中缺少 {n}", es: "falta {n} en la compilación", de: "{n} fehlt im Build", fr: "{n} est absent de la compilation", tr: "Derlemede {n} eksik", tw: "組建中缺少 {n}", uk: "{n} відсутній у збірці", pl: "w kompilacji brakuje {n}"))?.1;
        match disk.as_ref().map(|p| p.join(n)).filter(|p| p.is_file()) {
            Some(src) => {
                log(&tf!("{n}: из {}", "{n}: from {}", ar: "{n}: من {}", ja: "{n}: {} から", pt: "{n}: de {}", zh: "{n}：来自 {}", es: "{n}: desde {}", de: "{n}: aus {}", fr: "{n} : depuis {}", tr: "{n}: buradan {}", tw: "{n}：來自 {}", uk: "{n}: з {}", pl: "{n}: z {}", src.display()));
                fs::copy(src, d.join(n)).map(|_| ())
            }
            None => fs::write(d.join(n), bytes),
        }
        .map_err(|e| tf!("распаковка {n}: {e}", "unpacking {n}: {e}", ar: "فك ضغط {n}: {e}", ja: "{n} を展開中: {e}", pt: "descompactando {n}: {e}", zh: "正在解压 {n}：{e}", es: "desempaquetando {n}: {e}", de: "Entpacken von {n}: {e}", fr: "décompression de {n} : {e}", tr: "çıkarılıyor {n}: {e}", tw: "正在解壓縮 {n}：{e}", uk: "розпакування {n}: {e}", pl: "rozpakowywanie {n}: {e}"))
    };
    let r = need.iter().try_for_each(unpack).and_then(|_| f(&d));
    let _ = fs::remove_dir_all(&d);
    r
}

pub(crate) fn program_files() -> PathBuf {
    PathBuf::from(winrust_common::launch::program_files_dir())
}

// Shared by the window and the command line, so both do exactly the same thing.
pub(crate) fn install_plugin(i: usize) -> Result<String, String> {
    let p = &PLUGINS[i];
    let (inst, uninst) = p.actions.ok_or(t!("установка недоступна", "installation is not available", ar: "التثبيت غير متوفر", ja: "インストールは利用できません", pt: "a instalação não está disponível", zh: "安装不可用", es: "la instalación no está disponible", de: "Installation nicht verfügbar", fr: "l’installation n’est pas disponible", tr: "yükleme maalesef mevcut değil", tw: "安裝功能無法使用", uk: "установлення недоступне", pl: "instalacja jest niedostępna"))?;
    init().inspect_err(|e| log(&tf!("{}: ОШИБКА {e}", "{}: ERROR {e}", ar: "{}: خطأ {e}", ja: "{}: エラー {e}", pt: "{}: ERRO {e}", zh: "{}：错误 {e}", es: "{}: ERROR {e}", de: "{}: FEHLER {e}", fr: "{} : ERREUR {e}", tr: "{}: HATA {e}", tw: "{}：錯誤 {e}", uk: "{}: ПОМИЛКА {e}", pl: "{}: BŁĄD {e}", p.name)))?;
    let was = (p.installed)();
    WARN.lock().unwrap().clear();
    if let Err(e) = inst() {
        log(&tf!("{}: ОШИБКА {e}", "{}: ERROR {e}", ar: "{}: خطأ {e}", ja: "{}: エラー {e}", pt: "{}: ERRO {e}", zh: "{}：错误 {e}", es: "{}: ERROR {e}", de: "{}: FEHLER {e}", fr: "{} : ERREUR {e}", tr: "{}: HATA {e}", tw: "{}：錯誤 {e}", uk: "{}: ПОМИЛКА {e}", pl: "{}: BŁĄD {e}", p.name));
        if was {
            return Err(e);
        }
        let rollback = match uninst() {
            Ok(()) => t!("автоматический откат завершён", "automatic rollback completed", ar: "اكتمل التراجع التلقائي", ja: "自動ロールバックが完了しました", pt: "reversão automática concluída", zh: "自动回滚已完成", es: "reversión automática completada", de: "automatisches Zurücksetzen abgeschlossen", fr: "la restauration automatique est terminée", tr: "otomatik geri yüklersin diye halletik", tw: "自動復原已完成", uk: "автоматичний відкат завершено", pl: "ukończono automatyczne wycofanie zmian").to_string(),
            Err(u) => tf!("ошибка автоматического отката: {u}", "automatic rollback failed: {u}", ar: "فشل التراجع التلقائي: {u}", ja: "自動ロールバックに失敗しました: {u}", pt: "a reversão automática falhou: {u}", zh: "自动回滚失败：{u}", es: "falló la reversión automática: {u}", de: "automatisches Zurücksetzen fehlgeschlagen: {u}", fr: "échec de la restauration automatique : {u}", tr: "otomatik yüklersin diye yapacaktık hata aldık: {u}", tw: "自動復原失敗：{u}", uk: "помилка автоматичного відкату: {u}", pl: "automatyczne wycofanie zmian nie powiodło się: {u}"),
        };
        log(&format!("{}: {rollback}", p.name));
        return Err(format!("{e} ({rollback})"));
    }
    updater_sync();
    let w = WARN.lock().unwrap().clone();
    log(&format!("{}: {} {}", p.name, if was { t!("обновлён", "updated", ar: "محدّث", ja: "更新済み", pt: "atualizado", zh: "已更新", es: "actualizado", de: "aktualisiert", fr: "mis à jour", tr: "güncellendi", tw: "已更新", uk: "оновлено", pl: "zaktualizowano") } else { t!("установлен", "installed", ar: "مثبّت", ja: "インストール済み", pt: "instalado", zh: "已安装", es: "instalado", de: "installiert", fr: "installé", tr: "yüklendi", tw: "已安裝", uk: "установлено", pl: "zainstalowano") }, w.join(" | ")));
    let note = if w.is_empty() { String::new() } else { tf!(" Предупреждений: {} (см. %ProgramData%\\plugin-launcher\\install.log).", " Warnings: {} (see %ProgramData%\\plugin-launcher\\install.log).", ar: " التحذيرات: {} (راجع %ProgramData%\\plugin-launcher\\install.log).", ja: " 警告: {} 件 (%ProgramData%\\plugin-launcher\\install.log を参照)。", pt: " Avisos: {} (veja %ProgramData%\\plugin-launcher\\install.log).", zh: " 警告：{}（见 %ProgramData%\\plugin-launcher\\install.log）。", es: " Advertencias: {} (consulta %ProgramData%\\plugin-launcher\\install.log).", de: " Warnungen: {} (siehe %ProgramData%\\plugin-launcher\\install.log).", fr: " Avertissements : {} (voir %ProgramData%\\plugin-launcher\\install.log).", tr: " Uyarılar: {} (bkz. %ProgramData%\\plugin-launcher\\install.log).", tw: " 警告：{}（請參閱 %ProgramData%\\plugin-launcher\\install.log）。", uk: " Попереджень: {} (див. %ProgramData%\\plugin-launcher\\install.log).", pl: " Ostrzeżenia: {} (zobacz %ProgramData%\\plugin-launcher\\install.log).", w.len()) };
    Ok(format!("{} {}.{note}", p.name, if was { t!("обновлён", "updated", ar: "محدّث", ja: "更新済み", pt: "atualizado", zh: "已更新", es: "actualizado", de: "aktualisiert", fr: "mis à jour", tr: "güncellendi", tw: "已更新", uk: "оновлено", pl: "zaktualizowano") } else { t!("установлен", "installed", ar: "مثبّت", ja: "インストール済み", pt: "instalado", zh: "已安装", es: "instalado", de: "installiert", fr: "installé", tr: "yüklendi", tw: "已安裝", uk: "установлено", pl: "zainstalowano") }))
}

pub(crate) fn uninstall_plugin(i: usize) -> Result<String, String> {
    let p = &PLUGINS[i];
    let (_, uninst) = p.actions.ok_or(t!("удаление недоступно", "uninstall is not available", ar: "إلغاء التثبيت غير متوفر", ja: "アンインストールは利用できません", pt: "a desinstalação não está disponível", zh: "卸载不可用", es: "la desinstalación no está disponible", de: "Deinstallation nicht verfügbar", fr: "la désinstallation n’est pas disponible", tr: "gerikaldırma'n mümkün değil", tw: "解除安裝功能無法使用", uk: "видалення недоступне", pl: "odinstalowanie jest niedostępne"))?;
    WARN.lock().unwrap().clear();
    init_soft();
    uninst().inspect_err(|e| log(&tf!("{}: ОШИБКА удаления {e}", "{}: uninstall ERROR {e}", ar: "{}: خطأ في إلغاء التثبيت {e}", ja: "{}: アンインストール エラー {e}", pt: "{}: ERRO ao desinstalar {e}", zh: "{}：卸载错误 {e}", es: "{}: ERROR al desinstalar {e}", de: "{}: FEHLER bei der Deinstallation {e}", fr: "{} : ERREUR de désinstallation {e}", tr: "{}: kaldırma HATASI {e}", tw: "{}：解除安裝錯誤 {e}", uk: "{}: ПОМИЛКА видалення {e}", pl: "{}: BŁĄD odinstalowywania {e}", p.name)))?;
    updater_sync();
    let w = WARN.lock().unwrap().clone();
    log(&format!("{}: {} {}", p.name, t!("удалён", "removed", ar: "أُزيل", ja: "削除済み", pt: "removido", zh: "已移除", es: "quitado", de: "entfernt", fr: "supprimé", tr: "kaldırıldı", tw: "已移除", uk: "видалено", pl: "usunięto"), w.join(" | ")));
    let note = if w.is_empty() { String::new() } else { tf!(" Предупреждений: {} (см. %ProgramData%\\plugin-launcher\\install.log).", " Warnings: {} (see %ProgramData%\\plugin-launcher\\install.log).", ar: " التحذيرات: {} (راجع %ProgramData%\\plugin-launcher\\install.log).", ja: " 警告: {} 件 (%ProgramData%\\plugin-launcher\\install.log を参照)。", pt: " Avisos: {} (veja %ProgramData%\\plugin-launcher\\install.log).", zh: " 警告：{}（见 %ProgramData%\\plugin-launcher\\install.log）。", es: " Advertencias: {} (consulta %ProgramData%\\plugin-launcher\\install.log).", de: " Warnungen: {} (siehe %ProgramData%\\plugin-launcher\\install.log).", fr: " Avertissements : {} (voir %ProgramData%\\plugin-launcher\\install.log).", tr: " Uyarılar: {} (bkz. %ProgramData%\\plugin-launcher\\install.log).", tw: " 警告：{}（請參閱 %ProgramData%\\plugin-launcher\\install.log）。", uk: " Попереджень: {} (див. %ProgramData%\\plugin-launcher\\install.log).", pl: " Ostrzeżenia: {} (zobacz %ProgramData%\\plugin-launcher\\install.log).", w.len()) };
    Ok(tf!("{} удалён.{note}", "{} removed.{note}", ar: "أُزيل {}.{note}", ja: "{} を削除しました。{note}", pt: "{} removido.{note}", zh: "{} 已移除。{note}", es: "{} quitado.{note}", de: "{} entfernt.{note}", fr: "{} supprimé.{note}", tr: "{} kaldırıldı.{note}", tw: "{} 已移除。{note}", uk: "{} видалено.{note}", pl: "Usunięto {}.{note}", p.name))
}

/// Something of the plugin is still there although its main exe is gone: it must stay removable.
pub(crate) fn leftovers(name: &str) -> bool {
    match name {
        "photoview" | "player" | "rust-explorer-app" => {
            tool_files(name).is_ok_and(|files| !files.is_empty()) || tool_link(name).is_some() || match name {
                "photoview" => i18n::reg::exists(r"HKLM\SOFTWARE\WinRust\PhotoView\Capabilities", Some("ApplicationName")),
                "player" => i18n::reg::exists(r"HKLM\SOFTWARE\WinRust\Player\Capabilities", Some("ApplicationName")),
                "rust-explorer-app" => default_filer_leftovers(),
                _ => false,
            }
        }
        _ => false,
    }
}

/// What happens to the settings of the user when everything is removed.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Settings {
    Keep,
    Delete,
    Ask,
}

fn sweep(what: Settings) {
    let (Some(roaming), Some(local)) = (user_roaming_appdata(), user_local_appdata()) else { return };
    let d = sweep::Folders { roaming, temp: local.join("Temp"), local };
    let fail = |f: Option<Vec<String>>| f.into_iter().flatten().for_each(|e| WARN.lock().unwrap().push(e));
    fail(winrust_common::launch::as_user(|| sweep::delete(&d, &sweep::traces(&d))));
    let ask = || {
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let text = t!("Удалить и ваши настройки WinRust?", "Delete your WinRust settings too?", ar: "هل تريد أيضًا حذف إعدادات WinRust؟", ja: "WinRust の設定も削除しますか?", pt: "Excluir também as configurações do WinRust?", zh: "是否同时删除 WinRust 的设置？", es: "¿Eliminar también los ajustes de WinRust?", de: "Auch Ihre WinRust-Einstellungen löschen?", fr: "Supprimer aussi vos réglages WinRust ?", tr: "WinRust ayarlarınız da silinsin mi?", tw: "是否一併刪除 WinRust 的設定？", uk: "Видалити також ваші налаштування WinRust?", pl: "Usunąć też Twoje ustawienia WinRust?");
        unsafe { MessageBoxW(null_mut(), wide(text).as_ptr(), wide("WinRust-Forge").as_ptr(), MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION | MB_SETFOREGROUND) == IDYES }
    };
    if what == Settings::Keep || what == Settings::Ask && !ask() {
        return;
    }
    fail(winrust_common::launch::as_user(|| sweep::delete(&d, &sweep::settings(&d))));
    for key in [r"HKCU\Software\WinRust", r"HKCU\Software\rs-shell"] {
        let _ = reg_del_tree(key);
    }
    let shared = program_data().join("WinRust");
    soft(&shared.display().to_string(), sweep::remove(&shared).map_err(|e| e.to_string()));
}

pub(crate) fn rollback(settings: Settings) -> Result<String, String> {
    WARN.lock().unwrap().clear();
    init_soft();
    let errs: Vec<String> = PLUGINS.iter().rev().filter(|p| (p.installed)() || leftovers(p.name)).filter_map(|p| p.actions.and_then(|a| a.1().err().map(|e| format!("{}: {e}", p.name)))).collect();
    updater_sync();
    if errs.is_empty() && !PLUGINS.iter().any(|p| (p.installed)()) {
        sweep(settings);
    }
    let warnings = WARN.lock().unwrap().join(" | ");
    let note = if warnings.is_empty() { "" } else {
        log(&format!("rollback: {warnings}"));
        t!(" Есть предупреждения (см. %ProgramData%\\plugin-launcher\\install.log).", " See warnings in %ProgramData%\\plugin-launcher\\install.log.", ar: " راجع التحذيرات في %ProgramData%\\plugin-launcher\\install.log.", ja: " 警告は %ProgramData%\\plugin-launcher\\install.log を参照してください。", pt: " Veja os avisos em %ProgramData%\\plugin-launcher\\install.log.", zh: " 警告请见 %ProgramData%\\plugin-launcher\\install.log。", es: " Consulta las advertencias en %ProgramData%\\plugin-launcher\\install.log.", de: " Warnungen siehe %ProgramData%\\plugin-launcher\\install.log.", fr: " Voir les avertissements dans %ProgramData%\\plugin-launcher\\install.log.", tr: " %ProgramData%\\plugin-launcher\\install.log dosyasındaki uyarıları inceleyin.", tw: " 請參閱 %ProgramData%\\plugin-launcher\\install.log 中的警告。", uk: " Див. попередження у %ProgramData%\\plugin-launcher\\install.log.", pl: " Zobacz ostrzeżenia w %ProgramData%\\plugin-launcher\\install.log.")
    };
    if errs.is_empty() {
        Ok(tf!("Все плагины удалены.{note}", "All plugins removed.{note}", ar: "أُزيلت كل المكونات الإضافية.{note}", ja: "すべてのプラグインを削除しました。{note}", pt: "Todos os plugins foram removidos.{note}", zh: "所有插件已移除。{note}", es: "Se quitaron todos los plugins.{note}", de: "Alle Plugins entfernt.{note}", fr: "Tous les composants ont été supprimés.{note}", tr: "Tüm eklentiler kaldırıldı.{note}", tw: "所有外掛程式已移除。{note}", uk: "Усі плагіни видалено.{note}", pl: "Usunięto wszystkie wtyczki.{note}"))
    } else {
        Err(format!("{}{note}", errs.join("; ")))
    }
}
