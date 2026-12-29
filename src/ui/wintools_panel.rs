//! Default-file-manager status pill and settings panel helpers for WinRust-Forge.
use super::*;

pub(crate) const ID_DF_PILL: usize = 212;

/// Clickable default-file-manager status pill on the `rust-explorer-app` tile.
pub(crate) fn df_pill_box() -> Box4 {
    let b = part_box("rust-explorer-app");
    [b[0] + 10.0, b[3] - 45.0, b[2] - 10.0, b[3] - 23.0]
}

pub(crate) fn settings_panel_rect(w: f32, _i: usize) -> Box4 {
    settings_boxes(w).0
}

pub(crate) unsafe fn close_settings_if_outside(hwnd: HWND, lp: isize) {
    let Some(i) = SETTINGS.get() else { return };
    let (x, y) = ((lp & 0xFFFF) as i16 as f32, ((lp >> 16) & 0xFFFF) as i16 as f32);
    let mut rc: RECT = zeroed();
    let s = scale();
    GetClientRect(hwnd, &mut rc);
    let b = settings_panel_rect(rc.right as f32 / s, i);
    if x < b[0] * s || x > b[2] * s || y < b[1] * s || y > b[3] * s {
        SETTINGS.set(None);
        HOVER.set(None);
        InvalidateRect(hwnd, null(), 0);
    }
}

pub(crate) fn hit_settings_panel(w: f32, _i: usize, inside: impl Fn(Box4) -> bool) -> Option<usize> {
    let (_, _, closeb) = settings_boxes(w);
    if inside(switch_box(w)) { Some(ID_SWITCH) } else if inside(closeb) { Some(ID_CANCEL) } else { None }
}

pub(crate) unsafe fn click_settings_panel(hwnd: HWND, i: usize, id: usize) {
    if id == ID_SWITCH && PLUGINS[i].name == "rust-explorer-app" {
        switch_default_filer(hwnd);
    } else if id == ID_CANCEL {
        SETTINGS.set(None);
    }
    HOVER.set(None);
    InvalidateRect(hwnd, null(), 0);
}

pub(crate) unsafe fn paint_df_pill(ui: &Ui, on: bool, hot: bool) {
    let b = df_pill_box();
    let want = default_filer_wanted();
    let live = default_filer_registered();
    let label = if live {
        t!(
            "Проводник по умолчанию: Вкл ✓",
            "Default file manager: On ✓",
            ja: "既定のファイラー: オン ✓",
            pt: "Gerenciador padrão: Ativo ✓",
            zh: "默认文件管理器：已开启 ✓"
        )
    } else if want {
        t!(
            "Проводник по умолчанию: при установке ✓",
            "Default file manager: On (at install) ✓",
            ja: "既定のファイラー: インストール時に登録 ✓",
            pt: "Gerenciador padrão: Ao instalar ✓",
            zh: "默认文件管理器：安装时开启 ✓"
        )
    } else {
        t!(
            "Проводник по умолчанию: Выкл ▾",
            "Default file manager: Off ▾",
            ja: "既定のファイラー: オフ ▾",
            pt: "Gerenciador padrão: Desligado ▾",
            zh: "默认文件管理器：关闭 ▾"
        )
    };
    let (fill, line, fg) = match (on, want, hot) {
        (true, true, true) => (rgb(52, 82, 34), ACCENT, ON_ACCENT),
        (true, true, false) => (rgb(40, 62, 28), ACCENT, ON_ACCENT),
        (true, false, true) => (rgb(66, 74, 82), ACCENT, ON_ACCENT),
        (true, false, false) => (rgb(44, 49, 54), rgb(76, 84, 92), SOFT),
        (false, true, true) => (rgb(198, 224, 184), ACCENT, INK),
        (false, true, false) => (rgb(212, 232, 200), ACCENT, INK),
        (false, false, true) => (rgb(206, 214, 222), ACCENT, INK),
        (false, false, false) => (rgb(218, 223, 228), rgb(186, 193, 200), INK),
    };
    ui.round(b, 4.0, fill, line);
    ui.text(label, [b[0] + 6.0, b[1], b[2] - 6.0, b[3]], 10.5, 600, fg, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
}
