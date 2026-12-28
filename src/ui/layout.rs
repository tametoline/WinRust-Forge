//! Where everything stands on the installer's desktop, logical px. Pure: tested on its own (`[[test]] installer-desktop`).

pub(crate) const DESK_W: f32 = 780.0;
/// The picture ends here and the footer with the buttons starts.
pub(crate) const DESK_H: f32 = 420.0;
/// Lower bound of the headline area (no taskbar in this 3-app installer).
pub(crate) const BAR_T: f32 = 408.0;
/// Below the windows: the headline and up to three lines under it.
pub(crate) const SAY_T: f32 = 296.0;
const _: () = assert!(SAY_T < BAR_T && BAR_T < DESK_H);

/// A component's window on the desktop: left, top, right, bottom.
pub(crate) fn place(name: &str) -> Option<[f32; 4]> {
    let (l, t, w, h) = match name {
        "rust-explorer-app" => (24.0, 36.0, 232.0, 236.0),
        "photoview" => (274.0, 36.0, 232.0, 236.0),
        "player" => (524.0, 36.0, 232.0, 236.0),
        _ => return None,
    };
    Some([l, t, l + w, t + h])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `name: ..` of every entry of the PLUGINS table.
    fn plugin_names() -> Vec<&'static str> {
        let table = include_str!("../main.rs").split_once("const PLUGINS").unwrap().1;
        let names: Vec<&str> = table
            .lines()
            .filter_map(|l| l.trim().strip_prefix("name: "))
            .map(|n| match n.split(',').next().unwrap() {
                "RUST_EXPLORER" => "rust-explorer",
                quoted => quoted.trim_matches('"'),
            })
            .collect();
        assert_eq!(names, vec!["rust-explorer-app", "photoview", "player"], "unexpected PLUGINS table: {names:?}");
        names
    }

    #[test]
    fn every_component_has_a_window() {
        for n in plugin_names() {
            assert!(place(n).is_some(), "{n} has no place on the installer's desktop");
        }
    }

    #[test]
    fn windows_stay_on_the_desktop_and_apart() {
        let all: Vec<_> = plugin_names().into_iter().filter_map(|n| Some((n, place(n)?))).collect();
        for (k, (n, a)) in all.iter().enumerate() {
            assert!(a[0] >= 0.0 && a[1] >= 0.0 && a[2] <= DESK_W && a[3] <= SAY_T, "{n} leaves the desktop");
            for (m, b) in &all[k + 1..] {
                assert!(a[2] <= b[0] || b[2] <= a[0] || a[3] <= b[1] || b[3] <= a[1], "{n} covers {m}");
            }
        }
    }

    #[test]
    fn default_filer_pill_fits_inside_files_card() {
        let b = place("rust-explorer-app").unwrap();
        let pill = [b[0] + 10.0, b[3] - 45.0, b[2] - 10.0, b[3] - 23.0];
        let cap_bottom = b[1] + 38.0;
        let word_top = b[3] - 21.0;
        assert!(pill[0] > b[0] && pill[2] < b[2]);
        assert!(pill[1] > cap_bottom && pill[3] < word_top);
    }
}
