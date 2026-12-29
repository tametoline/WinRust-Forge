//! Standalone app installers for WinRust-Forge (`rust-explorer-app`, `photoview`, `player`).
use crate::*;
use super::owned;

mod apps;
mod default_filer;

pub(crate) use apps::*;
pub(crate) use default_filer::{
    default_filer_active, default_filer_leftovers, default_filer_registered, default_filer_wanted,
    disable_default_filer, enable_default_filer, set_default_filer, sync_default_filer_ui,
};

pub(crate) fn pv_dir() -> PathBuf {
    program_files().join("photoview")
}

pub(crate) fn pl_dir() -> PathBuf {
    program_files().join("player")
}

/// Copies `exe` out of the payload into `dir` and creates the optional Start Menu shortcut via native Win32 COM.
pub(crate) fn tool_install(exe: &str, dir: &Path, lnk: Option<&str>) -> Result<(), String> {
    with_payload(&[exe], |d| {
        let dst = dir.join(exe);
        i18n::proc::kill_exe(&dst);
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        put(&d.join(exe), &dst)?;
        if let Some(n) = lnk {
            soft(&tf!("ярлык «{n}» в меню Пуск не создан, поиск его не увидит", "Start menu shortcut '{n}' was not created, search will not find it", ar: "لم يُنشأ اختصار قائمة ابدأ '{n}'، فلن يجده البحث", ja: "スタート メニューのショートカット '{n}' を作成できませんでした。検索で見つかりません", pt: "O atalho '{n}' do menu Iniciar não foi criado; a pesquisa não o encontrará", zh: "开始菜单快捷方式「{n}」未创建，搜索将找不到它", es: "no se creó el acceso directo «{n}» del menú Inicio; la búsqueda no lo encontrará", de: "Die Startmenü-Verknüpfung „{n}“ wurde nicht erstellt, die Suche findet sie nicht", fr: "le raccourci « {n} » du menu Démarrer n’a pas été créé ; il ne sera pas trouvé par la recherche", tr: "Başlat menüsünde '{n}' kısayolu oluşturulamadı; aramada görünmeyecek", tw: "未建立「開始」功能表捷徑「{n}」，搜尋將找不到它", uk: "ярлик «{n}» у меню «Пуск» не створено, пошук його не побачить", pl: "nie utworzono skrótu „{n}” w menu Start, wyszukiwanie go nie znajdzie"), shortcut(&start_lnk(n), &dst, ""));
        }
        Ok(())
    })
}

/// The installed files belonging to `name`, used for leftover detection and clean removal.
pub(crate) fn tool_files(name: &str) -> Result<Vec<PathBuf>, String> {
    let exes = i18n::install::component_exe_paths(name);
    let Some(dir) = exes.first().and_then(|p| p.parent()) else { return Ok(vec![]) };
    if !owned::plain_dir(dir)? { return Ok(vec![]); }
    let files: Vec<_> = exes.iter().flat_map(|exe| crate::update::target_files(exe)).collect();
    Ok(files)
}

/// Checks if the Start Menu shortcut for `name` exists and points to our exe (via native COM, no PowerShell).
pub(crate) fn tool_link(name: &str) -> Option<PathBuf> {
    let label = match name {
        "rust-explorer-app" => "WinRust Explorer",
        "photoview" => "Photo viewer",
        "player" => "WinRust Player",
        _ => return None,
    };
    let link = start_lnk(label);
    if !link.is_file() { return None; }
    let exe = i18n::install::component_exe_paths(name).into_iter().next()?;
    let target = shortcut_target(&link)?;
    target.to_string_lossy().eq_ignore_ascii_case(&exe.to_string_lossy()).then_some(link)
}

pub(crate) fn tool_remove(name: &str) {
    if let Some(link) = tool_link(name) {
        soft(name, owned::remove_file(&link));
    }
    let files = match tool_files(name) {
        Ok(files) => files,
        Err(e) => return soft(name, Err(e)),
    };
    let Some(dir) = files.first().and_then(|p| p.parent()) else { return };
    for exe in i18n::install::component_exe_paths(name) {
        i18n::proc::kill_exe(&exe);
    }
    soft(name, owned::remove(dir, &files));
}
