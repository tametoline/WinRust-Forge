//! Edge-style pinned tabs for Rust Explorer:
//! - Pinned tabs always occupy the leftmost slots `0..pinned_count` of `State.tabs`, have no `×` close button,
//!   and persist to `%APPDATA%\rust-explorer\pinned-tabs.txt`.
//! - Startup rule: only the first Explorer window (when no other `RustExplorer` window is open) restores saved
//!   pinned tabs; additional Explorer windows start clean without duplicating pinned tabs.
//! - Multi-window close rule (matching Microsoft Edge): the last window that owns or modified pinned tabs
//!   overwrites `pinned-tabs.txt` on close, while casual secondary windows that never had or touched pinned tabs
//!   never wipe saved pins when they close later.
#![allow(unsafe_op_in_unsafe_fn)]

use super::{closed, tabs::moved_active, tab_text};
use crate::*;
use std::cell::Cell;

const FILE: &str = "pinned-tabs.txt";

thread_local! {
    /// True if this browser window restored pinned tabs on startup or had any pin state mutated during its session.
    static TOUCHED_PINS: Cell<bool> = const { Cell::new(false) };
}

fn storage_path() -> PathBuf {
    PathBuf::from(env::var_os("APPDATA").unwrap_or_default())
        .join("rust-explorer")
        .join(FILE)
}

fn normalize_saved(p: PathBuf) -> PathBuf {
    let slash = listing::folder_path::normalize(p);
    startup::normalize_launch_path(&slash.to_string_lossy())
}

/// Case-insensitive comparison of normalized folder paths (handles drives, UNC, and shell sentinels like `THIS_PC`).
pub(crate) fn eq_path_ci(a: &Path, b: &Path) -> bool {
    let a = normalize_saved(a.to_path_buf());
    let b = normalize_saved(b.to_path_buf());
    a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
}

fn is_valid_saved_path(p: &Path) -> bool {
    !p.as_os_str().is_empty()
        && (this_pc(p) || is_home(p) || is_network(p) || p.starts_with(sh::PORTABLE) || p.is_absolute())
}

/// Parses UTF-8 newline-delimited pinned paths, normalizing and deduplicating while preserving order.
pub(crate) fn parse_paths(text: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim().trim_start_matches('\u{FEFF}');
        if line.is_empty() {
            continue;
        }
        let p = normalize_saved(PathBuf::from(line));
        if !is_valid_saved_path(&p) {
            continue;
        }
        if !out.iter().any(|existing| eq_path_ci(existing, &p)) {
            out.push(p);
        }
    }
    out
}

pub(crate) fn format_paths(dirs: &[PathBuf]) -> String {
    let mut out = String::new();
    for d in dirs {
        if !is_valid_saved_path(d) {
            continue;
        }
        out.push_str(&d.to_string_lossy());
        out.push('\n');
    }
    out
}

pub(crate) fn read_paths_from(path: &Path) -> Vec<PathBuf> {
    fs::read_to_string(path).map(|s| parse_paths(&s)).unwrap_or_default()
}

/// Atomically writes `dirs` to `path` via a per-process temp file + `MoveFileExW`.
pub(crate) fn write_paths_to(path: &Path, dirs: &[PathBuf]) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let body = format_paths(dirs);
    let tmp = path.with_extension(format!("txt.tmp.{}", std::process::id()));
    if fs::write(&tmp, body.as_bytes()).is_ok() {
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        let src = w(&tmp.to_string_lossy());
        let dst = w(&path.to_string_lossy());
        let ok = unsafe {
            MoveFileExW(src.as_ptr(), dst.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) != 0
        };
        if ok {
            return;
        }
        let _ = fs::remove_file(&tmp);
    }
    let _ = fs::write(path, body.as_bytes());
}

/// Number of pinned tabs at the head of `tabs` (invariant: pinned tabs always occupy `0..pinned_count`).
pub(crate) fn pinned_count(tabs: &[Tab]) -> usize {
    tabs.iter().take_while(|t| t.pinned).count()
}

/// Current window's pinned tab count (safe even if `ST` is currently borrowed).
pub(crate) fn count() -> usize {
    ST.with(|c| c.try_borrow().map_or(0, |s| pinned_count(&s.tabs)))
}

/// Whether tab `i` in the current window is pinned.
pub(crate) fn is_pinned(i: usize) -> bool {
    ST.with(|c| c.try_borrow().ok().and_then(|s| s.tabs.get(i).map(|t| t.pinned)).unwrap_or(false))
}

/// Clamps a drag insertion gap `slot` (`0..=len`) to the dragged tab's partition (`0..=pc` or `pc..=len`).
#[cfg(test)]
pub(crate) fn clamp_slot_for(from_pinned: bool, pc: usize, len: usize, slot: usize) -> usize {
    let pc = pc.min(len);
    if from_pinned {
        slot.clamp(0, pc)
    } else {
        slot.clamp(pc, len)
    }
}

/// Clamps a reorder destination index `to` (`0..len`) to the dragged tab's partition.
pub(crate) fn clamp_move_index(from_pinned: bool, pc: usize, len: usize, to: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let pc = pc.min(len);
    if from_pinned {
        to.min(pc.saturating_sub(1))
    } else {
        to.clamp(pc.min(len - 1), len - 1)
    }
}

/// Pure Edge-style startup tab planner.
/// Returns `Some((tabs, active_idx))` when saved pinned tabs should be restored into this window,
/// or `None` when the window should start normally without restoring pinned tabs.
pub(crate) fn plan_startup_tabs(
    saved: &[PathBuf],
    start_dir: &Path,
    explicit_arg: bool,
    other_window_open: bool,
) -> Option<(Vec<Tab>, usize)> {
    if other_window_open || saved.is_empty() {
        return None;
    }
    let mut tabs: Vec<Tab> = saved.iter().cloned().map(Tab::new_pinned).collect();
    if !explicit_arg
        && let Some(idx) = tabs.iter().position(|t| eq_path_ci(&t.dir, start_dir))
    {
        return Some((tabs, idx));
    }
    let active = tabs.len();
    tabs.push(Tab::new(PathBuf::new()));
    Some((tabs, active))
}

/// Edge-style close persistence check:
/// persist if this window currently has pinned tabs OR previously owned/modified pinned tabs in this session.
pub(crate) fn should_persist(pinned: &[PathBuf], touched: bool) -> bool {
    !pinned.is_empty() || touched
}

/// True if another top-level `RustExplorer` browser window (excluding `self_hwnd`) already exists.
pub(crate) fn has_other_explorer_window(self_hwnd: HWND) -> bool {
    struct Ctx {
        self_hwnd: HWND,
        found: bool,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> i32 {
        let ctx = &mut *(lp as *mut Ctx);
        if hwnd == ctx.self_hwnd {
            return 1;
        }
        let mut cls = [0u16; 32];
        let n = GetClassNameW(hwnd, cls.as_mut_ptr(), cls.len() as i32).max(0) as usize;
        if n == 12 && String::from_utf16_lossy(&cls[..n]) == "RustExplorer" {
            ctx.found = true;
            return 0;
        }
        1
    }
    let mut ctx = Ctx { self_hwnd, found: false };
    unsafe { EnumWindows(Some(cb), &mut ctx as *mut _ as LPARAM); }
    ctx.found
}

fn current_pinned_dirs() -> Vec<PathBuf> {
    ST.with(|c| {
        c.try_borrow().map_or_else(|_| Vec::new(), |st| {
            st.tabs
                .iter()
                .filter(|t| t.pinned && is_valid_saved_path(&t.dir))
                .map(|t| normalize_saved(t.dir.clone()))
                .collect()
        })
    })
}

/// Called during browser `WM_CREATE` right before `listing::start(h)`.
/// Restores saved pinned tabs only when no other `RustExplorer` window is currently open.
pub(crate) fn restore_on_start(h: HWND) {
    if desk() || has_other_explorer_window(h) {
        TOUCHED_PINS.set(false);
        return;
    }
    let saved = read_paths_from(&storage_path());
    if saved.is_empty() {
        TOUCHED_PINS.set(false);
        return;
    }
    let start_dir = match namespace_target() {
        Some(t) if is_this_pc_address(&t) => PathBuf::from(THIS_PC),
        Some(t) if is_network_address(&t) => PathBuf::from(NETWORK),
        Some(t) if is_home_address(&t) => PathBuf::from(HOME),
        _ => normalize_saved(start_path()),
    };
    let explicit = has_explicit_start_arg();
    if let Some((tabs, active)) = plan_startup_tabs(&saved, &start_dir, explicit, false) {
        TOUCHED_PINS.set(true);
        ST.with_borrow_mut(|st| {
            st.tabs = tabs;
            st.active = active;
        });
    }
}

/// Marks this window as having modified pinned tabs and writes the updated pinned list immediately.
pub(crate) fn mark_touched_and_save() {
    if desk() {
        return;
    }
    TOUCHED_PINS.set(true);
    let dirs = current_pinned_dirs();
    write_paths_to(&storage_path(), &dirs);
}

/// Persists this window's pinned tabs on window close / shutdown if it owns or modified pinned tabs (Edge rule).
pub(crate) fn save_on_close() {
    if desk() {
        return;
    }
    let dirs = current_pinned_dirs();
    if should_persist(&dirs, TOUCHED_PINS.get()) {
        write_paths_to(&storage_path(), &dirs);
    }
}

/// Pins or unpins tab `i`, moving it across the pinned/unpinned boundary while keeping active tab and dual-pane valid.
pub(crate) fn tab_toggle_pin(h: HWND, i: usize) {
    let valid = ST.with_borrow(|st| i < st.tabs.len());
    if !valid {
        return;
    }
    if dual::is_in_pair(i) {
        unsafe { dual::unsplit(h) };
    }
    let moved = ST.with_borrow_mut(|st| {
        if i >= st.tabs.len() {
            return None;
        }
        let pc = pinned_count(&st.tabs);
        let was_pinned = st.tabs[i].pinned;
        st.tabs[i].pinned = !was_pinned;
        let to = if !was_pinned {
            pc.min(st.tabs.len() - 1)
        } else {
            pc.saturating_sub(1).min(st.tabs.len() - 1)
        };
        if to != i {
            let tab_entry = st.tabs.remove(i);
            st.tabs.insert(to, tab_entry);
            st.active = moved_active(st.active, i, to);
        }
        Some((st.tab, to))
    });
    if let Some((tab_hwnd, to)) = moved {
        if to != i {
            unsafe { dual::on_tab_moved(h, i, to) };
            ui::on_tab_moved(i, to);
        }
        mark_touched_and_save();
        ui::reveal_active_tab();
        tab_text(tab_hwnd, 0, "", false);
    }
}

/// Closes all unpinned tabs except `keep` (preserving all pinned tabs, matching Edge's "Close other tabs").
pub(crate) fn tab_close_others(h: HWND, keep: usize) {
    let plan = ST.with_borrow(|st| {
        if keep >= st.tabs.len() {
            return None;
        }
        let survivors: Vec<bool> = st
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| i == keep || t.pinned)
            .collect();
        if survivors.iter().all(|&s| s) {
            return None;
        }
        Some(survivors)
    });
    let Some(survivors) = plan else { return };

    // If a dual-pane split pair existed and either half is closing, cleanly unsplit before mutating `st.tabs`.
    if let Some(pair) = dual::split_pair() {
        let both_survive = survivors.get(pair.left).copied().unwrap_or(false)
            && survivors.get(pair.right).copied().unwrap_or(false);
        if !both_survive {
            unsafe { dual::unsplit(h) };
        }
    }

    let (tab_hwnd, active_changed, removed_indices) = ST.with_borrow_mut(|st| {
        let old_active = st.active;
        let mut new_tabs = Vec::with_capacity(st.tabs.len());
        let mut new_active = None;
        let mut new_keep = 0usize;
        let mut removed = Vec::new();
        for (i, tab) in st.tabs.drain(..).enumerate() {
            if survivors.get(i).copied().unwrap_or(false) {
                let dst = new_tabs.len();
                if i == old_active {
                    new_active = Some(dst);
                }
                if i == keep {
                    new_keep = dst;
                }
                new_tabs.push(tab);
            } else {
                removed.push(i);
            }
        }
        st.tabs = new_tabs;
        let changed = match new_active {
            Some(a) => {
                st.active = a;
                false
            }
            None => {
                st.active = new_keep.min(st.tabs.len().saturating_sub(1));
                true
            }
        };
        (st.tab, changed, removed)
    });

    // Notify tab scroll & dual-pane indices from highest removed index down so shifts compose cleanly.
    for &i in removed_indices.iter().rev() {
        unsafe { dual::before_tab_removed(h, i) };
        ui::on_tab_removed(i, false);
    }
    if active_changed {
        closed::show_active(h);
    } else {
        ui::reveal_active_tab();
        tab_text(tab_hwnd, 0, "", false);
    }
}

/// Duplicates tab `i` as a new unpinned tab and activates it.
pub(crate) fn tab_duplicate(h: HWND, i: usize) {
    let dir = ST.with_borrow(|st| st.tabs.get(i).map(|t| t.dir.clone()));
    if let Some(dir) = dir {
        closed::tab_open_front(h, dir, || ());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_deduplicate_case_insensitively_and_skip_blanks() {
        let raw = "\u{FEFF}\n  C:\\Work  \r\nC:\\work\\\n\nD:\\Photos\nshell:MyComputerFolder\nrelative\\bad\n";
        let got = parse_paths(raw);
        assert_eq!(
            got,
            vec![
                PathBuf::from(r"C:\Work"),
                PathBuf::from(r"D:\Photos"),
                PathBuf::from(THIS_PC),
            ]
        );
        let written = format_paths(&got);
        assert_eq!(parse_paths(&written), got);
    }

    #[test]
    fn atomic_file_roundtrip_and_empty_clear() {
        let tmp = env::temp_dir().join(format!("rx-pinned-tabs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let file = tmp.join("pinned-tabs.txt");
        assert!(read_paths_from(&file).is_empty());

        let dirs = vec![PathBuf::from(r"C:\Projects"), PathBuf::from(THIS_PC)];
        write_paths_to(&file, &dirs);
        assert_eq!(read_paths_from(&file), dirs);

        // Overwrite with empty list (user unpinned everything)
        write_paths_to(&file, &[]);
        assert!(read_paths_from(&file).is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn startup_restores_pins_only_for_first_window_and_avoids_duplicate_start_tab() {
        let saved = vec![PathBuf::from(r"F:\Projects"), PathBuf::from(THIS_PC)];

        // Secondary window while another Explorer window is open -> never duplicates pinned tabs
        assert!(plan_startup_tabs(&saved, Path::new(THIS_PC), false, true).is_none());

        // First window with no saved pins -> None
        assert!(plan_startup_tabs(&[], Path::new(THIS_PC), false, false).is_none());

        // First window starting on THIS_PC (already pinned) without CLI arg -> focuses existing pinned tab
        let (tabs, active) = plan_startup_tabs(&saved, Path::new(THIS_PC), false, false).unwrap();
        assert_eq!(tabs.len(), 2);
        assert!(tabs[0].pinned && tabs[1].pinned);
        assert_eq!(active, 1);

        // First window starting on Home (not pinned) without CLI arg -> pinned tabs + trailing start tab active
        let (tabs, active) = plan_startup_tabs(&saved, Path::new(HOME), false, false).unwrap();
        assert_eq!(tabs.len(), 3);
        assert!(tabs[0].pinned && tabs[1].pinned && !tabs[2].pinned);
        assert_eq!(active, 2);

        // First window launched with an explicit folder argument (even if that folder is already pinned) -> opens fresh tab
        let (tabs, active) = plan_startup_tabs(&saved, Path::new(r"F:\Projects"), true, false).unwrap();
        assert_eq!(tabs.len(), 3);
        assert!(tabs[0].pinned && tabs[1].pinned && !tabs[2].pinned);
        assert_eq!(active, 2);
    }

    #[test]
    fn edge_last_closed_window_persistence_rules() {
        let a = vec![PathBuf::from(r"C:\A"), PathBuf::from(r"C:\B")];
        let c = vec![PathBuf::from(r"D:\C")];
        let tmp = env::temp_dir().join(format!("rx-pinned-edge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let file = tmp.join("pinned-tabs.txt");

        // Scenario 1: Window 1 (restored [A, B], touched=true) closes, then casual Window 2 ([], touched=false) closes
        assert!(should_persist(&a, true));
        write_paths_to(&file, &a);
        assert!(!should_persist(&[], false), "casual 2nd window must not wipe Window 1's pins");
        assert_eq!(read_paths_from(&file), a);

        // Scenario 2: Window 2 pins [C] (touched=true); Window 1 closes first, then Window 2 closes last -> [C] wins!
        write_paths_to(&file, &a);
        assert!(should_persist(&c, true));
        write_paths_to(&file, &c);
        assert_eq!(read_paths_from(&file), c);

        // Scenario 3: Window 2 closes first ([C]), then Window 1 closes last ([A, B]) -> [A, B] wins!
        write_paths_to(&file, &c);
        write_paths_to(&file, &a);
        assert_eq!(read_paths_from(&file), a);

        // Scenario 4: User explicitly unpins all tabs in Window 1 ([], touched=true) -> clears saved pins
        assert!(should_persist(&[], true));
        write_paths_to(&file, &[]);
        assert!(read_paths_from(&file).is_empty());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn partition_clamping_keeps_pinned_and_unpinned_tabs_separated() {
        // 2 pinned tabs (0, 1) + 3 unpinned tabs (2, 3, 4), len = 5
        assert_eq!(clamp_slot_for(true, 2, 5, 0), 0);
        assert_eq!(clamp_slot_for(true, 2, 5, 2), 2);
        assert_eq!(clamp_slot_for(true, 2, 5, 5), 2);
        assert_eq!(clamp_slot_for(false, 2, 5, 0), 2);
        assert_eq!(clamp_slot_for(false, 2, 5, 2), 2);
        assert_eq!(clamp_slot_for(false, 2, 5, 5), 5);

        assert_eq!(clamp_move_index(true, 2, 5, 4), 1);
        assert_eq!(clamp_move_index(false, 2, 5, 0), 2);
    }

    #[test]
    fn toggle_pin_and_close_others_maintain_prefix_invariant() {
        let [a, b, c, d] = [r"C:\A", r"C:\B", r"C:\C", r"C:\D"].map(PathBuf::from);
        ST.with_borrow_mut(|st| {
            st.tabs = [&a, &b, &c, &d].map(|p| Tab::new(p.clone())).into();
            st.active = 2; // C
        });

        // Pin C (index 2) -> moves to index 0, stays active
        let prev = TOUCHED_PINS.get();
        // Mutate via pure helper logic without touching real %APPDATA% by testing tab_close_others + state directly:
        ST.with_borrow_mut(|st| {
            let pc = pinned_count(&st.tabs);
            st.tabs[2].pinned = true;
            let t = st.tabs.remove(2);
            st.tabs.insert(pc, t);
            st.active = moved_active(st.active, 2, pc);
        });
        ST.with_borrow(|st| {
            assert_eq!(pinned_count(&st.tabs), 1);
            assert_eq!(st.tabs[0].dir, c);
            assert_eq!(st.active, 0);
        });

        // Close other tabs keeping B (currently at index 2: [C(pin), A, B, D]) -> keeps C (pinned) and B!
        tab_close_others(ptr::null_mut(), 2);
        ST.with_borrow(|st| {
            let dirs: Vec<&Path> = st.tabs.iter().map(|t| t.dir.as_path()).collect();
            assert_eq!(dirs, vec![c.as_path(), b.as_path()]);
            assert!(st.tabs[0].pinned && !st.tabs[1].pinned);
            assert_eq!(st.active, 0, "active pinned tab stays active");
        });

        TOUCHED_PINS.set(prev);
        ST.with_borrow_mut(|st| { st.tabs.clear(); st.active = 0; });
    }
}
