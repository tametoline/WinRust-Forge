//! Decide file-name conflicts before submitting a copy batch (Replace, Keep both with numbering, or Skip).
use super::*;
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Resolution {
    Replace,
    KeepBoth,
    Skip,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CopyPlanItem {
    pub(crate) source: PathBuf,
    /// `Some(name)` when copying under a free numbered name (e.g. `"photo (2).png"`).
    pub(crate) rename_to: Option<String>,
    /// True when overwriting an existing destination file was explicitly confirmed by the user.
    pub(crate) replace: bool,
}

pub(super) fn regular(m: &fs::Metadata) -> bool {
    m.is_file() && !m.file_type().is_symlink()
}

#[cfg(test)]
pub(super) fn local(from: &[PathBuf], to: &Path) -> Option<Vec<bool>> {
    local_with_self(from, to, false)
}

/// Checks flat regular-file name collisions in `to`. When `include_self` is true (drag-and-drop), dropping a file
/// onto its own folder also flags a collision so the user can choose between keeping the file as-is or making a `(2)` copy.
pub(super) fn local_with_self(from: &[PathBuf], to: &Path, include_self: bool) -> Option<Vec<bool>> {
    let mut seen = HashSet::with_capacity(from.len());
    let mut taken = Vec::with_capacity(from.len());
    for p in from {
        let name = p.file_name()?;
        if !seen.insert(name.to_string_lossy().to_lowercase()) { return None; } // intra-batch collision: leave to the Shell
        if !p.is_absolute() || !regular(&fs::symlink_metadata(p).ok()?) { return None; } // e.g. a folder merge is the Shell's decision
        let dst = to.join(name);
        taken.push(match fs::symlink_metadata(&dst) {
            Ok(m) if regular(&m) && !jobs::is_itself(p, &dst) => true,
            Ok(m) if regular(&m) && include_self => true,
            Ok(_) => return None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => return None,
        });
    }
    Some(taken)
}

/// Return the indexes to copy in source order (used for portable MTP targets). None aborts the whole batch.
pub(super) fn select(taken: &[bool], mut ask: impl FnMut(usize) -> Result<Option<(bool, bool)>, String>) -> Result<Option<Vec<usize>>, String> {
    let mut all = None;
    let mut keep = Vec::new();
    for (i, &clash) in taken.iter().enumerate() {
        if clash && !match all {
            Some(copy) => copy,
            None => {
                let Some((copy, remaining)) = ask(i)? else { return Ok(None) };
                if remaining { all = Some(copy); }
                copy
            }
        } { continue; }
        keep.push(i);
    }
    Ok(Some(keep))
}

/// Builds a per-file copy plan from user decisions (`Replace` / `KeepBoth` / `Skip`). Returns `Ok(None)` on Cancel.
pub(super) fn resolve_plan(
    from: &[PathBuf],
    to: &Path,
    taken: &[bool],
    mut ask: impl FnMut(usize, &str) -> Result<Option<(Resolution, bool)>, String>,
) -> Result<Option<Vec<CopyPlanItem>>, String> {
    let mut all = None;
    let mut reserved = HashSet::new();
    let mut plan = Vec::with_capacity(from.len());
    for (i, &clash) in taken.iter().enumerate() {
        let src = &from[i];
        if !clash {
            plan.push(CopyPlanItem { source: src.clone(), rename_to: None, replace: false });
            continue;
        }
        let orig_name = src.file_name().ok_or_else(|| "missing file name".to_string())?.to_string_lossy();
        let mut probe = reserved.clone();
        let numbered_path = jobs::free_name_beside(to, &orig_name, false, &mut probe);
        let numbered = numbered_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| orig_name.to_string());
        let choice = match all {
            Some(res) => res,
            None => {
                let Some((res, remaining)) = ask(i, &numbered)? else { return Ok(None) };
                if remaining { all = Some(res); }
                res
            }
        };
        match choice {
            Resolution::Replace => {
                let dst = to.join(&*orig_name);
                if !jobs::is_itself(src, &dst) {
                    plan.push(CopyPlanItem { source: src.clone(), rename_to: None, replace: true });
                }
            }
            Resolution::KeepBoth => {
                reserved.insert(numbered.to_lowercase());
                plan.push(CopyPlanItem { source: src.clone(), rename_to: Some(numbered), replace: false });
            }
            Resolution::Skip => {}
        }
    }
    Ok(Some(plan))
}

/// Prompts for each conflicting regular file in `paths` with Replace / Keep both (numbered) / Skip.
pub(super) fn prompt_plan(h: HWND, paths: &[PathBuf], dir: &Path, taken: &[bool]) -> Result<Option<Vec<CopyPlanItem>>, String> {
    let multi = taken.iter().filter(|&&t| t).count() > 1;
    resolve_plan(paths, dir, taken, |i, numbered| {
        let p = &paths[i];
        let target = dir.join(p.file_name().expect("preflight requires file names"));
        ask_resolution(h, p, &target, numbered, multi)
    })
}

/// Prompts for portable device copy conflicts (Skip / Replace).
pub(super) fn prompt(h: HWND, paths: &[PathBuf], dir: &Path, taken: &[bool]) -> Result<Option<Vec<usize>>, String> {
    select(taken, |i| {
        let p = &paths[i];
        ask_portable(h, p, &dir.join(p.file_name().expect("preflight requires file names")))
    })
}

fn ask_resolution(h: HWND, source: &Path, target: &Path, numbered: &str, multi: bool) -> Result<Option<(Resolution, bool)>, String> {
    let replace = t!(
        "Заменить", "Replace",
        ar: "استبدال", ja: "上書きする", pt: "Substituir", zh: "替换", cs: "Nahradit",
        es: "Reemplazar", de: "Ersetzen", fr: "Remplacer", tr: "Değiştir", tw: "取代",
        ko: "바꾸기", uk: "Замінити", pl: "Zastąp"
    );
    let keep_both = tf!(
        "Сохранить оба ({})", "Keep both ({})",
        ar: "الاحتفاظ بكليهما ({})", ja: "番号を付けて両方残す（{}）", pt: "Manter ambos ({})",
        zh: "保留两者（{}）", cs: "Ponechat oba ({})", es: "Mantener ambos ({})",
        de: "Beide behalten ({})", fr: "Conserver les deux ({})", tr: "İkisini de koru ({})",
        tw: "保留兩者（{}）", ko: "둘 다 유지 ({})", uk: "Зберегти обидва ({})", pl: "Zachowaj oba ({})",
        numbered
    );
    let skip = t!(
        "Пропустить", "Skip",
        ar: "تخطي", ja: "スキップ", pt: "Ignorar", zh: "跳过", cs: "Přeskočit",
        es: "Omitir", de: "Überspringen", fr: "Ignorer", tr: "Atla", tw: "略過",
        ko: "건너뛰기", uk: "Пропустити", pl: "Pomiń"
    );
    let verify = multi.then(|| t!(
        "Применить ко всем оставшимся конфликтам", "Apply to all remaining conflicts",
        ar: "تطبيق على كل التعارضات المتبقية", ja: "残りの競合すべてに適用", pt: "Aplicar a todos os conflitos restantes",
        zh: "应用于所有剩余冲突", cs: "Použít pro všechny zbývající konflikty", es: "Aplicar a todos los conflictos restantes",
        de: "Auf alle verbleibenden Konflikte anwenden", fr: "Appliquer à tous les conflits restants",
        tr: "Kalan tüm çakışmalara uygula", tw: "套用至所有剩餘衝突", ko: "남은 모든 충돌에 적용",
        uk: "Застосувати до всіх решти конфліктів", pl: "Zastosuj do wszystkich pozostałych konfliktów"
    ));
    let title = t!(
        "Файл уже существует", "File already exists",
        ar: "الملف موجود مسبقًا", ja: "同名のファイルが既に存在します", pt: "O arquivo já existe",
        zh: "文件已存在", cs: "Soubor již existuje", es: "El archivo ya existe",
        de: "Datei ist bereits vorhanden", fr: "Le fichier existe déjà", tr: "Dosya zaten var",
        tw: "檔案已存在", ko: "파일이 이미 있습니다", uk: "Файл уже існує", pl: "Plik już istnieje"
    );
    let info = format!("{}\n→ {}", source.display(), target.display());
    let labels = [replace, keep_both.as_str(), skip];
    let (id, all) = task_dialog::choose(h, "WinRust Explorer", title, &info, &labels, verify, None)?;
    let choices = [Resolution::Replace, Resolution::KeepBoth, Resolution::Skip];
    Ok((id - task_dialog::FIRST_ID).try_into().ok().and_then(|i: usize| choices.get(i).copied()).map(|r| (r, all)))
}

fn ask_portable(h: HWND, source: &Path, target: &Path) -> Result<Option<(bool, bool)>, String> {
    let labels = [
        t!("Пропустить", "Skip", ar: "تخطي", ja: "スキップ", pt: "Ignorar", zh: "跳过", cs: "Přeskočit", es: "Omitir", de: "Überspringen", fr: "Ignorer", tr: "Atla", tw: "略過", ko: "건너뛰기", uk: "Пропустити", pl: "Pomiń"),
        t!("Заменить", "Replace", ar: "استبدال", ja: "上書きする", pt: "Substituir", zh: "替换", cs: "Nahradit", es: "Reemplazar", de: "Ersetzen", fr: "Remplacer", tr: "Değiştir", tw: "取代", ko: "바꾸기", uk: "Замінити", pl: "Zastąp"),
    ];
    let verify = t!("Применить ко всем оставшимся конфликтам", "Apply to all remaining conflicts", ar: "تطبيق على كل التعارضات المتبقية", ja: "残りの競合すべてに適用", pt: "Aplicar a todos os conflitos restantes", zh: "应用于所有剩余冲突", cs: "Použít pro všechny zbývající konflikty", es: "Aplicar a todos los conflictos restantes", de: "Auf alle verbleibenden Konflikte anwenden", fr: "Appliquer à tous les conflits restants", tr: "Kalan tüm çakışmalara uygula", tw: "套用至所有剩餘衝突", ko: "남은 모든 충돌에 적용", uk: "Застосувати до всіх решти конфліктів", pl: "Zastosuj do wszystkich pozostałych konfliktów");
    let title = t!("Файл уже существует", "File already exists", ar: "الملف موجود مسبقًا", ja: "同名のファイルが既に存在します", pt: "O arquivo já existe", zh: "文件已存在", cs: "Soubor již existuje", es: "El archivo ya existe", de: "Datei ist bereits vorhanden", fr: "Le fichier existe déjà", tr: "Dosya zaten var", tw: "檔案已存在", ko: "파일이 이미 있습니다", uk: "Файл уже існує", pl: "Plik już istnieje");
    let info = format!("{}\n→ {}", source.display(), target.display());
    let (id, all) = task_dialog::choose(h, "WinRust Explorer", title, &info, &labels, Some(verify), None)?;
    Ok((id - task_dialog::FIRST_ID).try_into().ok().and_then(|i: usize| [false, true].get(i).copied()).map(|copy| (copy, all)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_every_decision_before_copying_any_file() {
        // The same flat fixture through the filesystem and Shell folder paths. No global clipboard or explorer window.
        let base = env::temp_dir().join(format!("winrust-copy-conflicts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir(&base).unwrap(); // never reuse or clear a directory from a prior run
        let dest = base.join("Destination");
        fs::create_dir(&dest).unwrap();
        let files = [base.join("cover.txt"), base.join("cover.log")];
        for p in &files { fs::write(p, "new").unwrap(); }
        let old = dest.join("cover.log");
        fs::write(&old, "old").unwrap();
        let flags = local(&files, &dest);
        let shell = sh::test_provider_conflicts(&dest, &files);
        let unknown = local(&[files[1].clone(), base.join("missing")], &dest);
        let old_bytes = fs::read(&old).unwrap();
        for p in files.iter().chain([&old]) { fs::remove_file(p).unwrap(); }
        fs::remove_dir(&dest).unwrap();
        fs::remove_dir(&base).unwrap();
        assert_eq!(flags, Some(vec![false, true]));
        assert_eq!(shell, flags);
        assert_eq!(unknown, None); // unavailable source must defer, not prompt about the partial set
        assert_eq!(old_bytes, b"old");
        let taken = [false, true, true, false, true];
        for (choice, expected) in [(false, vec![0, 3]), (true, vec![0, 1, 2, 3, 4])] {
            assert_eq!(select(&taken, |i| { assert_eq!(i, 1); Ok(Some((choice, true))) }).unwrap(), Some(expected));
        }
        assert_eq!(select(&taken, |i| Ok(Some((i == 2, false)))).unwrap(), Some(vec![0, 2, 3]));
        assert_eq!(select(&taken, |i| Ok((i != 4).then_some((true, false)))).unwrap(), None);
    }

    #[test]
    fn resolve_plan_supports_replace_keep_both_numbering_skip_and_same_folder_safety() {
        let base = env::temp_dir().join(format!("winrust-copy-plan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (src, dst) = (base.join("src"), base.join("dst"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();

        let (a, b, c) = (src.join("a.png"), src.join("b.png"), src.join("c.png"));
        for p in [&a, &b, &c] { fs::write(p, "src").unwrap(); }
        fs::write(dst.join("a.png"), "existing-a").unwrap();
        fs::write(dst.join("b.png"), "existing-b").unwrap();

        let files = [a.clone(), b.clone(), c.clone()];
        let taken = local(&files, &dst).expect("local conflict flags");
        assert_eq!(taken, vec![true, true, false]);

        // Replace a.png, KeepBoth for b.png -> b (2).png, normal copy for c.png.
        let plan = resolve_plan(&files, &dst, &taken, |i, numbered| match i {
            0 => {
                assert_eq!(numbered, "a (2).png");
                Ok(Some((Resolution::Replace, false)))
            }
            1 => {
                assert_eq!(numbered, "b (2).png");
                Ok(Some((Resolution::KeepBoth, false)))
            }
            _ => panic!("unexpected prompt for non-conflicting index {i}"),
        }).unwrap().expect("plan");
        assert_eq!(plan, vec![
            CopyPlanItem { source: a.clone(), rename_to: None, replace: true },
            CopyPlanItem { source: b.clone(), rename_to: Some("b (2).png".into()), replace: false },
            CopyPlanItem { source: c.clone(), rename_to: None, replace: false },
        ]);

        // Apply-to-all Skip leaves only non-conflicting c.png.
        let skipped = resolve_plan(&files, &dst, &taken, |i, _| {
            assert_eq!(i, 0);
            Ok(Some((Resolution::Skip, true)))
        }).unwrap().expect("skipped plan");
        assert_eq!(skipped, vec![CopyPlanItem { source: c.clone(), rename_to: None, replace: false }]);

        // Same-folder drop (`include_self = true`): Replace is a safe no-op (never overwrites itself or forces (2)),
        // while KeepBoth explicitly chooses `a (2).png`.
        let self_taken = local_with_self(std::slice::from_ref(&a), &src, true).expect("self conflict");
        assert_eq!(self_taken, vec![true]);
        let keep_orig = resolve_plan(std::slice::from_ref(&a), &src, &self_taken, |_, numbered| {
            assert_eq!(numbered, "a (2).png");
            Ok(Some((Resolution::Replace, false)))
        }).unwrap().expect("self replace plan");
        assert!(keep_orig.is_empty(), "replacing a file with itself must be a safe no-op");
        let make_copy = resolve_plan(std::slice::from_ref(&a), &src, &self_taken, |_, numbered| {
            assert_eq!(numbered, "a (2).png");
            Ok(Some((Resolution::KeepBoth, false)))
        }).unwrap().expect("self keep-both plan");
        assert_eq!(make_copy, vec![CopyPlanItem { source: a, rename_to: Some("a (2).png".into()), replace: false }]);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn intra_batch_duplicate_filenames_defer_to_shell() {
        let base = env::temp_dir().join(format!("winrust-copy-conflicts-dup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (a, b, dest) = (base.join("a"), base.join("b"), base.join("dest"));
        for dir in [&a, &b, &dest] { fs::create_dir_all(dir).unwrap(); }
        let (first, second) = (a.join("notes.txt"), b.join("NOTES.TXT"));
        fs::write(&first, "1").unwrap();
        fs::write(&second, "2").unwrap();
        assert_eq!(local(&[first.clone(), second.clone()], &dest), None);
        fs::write(dest.join("notes.txt"), "old").unwrap();
        assert_eq!(local(&[first, second], &dest), None);
        let _ = fs::remove_dir_all(&base);
    }
}
