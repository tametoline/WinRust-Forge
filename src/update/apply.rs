use super::*;

/// Leftovers of earlier swaps whose program has exited since.
pub(super) fn sweep() {
    let names = PAYLOAD.iter().map(|(n, _)| *n).chain(["WinRust.exe"]);
    for t in names.flat_map(targets) {
        swap::sweep_target(&t, true);
    }
    // Settings deliberately retires the standalone updater by renaming it to .old.
    swap::sweep_target(&i18n::install::updater_exe(), !i18n::install::settings_installed());
    let _ = fs::remove_dir_all(home().join("update")); // legacy fixed staging dir
    // staging dirs of updates that were cut short; ours is made later and the lock keeps others out (not `update-self-*`)
    for e in fs::read_dir(home()).into_iter().flatten().flatten() {
        if swap::is_staging_dir(&e.file_name().to_string_lossy()) {
            let _ = fs::remove_dir_all(e.path());
        }
    }
}

pub(super) fn sync_arp_version(version: &str) {
    let v = version.trim().trim_start_matches('v');
    if !v.is_empty() {
        let _ = run("reg", &["add", ARP, "/v", "DisplayVersion", "/t", "REG_SZ", "/d", v, "/f"]);
    }
}

pub(super) fn run_self_apply() -> Result<String, String> {
    let o = Command::new(self_exe()).args(["autoupdate", "apply"]).creation_flags(0x0800_0000).output().map_err(|e| format!("autoupdate apply: {e}"))?;
    let out = String::from_utf8_lossy(&o.stdout).trim().to_string();
    let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
    if o.status.success() {
        return Ok(out);
    }
    // Older releases (such as v0.8.7) do not have `autoupdate apply` yet: fall back to `autoupdate`,
    // which runs `from_self()` once `UpdateLock` has been released.
    if o.status.code() == Some(2) || out.contains("usage:") || err.contains("usage:") {
        let fb = Command::new(self_exe()).arg("autoupdate").creation_flags(0x0800_0000).output().map_err(|e| format!("autoupdate fallback: {e}"))?;
        let fb_out = String::from_utf8_lossy(&fb.stdout).trim().to_string();
        let fb_err = String::from_utf8_lossy(&fb.stderr).trim().to_string();
        return if fb.status.success() {
            Ok(fb_out)
        } else if !fb_out.is_empty() {
            Err(fb_out)
        } else if !fb_err.is_empty() {
            Err(fb_err)
        } else {
            Err(format!("autoupdate fallback: exit {}", fb.status))
        };
    }
    if !out.is_empty() {
        Err(out)
    } else if !err.is_empty() {
        Err(err)
    } else {
        Err(format!("autoupdate apply: exit {}", o.status))
    }
}

/// The answer of `autoupdate` and `autoupdate apply` when another run holds the UpdateLock.
fn already_running() -> String {
    t!("обновление уже выполняется", "autoupdate: already running", ar: "التحديث التلقائي: يعمل بالفعل", ja: "自動更新: 実行中です", pt: "autoupdate: já em execução", zh: "自动更新：正在运行", es: "actualización automática: ya está en ejecución", tw: "自動更新：正在執行中", uk: "автооновлення: уже виконується", de: "Auto-Update: läuft bereits", pl: "autoaktualizacja: już działa").into()
}

/// Official automatic updates are disabled in this custom build.
pub(crate) fn autoupdate_apply() -> Result<String, String> {
    Ok(i18n::install::official_updates_disabled_msg())
}

/// Official automatic updates are disabled in this custom build.
pub(crate) fn autoupdate(_approved: Option<&str>) -> Result<String, String> {
    Ok(i18n::install::official_updates_disabled_msg())
}

/// The Spotify widget next to the user's own files: looked at and replaced with the user's rights, never with ours. True: it was
/// replaced. None: nobody is signed in, so it is not known whether it is there.
fn update_widget(work: &Path) -> Option<Result<bool, String>> {
    const NAME: &str = "view-bar-spotify.exe";
    let Some((_, bytes)) = PAYLOAD.iter().find(|(n, _)| *n == NAME).filter(|_| bar_dir().join("topbar.exe").is_file()) else { return Some(Ok(false)) };
    let (exe, tmp) = (crate::install::vbs_exe()?, work.join(NAME));
    if let Err(e) = fs::write(&tmp, bytes) {
        return Some(Err(format!("{NAME}: {e}")));
    }
    i18n::launch::as_user(|| {
        super::swap::recover(&exe);
        let stale = needs_update(NAME, &exe, &sha256_hex(bytes))?;
        if stale {
            apply_targets(&tmp, std::slice::from_ref(&exe), &put)?;
        }
        Ok(stale)
    })
}

/// A release may ship WinRust.exe alone (the plugins ride inside it). Once the auto-updater has put such a release in
/// (version.txt is this copy's own version), this copy replaces installed plugins that differ from the ones it carries,
/// once per version (plugins.txt). A plugin updated by hand afterwards (`update`, a dev build) is left alone.
pub(super) fn from_self(work: &Path) -> Result<String, String> {
    let own = format!("v{}", env!("CARGO_PKG_VERSION"));
    let read = |f: &str| fs::read_to_string(home().join(f)).map(|s| s.trim().to_string()).unwrap_or_default();
    let me = env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    if read("version.txt") != own || read("plugins.txt") == own || me != self_exe().canonicalize().ok() {
        return Ok(String::new());
    }
    let (mut done, mut errs) = (vec![], vec![]);
    for (name, bytes) in PAYLOAD.iter() {
        let sha = sha256_hex(bytes);
        let mut stale = vec![];
        let mut read_err = false;
        for t in targets(name) {
            match needs_update(name, &t, &sha) {
                Ok(true) => stale.push(t),
                Ok(false) => {}
                Err(e) => {
                    errs.push(e);
                    read_err = true;
                }
            }
        }
        if read_err || stale.is_empty() {
            continue;
        }
        let tmp = work.join(name);
        match fs::write(&tmp, bytes).map_err(|e| format!("{name}: {e}")).and_then(|_| apply_targets(&tmp, &stale, &put)) {
            Ok(()) => done.push(*name),
            Err(e) => errs.push(e),
        }
    }
    let widget = update_widget(work);
    match &widget {
        Some(Ok(true)) => done.push("view-bar-spotify.exe"),
        Some(Err(e)) => errs.push(e.clone()),
        _ => {}
    }
    let msg = if done.is_empty() { String::new() } else { tf!("{own}: обновлено {}", "{own}: updated {}", ar: "{own}: حُدّث {}", ja: "{own}: {} を更新しました", pt: "{own}: atualizado {}", zh: "{own}：已更新 {}", es: "{own}: actualizado {}", de: "{own}: {} aktualisiert", fr: "{own} : {} mis à jour", tr: "{own}: {} güncellendi", tw: "{own}：已更新 {}", uk: "{own}: оновлено {}", pl: "{own}: zaktualizowano {}", done.join(", ")) };
    if errs.is_empty() {
        if widget.is_some() { // else the next run looks again
            let _ = fs::write(home().join("plugins.txt"), &own); // failed files are retried on the next run
        }
        sync_arp_version(&own);
        Ok(msg)
    } else { Err(format!("{msg}; {}", errs.join("; "))) }
}

