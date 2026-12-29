//! Install/uninstall implementations for WinRust-Forge's three standalone apps (`rust-explorer-app`, `photoview`, `player`).
//! Uses pure Win32 Registry APIs and COM shortcuts (no `reg.exe import`, no `powershell.exe`).
use super::*;
use winrust_common::assoc::{PLAYER_APP, PLAYER_EXTS, PLAYER_PROG, PV_APP, PV_EXTS, PV_PROG};

pub(crate) fn files_dir() -> PathBuf {
    program_files().join("winrust-files")
}

pub(crate) const FILES_EXE: &str = "rs-files.exe";

pub(crate) fn files_install() -> Result<(), String> {
    with_payload(&["rust-explorer.exe"], |d| {
        let dst = files_dir().join(FILES_EXE);
        i18n::proc::kill_exe(&dst);
        fs::create_dir_all(files_dir()).map_err(|e| e.to_string())?;
        put(&d.join("rust-explorer.exe"), &dst)?;
        soft("WinRust Explorer", shortcut(&start_lnk("WinRust Explorer"), &dst, ""));
        Ok(())
    })?;
    if default_filer_wanted() {
        soft("Default file manager", enable_default_filer());
    }
    sync_default_filer_ui();
    Ok(())
}

pub(crate) fn files_uninstall() -> Result<(), String> {
    disable_default_filer()?;
    tool_remove("rust-explorer-app");
    sync_default_filer_ui();
    Ok(())
}

fn register_file_viewer(
    exe: &Path,
    prog: &str,
    type_label: &str,
    app_name: &str,
    app_desc: &str,
    cap_subkey: &str,
    exts: &[&str],
) -> Result<(), String> {
    let exe_s = exe.display().to_string();
    let prog_key = format!(r"HKLM\SOFTWARE\Classes\{prog}");
    reg_add_str(&prog_key, "", type_label)?;
    reg_add_str(&format!(r"{prog_key}\shell\open\command"), "", &format!("\"{exe_s}\" \"%1\""))?;
    let cap_key = format!(r"HKLM\{cap_subkey}");
    reg_add_str(&cap_key, "ApplicationName", app_name)?;
    reg_add_str(&cap_key, "ApplicationDescription", app_desc)?;
    let assoc_key = format!(r"{cap_key}\FileAssociations");
    for e in exts {
        reg_add_str(&assoc_key, &format!(".{e}"), prog)?;
        reg_add_str(&format!(r"HKLM\SOFTWARE\Classes\.{e}\OpenWithProgids"), prog, "")?;
    }
    reg_add_str(r"HKLM\SOFTWARE\RegisteredApplications", app_name, cap_subkey)
}

/// "Open with" entry and Default apps entry for PhotoView (pure Win32 Registry API).
pub(crate) fn pv_install() -> Result<(), String> {
    tool_install("photoview.exe", &pv_dir(), Some("Photo viewer"))?;
    register_file_viewer(
        &pv_dir().join("photoview.exe"),
        PV_PROG,
        "Picture",
        PV_APP,
        "Fast picture viewer",
        r"SOFTWARE\WinRust\PhotoView\Capabilities",
        &PV_EXTS,
    )
}

pub(crate) fn pv_uninstall() -> Result<(), String> {
    for e in PV_EXTS {
        let _ = reg_del_val(&format!(r"HKLM\SOFTWARE\Classes\.{e}\OpenWithProgids"), PV_PROG);
    }
    let _ = reg_del_val(r"HKLM\SOFTWARE\RegisteredApplications", PV_APP);
    let _ = reg_del_tree(&format!(r"HKLM\SOFTWARE\Classes\{PV_PROG}"));
    let _ = reg_del_tree(r"HKLM\SOFTWARE\WinRust\PhotoView");
    tool_remove("photoview");
    Ok(())
}

/// Standalone Media Player: Start menu shortcut + "Open with" / Default apps entries (pure Win32 Registry API).
pub(crate) fn pl_install() -> Result<(), String> {
    tool_install("player.exe", &pl_dir(), Some("WinRust Player"))?;
    register_file_viewer(
        &pl_dir().join("player.exe"),
        PLAYER_PROG,
        "Media file",
        PLAYER_APP,
        "Fast audio and video player",
        r"SOFTWARE\WinRust\Player\Capabilities",
        &PLAYER_EXTS,
    )
}

pub(crate) fn pl_uninstall() -> Result<(), String> {
    for e in PLAYER_EXTS {
        let _ = reg_del_val(&format!(r"HKLM\SOFTWARE\Classes\.{e}\OpenWithProgids"), PLAYER_PROG);
    }
    let _ = reg_del_val(r"HKLM\SOFTWARE\RegisteredApplications", PLAYER_APP);
    let _ = reg_del_tree(&format!(r"HKLM\SOFTWARE\Classes\{PLAYER_PROG}"));
    let _ = reg_del_tree(r"HKLM\SOFTWARE\WinRust\Player");
    tool_remove("player");
    Ok(())
}
