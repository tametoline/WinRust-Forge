//! Selective (cherry-pick) single-entry revert engine for the persistent History Timeline.
//!
//! Unlike `Ctrl+Z` (which strictly pops the top of a LIFO stack), reverting an older entry here
//! ONLY reverses that specific change while leaving every newer entry completely untouched,
//! refusing to overwrite occupied targets or delete user-edited files.
use super::store::{CopyItem, EntryPayload, HistoryEntry, RecycleItem};
use crate::{exact as fs, *};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Outcome of a successful selective revert or redo, with optional refreshed payload metadata
/// (e.g. new `$I`/`$R` Recycle Bin paths or fresh Copy file stamps) so entries can toggle repeatedly.
pub(crate) struct OpDone {
    pub(crate) message: String,
    pub(crate) updated_payload: Option<EntryPayload>,
}

/// Payload posted back to the main window (`wm::HISTORY_REVERT_DONE`) once a background op finishes.
pub(crate) struct RevertResult {
    pub(crate) id: u64,
    pub(crate) is_redo: bool,
    pub(crate) outcome: Result<OpDone, String>,
}

fn path_ci_key(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

fn same_path_ci(a: &Path, b: &Path) -> bool {
    path_ci_key(a) == path_ci_key(b)
}

fn base_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string_lossy().into_owned())
}

fn fmt_io_err(path: &Path, e: &std::io::Error) -> String {
    let base = format!("{}: {e}", base_name(path));
    if e.raw_os_error().is_some_and(|c| in_use::locked_for_path(c, path))
        && let Some(lockers) = in_use::format_lock_owners(path)
    {
        return format!("{base} ({lockers})");
    }
    base
}

fn rename_one(src: &Path, dst: &Path, is_redo: bool) -> Result<OpDone, String> {
    if fs::symlink_metadata(src).is_err() {
        return Err(tf!(
            "Файл не найден (перемещён или удалён): {}",
            "Item not found (already moved or deleted): {}",
            ja: "対象が見つかりません（すでに移動または削除されています）: {}",
            base_name(src)
        ));
    }
    let case_only = same_path_ci(dst, src);
    if !case_only && fs::symlink_metadata(dst).is_ok() {
        return Err(tf!(
            "Невозможно переименовать: «{}» уже существует",
            "Cannot rename: '{}' already exists",
            ja: "変更先「{}」が既に存在するため中止しました",
            base_name(dst)
        ));
    }
    if let Some(parent) = dst.parent() && fs::symlink_metadata(parent).is_err() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    if case_only {
        std::fs::rename(fs::exact(src), fs::exact(dst)).map_err(|e| fmt_io_err(src, &e))?;
    } else {
        recycle::move_no_replace(src, dst).map_err(|e| fmt_io_err(src, &e))?;
    }
    let message = if is_redo {
        tf!(
            "Переименование повторено: {} → {}",
            "Redid rename: {} → {}",
            ja: "名前変更をやり直しました: {} → {}",
            base_name(src),
            base_name(dst)
        )
    } else {
        tf!(
            "Имя восстановлено: {} → {}",
            "Reverted rename: {} → {}",
            ja: "名前を元に戻しました: {} → {}",
            base_name(src),
            base_name(dst)
        )
    };
    Ok(OpDone { message, updated_payload: None })
}

/// Cycle-safe selective batch-rename reversal or redo: `way` is `(current_src, target_dst)` pairs.
fn rename_many_way(way: &[(PathBuf, PathBuf)], is_redo: bool) -> Result<OpDone, String> {
    if way.is_empty() {
        return Err(t!("Нет файлов для обработки", "Nothing to process", ja: "対象の項目がありません").into());
    }
    let src_keys: HashSet<String> = way.iter().map(|(src, _)| path_ci_key(src)).collect();
    for (src, dst) in way {
        if fs::symlink_metadata(src).is_err() {
            return Err(tf!(
                "Файл не найден: {}",
                "Item not found: {}",
                ja: "対象が見つかりません: {}",
                base_name(src)
            ));
        }
        let dkey = path_ci_key(dst);
        if !src_keys.contains(&dkey) && fs::symlink_metadata(dst).is_ok() {
            return Err(tf!(
                "Имя уже занято: {}",
                "Target name already exists: {}",
                ja: "変更先の名前が既に存在します: {}",
                base_name(dst)
            ));
        }
    }
    let pid = std::process::id();
    let mut staged: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::with_capacity(way.len()); // (dst, orig_src, cur_path)
    for (idx, (src, dst)) in way.iter().enumerate() {
        let needs_stage = src_keys.contains(&path_ci_key(dst));
        if needs_stage {
            let parent = src.parent().unwrap_or_else(|| Path::new("."));
            let mut tmp = parent.join(format!(".rx-hist-tmp-{pid}-{idx}"));
            let mut salt = 0u32;
            while fs::symlink_metadata(&tmp).is_ok() {
                salt += 1;
                tmp = parent.join(format!(".rx-hist-tmp-{pid}-{idx}-{salt}"));
            }
            if let Err(e) = recycle::move_no_replace(src, &tmp) {
                for (_, orig_src, cur) in staged.iter().rev() {
                    if cur != orig_src {
                        let _ = recycle::move_no_replace(cur, orig_src);
                    }
                }
                return Err(format!("{}: {e}", src.display()));
            }
            staged.push((dst.clone(), src.clone(), tmp));
        } else {
            staged.push((dst.clone(), src.clone(), src.clone()));
        }
    }
    let mut done = 0usize;
    let mut errors = Vec::new();
    for (dst, _, cur) in staged {
        match recycle::move_no_replace(&cur, &dst) {
            Ok(()) => done += 1,
            Err(e) => errors.push(format!("{}: {e}", base_name(&dst))),
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    let message = if is_redo {
        tf!(
            "Повторено переименований: {}",
            "Redid {} renames",
            ja: "{} 件の名前変更をやり直しました",
            done
        )
    } else {
        tf!(
            "Восстановлено имён: {}",
            "Reverted {} renames",
            ja: "{} 件の名前変更を元に戻しました",
            done
        )
    };
    Ok(OpDone { message, updated_payload: None })
}

fn move_way(h: HWND, way: &[(PathBuf, PathBuf)], is_redo: bool) -> Result<OpDone, String> {
    if way.is_empty() {
        return Err(t!("Нет файлов для перемещения", "Nothing to move", ja: "移動する項目がありません").into());
    }
    let mut moved = 0usize;
    let mut errors = Vec::new();
    for (src, dst) in way {
        if fs::symlink_metadata(dst).is_ok() {
            errors.push(tf!(
                "Уже существует: {}",
                "Already exists: {}",
                ja: "移動先に既に存在します: {}",
                base_name(dst)
            ));
            continue;
        }
        if fs::symlink_metadata(src).is_err() {
            errors.push(tf!(
                "Не найдено: {}",
                "Not found: {}",
                ja: "移動元のファイルが見つかりません: {}",
                base_name(src)
            ));
            continue;
        }
        let Some(parent) = dst.parent() else {
            errors.push(dst.display().to_string());
            continue;
        };
        if let Err(e) = fs::create_dir_all(parent) {
            errors.push(format!("{}: {e}", parent.display()));
            continue;
        }
        if jobs::same_volume(src, dst) {
            match recycle::move_no_replace(src, dst) {
                Ok(()) => moved += 1,
                Err(e) => errors.push(fmt_io_err(src, &e)),
            }
        } else {
            match sh::move_as(h, src, dst) {
                sh::Outcome::Done => moved += 1,
                sh::Outcome::Cancelled => {
                    return Err(t!("Отменено", "Cancelled", ja: "キャンセルされました").into());
                }
                sh::Outcome::Failed(e) => errors.push(format!("{}: {e}", base_name(dst))),
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    let message = match (is_redo, moved) {
        (false, 1) => tf!(
            "Перемещено обратно: {}",
            "Moved back: {}",
            ja: "元の場所へ戻しました: {}",
            base_name(&way[0].1)
        ),
        (false, n) => tf!(
            "Перемещено обратно: {} шт.",
            "Moved {} items back",
            ja: "{} 件を元の場所へ戻しました",
            n
        ),
        (true, 1) => tf!(
            "Перемещение повторено: {}",
            "Redid move: {}",
            ja: "移動をやり直しました: {}",
            base_name(&way[0].1)
        ),
        (true, n) => tf!(
            "Повторено перемещение: {} шт.",
            "Redid move of {} items",
            ja: "{} 件の移動をやり直しました",
            n
        ),
    };
    Ok(OpDone { message, updated_payload: None })
}

fn revert_copy(h: HWND, items: &[CopyItem]) -> Result<OpDone, String> {
    let mut to_recycle = Vec::new();
    let mut modified = Vec::new();
    for it in items {
        if fs::symlink_metadata(&it.dst).is_err() {
            continue; // already deleted
        }
        let Some(stamp) = it.stamp else {
            modified.push(base_name(&it.dst));
            continue;
        };
        if !undo::copies::unchanged_with_stamp(&it.dst, stamp) {
            modified.push(base_name(&it.dst));
            continue;
        }
        to_recycle.push(it.dst.clone());
    }
    if !modified.is_empty() {
        return Err(tf!(
            "Копия изменена после создания — не удалена: {}",
            "Skipped modified copy to protect your edits: {}",
            ja: "コピー後に変更されているため削除を中止しました: {}",
            modified.join(", ")
        ));
    }
    if to_recycle.is_empty() {
        return Ok(OpDone {
            message: t!(
                "Копия уже удалена",
                "Copied item is already gone",
                ja: "コピー先は既に削除されています"
            )
            .into(),
            updated_payload: None,
        });
    }
    let progress = jobs::Progress::new(String::new());
    let mut recycled = 0usize;
    let mut errors = Vec::new();
    for dst in &to_recycle {
        let r = sh::delete_recycle(h as _, dst, false, progress.clone());
        match r.outcome {
            sh::Outcome::Done => recycled += 1,
            sh::Outcome::Cancelled => {
                return Err(t!("Отменено", "Cancelled", ja: "キャンセルされました").into());
            }
            sh::Outcome::Failed(e) => errors.push(format!("{}: {e}", base_name(dst))),
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    let message = if recycled == 1 {
        tf!(
            "Копия отправлена в корзину: {}",
            "Moved copy to Recycle Bin: {}",
            ja: "コピーをごみ箱へ移動しました: {}",
            base_name(&to_recycle[0])
        )
    } else {
        tf!(
            "Копии отправлены в корзину: {}",
            "Moved {} copies to Recycle Bin",
            ja: "{} 件のコピーをごみ箱へ移動しました",
            recycled
        )
    };
    Ok(OpDone { message, updated_payload: None })
}

fn redo_copy(h: HWND, items: &[CopyItem]) -> Result<OpDone, String> {
    if items.is_empty() {
        return Err(t!("Нет файлов для копирования", "Nothing to copy", ja: "コピーする項目がありません").into());
    }
    let mut refreshed = Vec::with_capacity(items.len());
    let mut errors = Vec::new();
    for it in items {
        if fs::symlink_metadata(&it.src).is_err() {
            errors.push(tf!(
                "Исходный файл не найден: {}",
                "Source item not found: {}",
                ja: "コピー元が見つかりません: {}",
                base_name(&it.src)
            ));
            continue;
        }
        if fs::symlink_metadata(&it.dst).is_ok() {
            errors.push(tf!(
                "Уже существует: {}",
                "Already exists: {}",
                ja: "コピー先に既に存在します: {}",
                base_name(&it.dst)
            ));
            continue;
        }
        let Some(parent) = it.dst.parent() else {
            errors.push(it.dst.display().to_string());
            continue;
        };
        if let Err(e) = fs::create_dir_all(parent) {
            errors.push(format!("{}: {e}", parent.display()));
            continue;
        }
        let tracker = undo::copies::Tracker::default();
        match sh::tracked_copy_as(h as _, &it.src, &it.dst, Some(&tracker)) {
            sh::Outcome::Done => {
                let recs = tracker.finish(vec![(it.src.clone(), it.dst.clone())]);
                let stamp = recs.first().and_then(|r| r.stamp_pair());
                refreshed.push(CopyItem { src: it.src.clone(), dst: it.dst.clone(), stamp });
            }
            sh::Outcome::Cancelled => {
                return Err(t!("Отменено", "Cancelled", ja: "キャンセルされました").into());
            }
            sh::Outcome::Failed(e) => errors.push(format!("{}: {e}", base_name(&it.dst))),
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    let message = if refreshed.len() == 1 {
        tf!(
            "Копирование повторено: {}",
            "Redid copy: {}",
            ja: "コピーをやり直しました: {}",
            base_name(&refreshed[0].dst)
        )
    } else {
        tf!(
            "Повторено копирование: {} шт.",
            "Redid copy of {} items",
            ja: "{} 件のコピーをやり直しました",
            refreshed.len()
        )
    };
    Ok(OpDone { message, updated_payload: Some(EntryPayload::Copy(refreshed)) })
}

fn revert_recycle(items: &[RecycleItem]) -> Result<OpDone, String> {
    if items.is_empty() {
        return Err(t!("Нет файлов для восстановления", "Nothing to restore", ja: "復元する項目がありません").into());
    }
    let mut restored = 0usize;
    let mut updated = Vec::with_capacity(items.len());
    let mut errors = Vec::new();
    for it in items {
        if fs::symlink_metadata(&it.data).is_err() {
            errors.push(tf!(
                "Удалено из корзины: {}",
                "No longer in Recycle Bin: {}",
                ja: "ごみ箱から既に完全削除されています: {}",
                base_name(&it.orig)
            ));
            continue;
        }
        let rec = recycle::Item {
            info: it.info.clone(),
            data: it.data.clone(),
            orig: it.orig.clone(),
            size: it.size,
            deleted: it.deleted,
            dir: it.dir,
            icon: -1,
        };
        match recycle::restore(&rec) {
            Ok(actual_path) => {
                restored += 1;
                let mut next = it.clone();
                next.orig = actual_path;
                updated.push(next);
            }
            Err(e) => errors.push(format!("{}: {e}", base_name(&it.orig))),
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    let message = if restored == 1 {
        tf!(
            "Восстановлено из корзины: {}",
            "Restored from Recycle Bin: {}",
            ja: "ごみ箱から復元しました: {}",
            base_name(&updated[0].orig)
        )
    } else {
        tf!(
            "Восстановлено из корзины: {} шт.",
            "Restored {} items from Recycle Bin",
            ja: "{} 件をごみ箱から復元しました",
            restored
        )
    };
    Ok(OpDone { message, updated_payload: Some(EntryPayload::Recycle(updated)) })
}

fn redo_recycle(h: HWND, items: &[RecycleItem]) -> Result<OpDone, String> {
    if items.is_empty() {
        return Err(t!("Нет файлов для удаления", "Nothing to delete", ja: "削除する項目がありません").into());
    }
    let progress = jobs::Progress::new(String::new());
    let mut fresh = Vec::new();
    let mut missing_bin = Vec::new();
    let mut deleted = 0usize;
    let mut errors = Vec::new();
    for it in items {
        if fs::symlink_metadata(&it.orig).is_err() {
            errors.push(tf!(
                "Не найдено: {}",
                "Item not found: {}",
                ja: "対象が見つかりません: {}",
                base_name(&it.orig)
            ));
            continue;
        }
        let r = sh::delete_recycle(h as _, &it.orig, true, progress.clone());
        let before = fresh.len();
        for p in &r.new_paths {
            if let Some(bin) = recycle::item_for_data(p) {
                fresh.push(RecycleItem {
                    info: bin.info,
                    data: bin.data,
                    orig: bin.orig,
                    size: bin.size,
                    deleted: bin.deleted,
                    dir: bin.dir,
                });
            }
        }
        match r.outcome {
            sh::Outcome::Done => {
                deleted += 1;
                if fresh.len() == before {
                    missing_bin.push(it.orig.clone());
                }
            }
            sh::Outcome::Cancelled => {
                return Err(t!("Отменено", "Cancelled", ja: "キャンセルされました").into());
            }
            sh::Outcome::Failed(e) => errors.push(format!("{}: {e}", base_name(&it.orig))),
        }
    }
    if !missing_bin.is_empty() {
        for bin in recycle::list_for(&missing_bin) {
            fresh.push(RecycleItem {
                info: bin.info,
                data: bin.data,
                orig: bin.orig,
                size: bin.size,
                deleted: bin.deleted,
                dir: bin.dir,
            });
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    let updated_payload = (!fresh.is_empty()).then_some(EntryPayload::Recycle(fresh));
    let message = if deleted == 1 {
        tf!(
            "Снова удалено в корзину: {}",
            "Moved back to Recycle Bin: {}",
            ja: "再びごみ箱へ削除しました: {}",
            base_name(&items[0].orig)
        )
    } else {
        tf!(
            "Снова удалено в корзину: {} шт.",
            "Moved {} items back to Recycle Bin",
            ja: "{} 件を再びごみ箱へ削除しました",
            deleted
        )
    };
    Ok(OpDone { message, updated_payload })
}

fn revert_create(path: &Path, _dir: bool, size: u64, mtime_ns: Option<u128>) -> Result<OpDone, String> {
    let md = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(OpDone {
                message: t!("Уже удалено", "Already removed", ja: "既に削除されています").into(),
                updated_payload: None,
            });
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let kind = md.file_type();
    if kind.is_symlink() {
        return Err(tf!(
            "Объект стал ссылкой и не был удалён: {}",
            "Item is now a link and was not removed: {}",
            ja: "リンクになっているため削除を中止しました: {}",
            base_name(path)
        ));
    }
    if kind.is_dir() {
        let empty = fs::read_dir(path)
            .map_err(|e| format!("{}: {e}", path.display()))?
            .next()
            .is_none();
        if !empty {
            return Err(tf!(
                "Папка не пуста: {}",
                "Folder is not empty: {}",
                ja: "フォルダーが空ではないため削除を中止しました: {}",
                base_name(path)
            ));
        }
        fs::remove_dir(path).map_err(|e| format!("{}: {e}", path.display()))?;
    } else if kind.is_file() {
        let cur_mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos());
        if md.len() != size || (size != 0 && cur_mtime != mtime_ns) {
            return Err(tf!(
                "Файл был изменён после создания: {}",
                "File was modified after creation: {}",
                ja: "作成後に編集されているため削除を中止しました: {}",
                base_name(path)
            ));
        }
        fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
    } else {
        return Err(base_name(path));
    }
    Ok(OpDone {
        message: tf!(
            "Удалено созданное: {}",
            "Removed created item: {}",
            ja: "作成した項目を削除しました: {}",
            base_name(path)
        ),
        updated_payload: None,
    })
}

fn redo_create(path: &Path, dir: bool, size: u64) -> Result<OpDone, String> {
    if !dir && size > 0 {
        return Err(t!(
            "Файл из шаблона нельзя воссоздать после удаления",
            "Template file contents cannot be recreated after deletion",
            ja: "テンプレート内容を含むファイルは再作成できません"
        )
        .into());
    }
    if fs::symlink_metadata(path).is_ok() {
        return Err(tf!(
            "Уже существует: {}",
            "Already exists: {}",
            ja: "既に存在するため再作成を中止しました: {}",
            base_name(path)
        ));
    }
    if let Some(parent) = path.parent() && fs::symlink_metadata(parent).is_err() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    if dir {
        fs::create_dir(path).map_err(|e| format!("{}: {e}", path.display()))?;
    } else {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(fs::exact(path))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let mtime_ns = fs::symlink_metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    Ok(OpDone {
        message: tf!(
            "Создано снова: {}",
            "Recreated: {}",
            ja: "作成をやり直しました: {}",
            base_name(path)
        ),
        updated_payload: Some(EntryPayload::Create {
            path: path.to_path_buf(),
            dir,
            size: 0,
            mtime_ns,
        }),
    })
}

/// Executes a selective revert of `entry` only (intended to run on an STA background worker thread).
pub(crate) fn execute_revert(h: HWND, entry: &HistoryEntry) -> Result<OpDone, String> {
    if !entry.can_revert() {
        return Err(t!(
            "Эту операцию нельзя отменить",
            "This operation cannot be reverted",
            ja: "この操作は元に戻せません"
        )
        .into());
    }
    match &entry.payload {
        EntryPayload::Rename { from, to } => rename_one(to, from, false),
        EntryPayload::Renames(pairs) => {
            let way: Vec<_> = pairs.iter().map(|(f, t)| (t.clone(), f.clone())).collect();
            rename_many_way(&way, false)
        }
        EntryPayload::Move(pairs) => {
            let way: Vec<_> = pairs.iter().map(|(orig, cur)| (cur.clone(), orig.clone())).collect();
            move_way(h, &way, false)
        }
        EntryPayload::Copy(items) => revert_copy(h, items),
        EntryPayload::Recycle(items) => revert_recycle(items),
        EntryPayload::Create { path, dir, size, mtime_ns } => revert_create(path, *dir, *size, *mtime_ns),
        EntryPayload::PermanentDelete(_) => Err(t!(
            "Полное удаление нельзя отменить",
            "Permanent deletions cannot be undone",
            ja: "完全削除は元に戻せません"
        )
        .into()),
    }
}

/// Re-applies (redoes) a previously reverted `entry` only (intended to run on an STA background worker thread).
pub(crate) fn execute_redo(h: HWND, entry: &HistoryEntry) -> Result<OpDone, String> {
    if !entry.can_redo() {
        return Err(t!(
            "Эту операцию нельзя повторить",
            "This operation cannot be redone",
            ja: "この操作はやり直せません"
        )
        .into());
    }
    match &entry.payload {
        EntryPayload::Rename { from, to } => rename_one(from, to, true),
        EntryPayload::Renames(pairs) => rename_many_way(pairs, true),
        EntryPayload::Move(pairs) => move_way(h, pairs, true),
        EntryPayload::Copy(items) => redo_copy(h, items),
        EntryPayload::Recycle(items) => redo_recycle(h, items),
        EntryPayload::Create { path, dir, size, .. } => redo_create(path, *dir, *size),
        EntryPayload::PermanentDelete(_) => Err(t!(
            "Полное удаление нельзя повторить",
            "Permanent deletions cannot be redone",
            ja: "完全削除はやり直せません"
        )
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::store::{OpKind, build_entry};

    #[test]
    fn selective_revert_undoes_older_entry_without_touching_newer_entry() {
        let root = std::env::temp_dir().join(format!("rx-history-selective-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // Older op #1: rename alpha.txt -> alpha_renamed.txt
        let a_old = root.join("alpha.txt");
        let a_new = root.join("alpha_renamed.txt");
        std::fs::write(&a_new, "alpha").unwrap();
        let entry_old = build_entry(OpKind::Rename, EntryPayload::Rename { from: a_old.clone(), to: a_new.clone() });

        // Newer op #2: rename beta.txt -> beta_renamed.txt
        let b_old = root.join("beta.txt");
        let b_new = root.join("beta_renamed.txt");
        std::fs::write(&b_new, "beta").unwrap();
        let _entry_new = build_entry(OpKind::Rename, EntryPayload::Rename { from: b_old.clone(), to: b_new.clone() });

        // Cherry-pick revert ONLY older entry #1
        execute_revert(ptr::null_mut(), &entry_old).expect("older rename should revert");
        assert!(a_old.exists() && !a_new.exists(), "older entry reverted");
        assert!(b_new.exists() && !b_old.exists(), "newer entry MUST remain untouched");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn selective_revert_refuses_to_overwrite_existing_target_or_edited_file() {
        let root = std::env::temp_dir().join(format!("rx-history-protect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // Collision on rename revert
        let from = root.join("orig.txt");
        let to = root.join("renamed.txt");
        std::fs::write(&from, "new content").unwrap();
        std::fs::write(&to, "old content").unwrap();
        let entry = build_entry(OpKind::Rename, EntryPayload::Rename { from: from.clone(), to: to.clone() });
        assert!(execute_revert(ptr::null_mut(), &entry).is_err());
        assert_eq!(std::fs::read_to_string(&from).unwrap(), "new content");

        // Refuses to remove a created file that was subsequently edited
        let created = root.join("notes.txt");
        std::fs::write(&created, "user typed something").unwrap();
        let create_entry = build_entry(
            OpKind::Create,
            EntryPayload::Create { path: created.clone(), dir: false, size: 0, mtime_ns: None },
        );
        assert!(execute_revert(ptr::null_mut(), &create_entry).is_err());
        assert!(created.exists());

        // Refuses to remove a non-empty created folder
        let folder = root.join("NewFolder");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("keep.txt"), "data").unwrap();
        let dir_entry = build_entry(
            OpKind::Create,
            EntryPayload::Create { path: folder.clone(), dir: true, size: 0, mtime_ns: None },
        );
        assert!(execute_revert(ptr::null_mut(), &dir_entry).is_err());
        assert!(folder.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn selective_batch_rename_handles_swaps_cleanly() {
        let root = std::env::temp_dir().join(format!("rx-history-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let a = root.join("a.txt");
        let b = root.join("b.txt");
        // After a swap, a holds "was_b" and b holds "was_a"
        std::fs::write(&a, "was_b").unwrap();
        std::fs::write(&b, "was_a").unwrap();
        let entry = build_entry(
            OpKind::BatchRename,
            EntryPayload::Renames(vec![(a.clone(), b.clone()), (b.clone(), a.clone())]),
        );
        execute_revert(ptr::null_mut(), &entry).expect("cyclic swap should revert cleanly");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "was_a");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "was_b");

        let mut reverted = entry.clone();
        reverted.reverted = true;
        execute_redo(ptr::null_mut(), &reverted).expect("cyclic swap should redo cleanly");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "was_b");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "was_a");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn selective_revert_and_redo_toggle_repeatedly_for_rename_move_and_create() {
        let root = std::env::temp_dir().join(format!("rx-history-redo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir_a = root.join("dir_a");
        let dir_b = root.join("dir_b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        // 1. Rename revert -> redo -> revert
        let r_from = dir_a.join("old.txt");
        let r_to = dir_a.join("new.txt");
        std::fs::write(&r_to, "hello").unwrap();
        let mut r_entry = build_entry(OpKind::Rename, EntryPayload::Rename { from: r_from.clone(), to: r_to.clone() });
        execute_revert(ptr::null_mut(), &r_entry).unwrap();
        assert!(r_from.exists() && !r_to.exists());
        r_entry.reverted = true;
        assert!(r_entry.can_redo());
        execute_redo(ptr::null_mut(), &r_entry).unwrap();
        assert!(r_to.exists() && !r_from.exists());
        r_entry.reverted = false;
        execute_revert(ptr::null_mut(), &r_entry).unwrap();
        assert!(r_from.exists() && !r_to.exists());

        // 2. Move revert -> redo (while refusing overwrite if destination gets occupied)
        let m_orig = dir_a.join("moved.txt");
        let m_cur = dir_b.join("moved.txt");
        std::fs::write(&m_cur, "payload").unwrap();
        let mut m_entry = build_entry(OpKind::Move, EntryPayload::Move(vec![(m_orig.clone(), m_cur.clone())]));
        execute_revert(ptr::null_mut(), &m_entry).unwrap();
        assert!(m_orig.exists() && !m_cur.exists());
        m_entry.reverted = true;
        // Occupy m_cur -> redo must refuse to overwrite
        std::fs::write(&m_cur, "blocker").unwrap();
        assert!(execute_redo(ptr::null_mut(), &m_entry).is_err());
        assert_eq!(std::fs::read_to_string(&m_cur).unwrap(), "blocker");
        std::fs::remove_file(&m_cur).unwrap();
        // Now redo succeeds
        execute_redo(ptr::null_mut(), &m_entry).unwrap();
        assert!(m_cur.exists() && !m_orig.exists());

        // 3. Create (empty file & folder) revert -> redo -> revert
        let c_file = dir_a.join("blank.txt");
        std::fs::write(&c_file, "").unwrap();
        let mut c_entry = build_entry(OpKind::Create, EntryPayload::Create { path: c_file.clone(), dir: false, size: 0, mtime_ns: None });
        execute_revert(ptr::null_mut(), &c_entry).unwrap();
        assert!(!c_file.exists());
        c_entry.reverted = true;
        assert!(c_entry.can_redo());
        let done = execute_redo(ptr::null_mut(), &c_entry).unwrap();
        assert!(c_file.exists());
        if let Some(p) = done.updated_payload { c_entry.payload = p; }
        c_entry.reverted = false;
        execute_revert(ptr::null_mut(), &c_entry).unwrap();
        assert!(!c_file.exists());

        // 4. Non-empty template Create is not redoable once reverted
        let mut tpl = build_entry(OpKind::Create, EntryPayload::Create { path: dir_a.join("doc.docx"), dir: false, size: 4096, mtime_ns: None });
        tpl.reverted = true;
        assert!(!tpl.can_redo());
        assert!(execute_redo(ptr::null_mut(), &tpl).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }
}
