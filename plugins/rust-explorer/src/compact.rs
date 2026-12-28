//! rust-explorer: "Decrease space between items (compact view)" (#1786), Explorer's Folder Options switch.
//! The spacing numbers (logical pixels) of the folder window: rows of the details list, the gaps between icon cells
//! and the rows of the navigation pane. Compact spacing is enabled by default on fresh installs.

use std::{fs, path::Path, sync::atomic::{AtomicBool, Ordering::Relaxed}};

/// The folder windows show the compact spacing (loaded from `folder-compact` at startup and toggled by the View menu).
static COMPACT: AtomicBool = AtomicBool::new(false);

/// Compact spacing is on.
pub(crate) fn on() -> bool { COMPACT.load(Relaxed) }
/// Turns compact spacing on or off (the persistence file is the caller's job).
pub(crate) fn set(on: bool) { COMPACT.store(on, Relaxed); }

/// Reads the persisted compact-view setting from `path` (defaults to `true` when absent; `"0"` disables it,
/// while `"1"` or a legacy empty marker file enables it).
pub(crate) fn load_in(path: &Path) -> bool {
    match fs::read_to_string(path) {
        Ok(s) => s.trim() != "0",
        Err(_) => true,
    }
}

/// Persists the compact-view choice to `path` as `"1"` or `"0"` so turning it off survives restarts.
pub(crate) fn save_in(path: &Path, on: bool) {
    if let Some(d) = path.parent() {
        let _ = fs::create_dir_all(d);
    }
    let _ = fs::write(path, if on { "1" } else { "0" });
}

pub(crate) fn load() -> bool { load_in(&crate::compact_marker()) }
pub(crate) fn save(on: bool) { save_in(&crate::compact_marker(), on); }

/// Spacing of the folder window in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Spacing {
    /// Details row pitch: the row card plus its top and bottom margins.
    pub(crate) details_row_h: i32,
    /// Margin above / below each details row card.
    pub(crate) card_top: i32,
    pub(crate) card_bottom: i32,
    /// Extra margin between two cells of the icon / thumbnail grid, across and down.
    pub(crate) grid_gap_x: i32,
    pub(crate) grid_gap_y: i32,
    /// Blank pixels under the two label lines of an icon cell.
    pub(crate) label_gap: i32,
    /// Navigation pane: a section heading, a folder row, a drive row (which also shows a usage bar), and where the
    /// drive's usage bar starts below its title line.
    pub(crate) nav_head: i32,
    pub(crate) nav_row: i32,
    pub(crate) nav_drive: i32,
    pub(crate) nav_bar: i32,
}

/// The default spacing: the numbers the folder window used before #1786 (the constants of the UI modules).
pub(crate) const NORMAL: Spacing = Spacing {
    details_row_h: crate::ui::DETAILS_ROW_H, card_top: crate::ui::CARD_TOP, card_bottom: crate::ui::CARD_BOTTOM,
    grid_gap_x: crate::ui::GRID_GAP_X, grid_gap_y: crate::ui::GRID_GAP_Y, label_gap: 6,
    nav_head: crate::ui::NAV_HEAD, nav_row: crate::ui::NAV_ROW, nav_drive: crate::ui::NAV_DRIVE, nav_bar: 30,
};

/// Explorer's "Decrease space between items": tighter rows and gaps, while a row still holds its 16 px icon and a
/// line of text (22 px card) and a drive row still holds its bar and label (18 px under the bar).
pub(crate) const COMPACT_SPACING: Spacing = Spacing {
    details_row_h: 28, card_top: 4, card_bottom: 2,
    grid_gap_x: 6, grid_gap_y: 2, label_gap: 2,
    nav_head: 24, nav_row: 26, nav_drive: 46, nav_bar: 24,
};

/// The spacing of the switch's position `compact`.
pub(crate) fn metrics(compact: bool) -> Spacing { if compact { COMPACT_SPACING } else { NORMAL } }

/// The spacing in effect now.
pub(crate) fn cur() -> Spacing { metrics(on()) }

/// Held by the tests that switch the spacing or measure rows by it: they run at the same time.
#[cfg(test)]
pub(crate) static TESTING: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_spacing_is_the_unchanged_default() {
        assert_eq!(metrics(false), NORMAL);
        assert_eq!((NORMAL.details_row_h, NORMAL.nav_row, NORMAL.nav_head), (40, 34, 32));
        assert_eq!((NORMAL.grid_gap_x, NORMAL.grid_gap_y, NORMAL.label_gap), (12, 6, 6));
    }

    #[test]
    fn compact_tightens_every_spacing() {
        for (name, normal, compact) in [
            ("details row", NORMAL.details_row_h, COMPACT_SPACING.details_row_h),
            ("card top", NORMAL.card_top, COMPACT_SPACING.card_top),
            ("card bottom", NORMAL.card_bottom, COMPACT_SPACING.card_bottom),
            ("grid gap x", NORMAL.grid_gap_x, COMPACT_SPACING.grid_gap_x),
            ("grid gap y", NORMAL.grid_gap_y, COMPACT_SPACING.grid_gap_y),
            ("label gap", NORMAL.label_gap, COMPACT_SPACING.label_gap),
            ("nav heading", NORMAL.nav_head, COMPACT_SPACING.nav_head),
            ("nav row", NORMAL.nav_row, COMPACT_SPACING.nav_row),
            ("nav drive", NORMAL.nav_drive, COMPACT_SPACING.nav_drive),
            ("nav bar", NORMAL.nav_bar, COMPACT_SPACING.nav_bar),
        ] {
            assert!(compact <= normal, "{name}: compact {compact} must not be larger than {normal}");
        }
        let (normal, compact) = (metrics(false), metrics(true));
        assert!(compact.details_row_h < normal.details_row_h, "details rows are shorter");
        assert!(compact.nav_row < normal.nav_row, "navigation rows are shorter");
    }

    #[test]
    fn compact_still_fits_icons_labels_and_the_drive_bar() {
        let c = COMPACT_SPACING;
        let card = c.details_row_h - c.card_top - c.card_bottom;
        assert!(card >= 22, "a details card holds a 16 px icon and a line of text: {card}");
        assert!(c.nav_row >= 24 && c.nav_head >= 20, "navigation rows stay clickable");
        assert!(c.nav_drive - (c.nav_bar + 4) >= 16, "a drive's usage label fits under its bar");
        assert!(c.nav_bar >= c.nav_row - 4, "the bar stays below a normal row's title line");
    }

    #[test]
    fn the_switch_selects_the_spacing() {
        assert_eq!(metrics(false), NORMAL);
        assert_eq!(metrics(true), COMPACT_SPACING);
        assert_ne!(metrics(true), metrics(false));
    }

    #[test]
    fn persistence_defaults_to_compact_on_and_preserves_legacy_marker() {
        let tmp = std::env::temp_dir().join(format!("winrust-compact-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let f = tmp.join("folder-compact");
        assert!(load_in(&f), "compact view is enabled by default on fresh installs");
        save_in(&f, false);
        assert!(!load_in(&f), "turning compact view off must persist across restarts");
        save_in(&f, true);
        assert!(load_in(&f));
        // Legacy empty marker file created by earlier versions stays ON.
        fs::write(&f, "").unwrap();
        assert!(load_in(&f));
        let _ = fs::remove_dir_all(&tmp);
    }
}
