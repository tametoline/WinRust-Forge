//! Per-user folder/drive verb inspection, export, and restore for `default_filer.rs`.
use crate::*;
use super::folder_backup;
use windows_sys::Win32::System::Registry::{
    HKEY_USERS, KEY_QUERY_VALUE, RRF_RT_REG_SZ, RegCloseKey, RegGetValueW, RegOpenKeyExW,
};

fn reg_err(key: &str, name: &str, code: u32) -> String {
    format!(r"{key}\{name}: {}", std::io::Error::from_raw_os_error(code as i32))
}

fn folder_subkey(sid: &str, verb: &str) -> String {
    format!(r"{sid}\{}", verb.strip_prefix("HKCU\\").expect("per-user folder binding"))
}

pub(crate) fn folder_verb_exists(sid: &str, verb: &str) -> Result<bool, String> {
    let subkey = folder_subkey(sid, verb);
    let mut handle = null_mut();
    let code = unsafe { RegOpenKeyExW(HKEY_USERS, wide(&subkey).as_ptr(), 0, KEY_QUERY_VALUE, &mut handle) };
    match code {
        ERROR_SUCCESS => {
            unsafe { RegCloseKey(handle) };
            Ok(true)
        }
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(false),
        _ => Err(format!(r"HKU\{subkey}: {}", std::io::Error::from_raw_os_error(code as i32))),
    }
}

fn folder_string(subkey: &str, name: &str) -> Result<folder_backup::RegistryString, String> {
    use folder_backup::RegistryString;

    let value_name = wide(name);
    let mut data = vec![0u16; 32_767];
    let mut bytes = (data.len() * size_of::<u16>()) as u32;
    let code = unsafe {
        RegGetValueW(
            HKEY_USERS,
            wide(subkey).as_ptr(),
            value_name.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            data.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    let key = format!(r"HKU\{subkey}");
    let label = if name.is_empty() { "(Default)" } else { name };
    match code {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(RegistryString::Absent),
        ERROR_UNSUPPORTED_TYPE => return Ok(RegistryString::OtherType),
        ERROR_SUCCESS => {}
        _ => return Err(reg_err(&key, label, code)),
    }
    let count = bytes as usize / size_of::<u16>();
    if !bytes.is_multiple_of(size_of::<u16>() as u32) || count == 0 || count > data.len() || data[count - 1] != 0 {
        return Err(reg_err(&key, label, ERROR_INVALID_DATA));
    }
    String::from_utf16(&data[..count - 1]).map(RegistryString::Text).map_err(|e| format!(r"{key}\{label}: {e}"))
}

pub(crate) fn verb_uses_executable(sid: &str, verb: &str, executable: &Path) -> Result<bool, String> {
    use folder_backup::RegistryString;
    let subkey = format!(r"{}\command", folder_subkey(sid, verb));
    let RegistryString::Text(command) = folder_string(&subkey, "")? else { return Ok(false) };
    if !folder_backup::uses_executable(&command, &executable.to_string_lossy()) {
        return Ok(false);
    }
    Ok(folder_string(&subkey, "DelegateExecute")?.allows_direct_command())
}

pub(crate) fn clear_folder_binding(sid: &str, verb: &str) -> Result<(), String> {
    if !folder_verb_exists(sid, verb)? {
        return Ok(());
    }
    let key = i18n::reg::for_user(verb, sid);
    reg_del_tree(&key)?;
    if folder_verb_exists(sid, verb)? {
        return Err(tf!("{key}: не удалось удалить текущую привязку", "{key}: could not remove the current binding", ar: "{key}: تعذر إزالة الربط الحالي", ja: "{key}: 現在の関連付けを削除できませんでした", pt: "{key}: não foi possível remover a associação atual", zh: "{key}：无法删除当前关联", es: "{key}: no se pudo quitar la asociación actual", de: "{key}: Die aktuelle Zuordnung konnte nicht entfernt werden", fr: "{key} : impossible de supprimer l’association actuelle", tr: "{key}: mevcut bağlamayı kaldıramadı", tw: "{key}：無法移除目前的關聯", uk: "{key}: не вдалося видалити поточну прив'язку", pl: "{key}: nie udało się usunąć bieżącego powiązania"));
    }
    Ok(())
}

fn staged_folder_backup(backup: &Path) -> Result<PathBuf, String> {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    Ok(backup.with_extension(format!("stage-{}-{timestamp}.reg", std::process::id())))
}

pub(crate) fn export_folder_binding(verb: &str, backup: &Path) -> Result<(), String> {
    let staging = staged_folder_backup(backup)?;
    let result = (|| {
        run("reg", &["export", verb, &staging.display().to_string(), "/y"])?;
        fs::OpenOptions::new()
            .write(true)
            .open(&staging)
            .and_then(|file| file.sync_all())
            .map_err(|e| e.to_string())?;
        match fs::hard_link(&staging, backup) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    })();
    let _ = fs::remove_file(&staging);
    result.map_err(|e| format!("{}: {e}", backup.display()))
}

pub(crate) fn restore_folder_binding_for(sid: &str, verb: &str, backup: &Path, executable: &Path) -> Result<(), String> {
    let source = match fs::read(backup) {
        Ok(source) => source,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return if verb_uses_executable(sid, verb, executable)? { clear_folder_binding(sid, verb) } else { Ok(()) };
        }
        Err(e) => return Err(format!("{}: {e}", backup.display())),
    };
    let staging = staged_folder_backup(backup)?;
    let result = folder_backup::restore_export(
        &source,
        sid,
        verb.strip_prefix("HKCU\\").expect("per-user folder binding"),
        |data| {
            let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&staging).map_err(|e| e.to_string())?;
            f.write_all(&data).map_err(|e| e.to_string())
        },
        || clear_folder_binding(sid, verb),
        |()| {
            run("reg", &["import", &staging.display().to_string()])?;
            if !folder_verb_exists(sid, verb)? {
                return Err(tf!("{verb}: привязка не найдена после импорта", "{verb}: binding missing after import", ar: "{verb}: الربط مفقود بعد الاستيراد", ja: "{verb}: インポート後に関連付けが見つかりませんでした", pt: "{verb}: associação ausente após a importação", zh: "{verb}：导入后未找到关联", es: "{verb}: falta la asociación después de importar", de: "{verb}: Zuordnung nach dem Import nicht gefunden", fr: "{verb} : association manquante après l’importation", tr: "{verb}: bağlamadan sonra içeri aktarma kayıp", tw: "{verb}：匯入後找不到關聯", uk: "{verb}: прив'язку не знайдено після імпорту", pl: "{verb}: brak powiązania po imporcie"));
            }
            Ok(())
        },
    );
    let _ = fs::remove_file(&staging);
    result.map_err(|e| format!("{}: {e}", backup.display()))
}

pub(crate) fn ensure_user_hive_loaded(sid: &str) -> Result<(), String> {
    let mut handle = null_mut();
    let code = unsafe { RegOpenKeyExW(HKEY_USERS, wide(sid).as_ptr(), 0, KEY_QUERY_VALUE, &mut handle) };
    match code {
        ERROR_SUCCESS => {
            unsafe { RegCloseKey(handle) };
            Ok(())
        }
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Err(tf!(r"HKU\{sid}: куст пользователя не загружен; войдите в эту учётную запись и повторите операцию", r"HKU\{sid}: user hive is not loaded; sign in as that user and retry", ar: "HKU\\{sid}: لم تُحمّل خلية المستخدم؛ سجّل الدخول بذلك المستخدم وحاول مرة أخرى", ja: r"HKU\{sid}: ユーザー ハイブが読み込まれていません。そのアカウントでサインインして再試行してください", pt: r"HKU\{sid}: o hive do usuário não está carregado; entre nessa conta e tente novamente", zh: r"HKU\{sid}：用户配置单元未加载；请登录该帐户后重试", es: r"HKU\{sid}: el subárbol del usuario no está cargado; inicia sesión con esa cuenta y vuelve a intentarlo", de: r"HKU\{sid}: Benutzerstruktur ist nicht geladen; melde dich mit diesem Konto an und versuche es erneut", fr: "HKU\\{sid}\u{00a0}: la ruche utilisateur n’est pas chargée\u{00a0}; ouvrez une session avec ce compte puis réessayez", tr: r"HKU\{sid}: kullanıcı kovanı yüklü değil; bu hesapla oturum açıp yeniden deneyin", tw: r"HKU\{sid}：使用者登錄區未載入；請登入該帳戶後重試", uk: r"HKU\{sid}: кущ користувача не завантажено; увійдіть під цим обліковим записом і повторіть операцію", cs: r"HKU\{sid}: registr uživatele není načten; přihlaste se k tomuto účtu a zkuste to znovu", ko: r"HKU\{sid}: 사용자 하이브가 로드되지 않았습니다. 해당 계정으로 로그인한 뒤 다시 시도하세요", pl: r"HKU\{sid}: gałąź użytkownika nie jest załadowana; zaloguj się jako ten użytkownik i spróbuj ponownie")),
        _ => Err(reg_err(&format!(r"HKU\{sid}"), "(key)", code)),
    }
}
