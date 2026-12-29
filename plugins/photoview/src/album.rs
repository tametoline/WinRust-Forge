use std::{ffi::OsStr, os::windows::ffi::OsStrExt, path::{Path, PathBuf}};
use winrust_common::files::name_key;

pub(super) fn pictures(dir: &Path) -> Vec<PathBuf> {
    use std::os::windows::fs::FileTypeExt;

    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    sorted(entries.filter_map(|entry| {
        let kind = entry.file_type().ok()?;
        let path = entry.path();
        ((kind.is_file() || kind.is_symlink_file()) && crate::is_pic(&path)).then_some(path)
    }))
}

fn sorted(files: impl Iterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut keyed: Vec<_> = files.map(|p| (p.file_name().map(|n| name_key(&n.to_string_lossy())), p)).collect();
    // Compare exact filename UTF-16 only when the Windows keys tie.
    keyed.sort_unstable_by(|(ka, a), (kb, b)| ka.cmp(kb).then_with(|| a.file_name().unwrap_or_default().encode_wide().cmp(b.file_name().unwrap_or_default().encode_wide())));
    keyed.into_iter().map(|(_, p)| p).collect()
}

pub(super) fn index_of(files: &[PathBuf], path: &OsStr) -> Option<usize> {
    // Case-sensitive folders can contain two names Windows sorts as equal.
    files.iter().position(|p| p.as_os_str() == path)
        .or_else(|| files.iter().position(|p| p.as_os_str().eq_ignore_ascii_case(path)))
}

/// Parses a newline-delimited list of picture paths while preserving the caller's exact order.
pub(super) fn parse_order(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .filter(|p| crate::is_pic(p))
        .collect()
}

/// Only delete auto-generated order handoff files placed in `%LOCALAPPDATA%\WinRust\photoview-order`
/// (or legacy `%TEMP%`) by `rust-explorer`.
pub(super) fn should_cleanup_order(path: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_string();
    let Some(parent) = path.parent() else { return false };
    let parent_norm = norm(parent);
    let in_local_cache = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(|base| PathBuf::from(base).join("WinRust").join("photoview-order"))
        .is_some_and(|dir| parent_norm.eq_ignore_ascii_case(&norm(&dir)));
    let in_temp = parent_norm.eq_ignore_ascii_case(&norm(&std::env::temp_dir()));
    let named = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("winrust-pv-order-"));
    (in_local_cache || in_temp) && named
}

/// Reads an ordered picture list written by `rust-explorer` (`--order <file>`).
pub(super) fn read_order(path: &Path) -> Option<Vec<PathBuf>> {
    let text = std::fs::read_to_string(path).ok();
    if should_cleanup_order(path) {
        let _ = std::fs::remove_file(path);
    }
    let files = parse_order(&text?);
    (!files.is_empty()).then_some(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_album_skips_folders_named_like_pictures() {
        let dir = std::env::temp_dir().join(format!("photoview-album-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir(dir.join("2.jpg")).unwrap();
        for name in ["10.PNG", "1.jpg", "notes.txt"] {
            std::fs::write(dir.join(name), []).unwrap();
        }
        let files = pictures(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(files, [dir.join("1.jpg"), dir.join("10.PNG")]);
    }

    #[test]
    fn navigation_uses_the_folders_natural_name_order() {
        for expected in [["1.png", "2.png", "10.png"], ["été 02.jpg", "été 2.jpg", "été 10.jpg"]] {
            let files = sorted([expected[2], expected[0], expected[1]].into_iter().map(PathBuf::from));
            assert_eq!(files, expected.map(PathBuf::from));
        }

        let equal_keys = sorted(["photo2.JPG", "Photo2.jpg"].into_iter().map(PathBuf::from));
        assert_eq!(equal_keys, ["Photo2.jpg", "photo2.JPG"].map(PathBuf::from));
        assert_eq!(index_of(&equal_keys, OsStr::new("photo2.JPG")), Some(1));
        assert_eq!(index_of(&equal_keys, OsStr::new("PHOTO2.jpg")), Some(0));
    }

    #[test]
    fn parse_order_preserves_custom_sort_and_skips_blank_or_non_picture_lines() {
        let raw = "C:\\Photos\\z_new.png\r\n\r\nC:\\Photos\\notes.txt\nC:\\Photos\\a_old.JPG\nC:\\Photos\\m.webp\n";
        let files = parse_order(raw);
        assert_eq!(files, [
            PathBuf::from(r"C:\Photos\z_new.png"),
            PathBuf::from(r"C:\Photos\a_old.JPG"),
            PathBuf::from(r"C:\Photos\m.webp"),
        ]);
    }

    #[test]
    fn cleanup_only_removes_temp_winrust_order_files() {
        let temp_order = std::env::temp_dir().join("winrust-pv-order-123-0.txt");
        let temp_other = std::env::temp_dir().join("my-list.txt");
        let user_order = PathBuf::from(r"C:\Users\me\winrust-pv-order-1.txt");
        assert!(should_cleanup_order(&temp_order));
        if let Some(base) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            let local_order = PathBuf::from(&base).join("WinRust").join("photoview-order").join("winrust-pv-order-456-1.txt");
            let local_other = PathBuf::from(&base).join("WinRust").join("photoview-order").join("notes.txt");
            assert!(should_cleanup_order(&local_order));
            assert!(!should_cleanup_order(&local_other));
        }
        assert!(!should_cleanup_order(&temp_other));
        assert!(!should_cleanup_order(&user_order));
    }
}
