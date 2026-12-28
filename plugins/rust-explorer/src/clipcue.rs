//! The files waiting on the clipboard to be pasted (#681): a cut file shows a dimmed icon (like Explorer), a copied one a thin
//! accent outline. The set is read again whenever the clipboard changes; the rows ask it while they are drawn, so the cue
//! also comes back after going to another folder and back.
#![allow(unsafe_op_in_unsafe_fn)]

use super::*;
use std::collections::HashSet;

pub const NONE: u8 = 0;
pub const COPY: u8 = 1;
pub const CUT: u8 = 2;

thread_local! {
    static CLIP: RefCell<(HashSet<String>, bool)> = RefCell::new((HashSet::new(), false)); // normalised paths, cut?
}

/// A path as it is compared: lower case, one kind of slash, no `\\?\` prefix and no trailing slash.
pub fn key(p: &Path) -> String {
    let s = p.to_string_lossy().replace('/', "\\").to_lowercase();
    let s = s.strip_prefix("\\\\?\\").unwrap_or(&s);
    if s.len() > 3 { s.trim_end_matches('\\').to_string() } else { s.to_string() }
}

/// NONE, COPY or CUT for a file: is it one of the files on the clipboard?
pub fn state(p: &Path) -> u8 {
    CLIP.with_borrow(|(set, cut)| if set.is_empty() || !set.contains(&key(p)) { NONE } else if *cut { CUT } else { COPY })
}

pub fn any() -> bool { CLIP.with_borrow(|(set, _)| !set.is_empty()) }

/// Starts listening to the clipboard for this window.
pub unsafe fn listen(h: HWND) {
    windows_sys::Win32::System::DataExchange::AddClipboardFormatListener(h);
    refresh();
}

/// The window closes and the program ends. Files it has put on the clipboard stay there, as in Explorer: until now the
/// clipboard only had a pointer to them in this program.
pub unsafe fn leave(h: HWND) {
    windows_sys::Win32::System::DataExchange::RemoveClipboardFormatListener(h);
    let _ = sh::when_free(|| windows::Win32::System::Ole::OleFlushClipboard()); // does nothing if they are someone else's
}

/// Synchronizes `LVIS_CUT` on non-virtual grouped-icon list items (`glist`), which do not query `LVN_GETDISPINFOW` for state.
pub unsafe fn sync_cut_states(list: HWND) {
    if list.is_null() || desk() { return; }
    let (is_grouped, dir, drives, names) = ST.with(|c| {
        let Ok(st) = c.try_borrow() else { return (false, PathBuf::new(), true, Vec::new()) };
        if !st.grouped_icons || st.glist != list {
            return (false, PathBuf::new(), true, Vec::new());
        }
        let drives = this_pc(&st.dir) && !ui::searching();
        let names: Vec<String> = st.rows.iter().filter(|r| !r.hdr).map(|r| r.name.clone()).collect();
        (true, st.dir.clone(), drives, names)
    });
    if !is_grouped { return; }
    let mut clear_all: LVITEMW = std::mem::zeroed();
    clear_all.stateMask = LVIS_CUT;
    clear_all.state = 0;
    put(list, LVM_SETITEMSTATE, usize::MAX, &clear_all as *const _ as isize);
    if drives || !any() { return; }
    let mut set_cut: LVITEMW = std::mem::zeroed();
    set_cut.stateMask = LVIS_CUT;
    set_cut.state = LVIS_CUT;
    for (i, name) in names.iter().enumerate() {
        if state(&crate::exact::row_path(&dir, name)) == CUT {
            put(list, LVM_SETITEMSTATE, i, &set_cut as *const _ as isize);
        }
    }
}

/// Takes the files on the clipboard and repaints the list when the cue changed.
pub unsafe fn refresh() {
    let now = if windows_sys::Win32::System::DataExchange::IsClipboardFormatAvailable(15 /* CF_HDROP */) != 0 { sh::clip_get() } else { None };
    let (set, cut) = now.map_or((HashSet::new(), false), |(paths, cut)| (paths.iter().map(|p| key(p)).collect(), cut));
    let changed = CLIP.with_borrow_mut(|c| if *c != (set.clone(), cut) { *c = (set, cut); true } else { false });
    if !changed { return; }
    let list = ST.with_borrow(|st| st.list);
    if list.is_null() { return; }
    if desk() {
        desk_alpha::request_render(list);
    } else {
        sync_cut_states(list);
        InvalidateRect(list, ptr::null(), 0);
        columns::repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_ignore_case_slashes_prefix_and_trailing_slash() {
        assert_eq!(key(Path::new(r"C:\Users\Bob\A.TXT")), key(Path::new("c:/users/bob/a.txt")));
        assert_eq!(key(Path::new(r"\\?\C:\Dir\")), key(Path::new(r"c:\dir")));
        assert_eq!(key(Path::new(r"C:\")), r"c:\");
        assert_ne!(key(Path::new(r"C:\a")), key(Path::new(r"C:\ab")));
    }

    #[test]
    fn state_follows_the_set_and_the_cut_flag() {
        CLIP.with_borrow_mut(|c| *c = ([key(Path::new(r"C:\x\a.txt"))].into_iter().collect(), true));
        assert_eq!(state(Path::new(r"c:\X\A.txt")), CUT);
        assert_eq!(state(Path::new(r"C:\x\b.txt")), NONE);
        CLIP.with_borrow_mut(|c| c.1 = false);
        assert_eq!(state(Path::new(r"C:\x\a.txt")), COPY);
        CLIP.with_borrow_mut(|c| *c = (HashSet::new(), false));
        assert_eq!(state(Path::new(r"C:\x\a.txt")), NONE);
    }
}
