//! rust-explorer: View menu toggle for the two PowerShell buttons on the toolbar (off by default).
use super::*;
use std::sync::OnceLock;

const FILE: &str = "toolbar-powershell";
/// Number of command buttons without the two trailing PowerShell buttons (Cut, Copy, Paste, Rename, Delete).
pub(crate) const BASE_CMD_COUNT: usize = 5;

static ON: AtomicBool = AtomicBool::new(false);
static INIT: OnceLock<()> = OnceLock::new();

fn dir() -> PathBuf {
    PathBuf::from(env::var_os("APPDATA").unwrap_or_default()).join("rust-explorer")
}

fn load_in(dir: &Path) -> bool {
    match fs::read_to_string(dir.join(FILE)) {
        Ok(s) => s.trim() == "1",
        Err(_) => false, // hidden by default
    }
}

fn set_in(dir: &Path, on: bool) {
    let _ = fs::create_dir_all(dir);
    let _ = fs::write(dir.join(FILE), if on { "1" } else { "0" });
}

/// Whether the PowerShell & Admin PowerShell buttons are shown on the toolbar.
pub(crate) fn on() -> bool {
    INIT.get_or_init(|| ON.store(load_in(&dir()), Relaxed));
    ON.load(Relaxed)
}

/// Number of active toolbar command buttons: 7 when PowerShell buttons are shown, 5 when hidden.
pub(crate) fn count() -> usize {
    if on() { CMD_GLYPHS.len() } else { BASE_CMD_COUNT }
}

pub(crate) fn toggle() {
    let next = !on();
    ON.store(next, Relaxed);
    set_in(&dir(), next);
    let tab = ST.with(|c| c.try_borrow().map_or(ptr::null_mut(), |s| s.tab));
    if !tab.is_null() {
        place_edit(tab);
        unsafe { InvalidateRect(tab, ptr::null(), 0); }
    }
}

pub(crate) fn label() -> &'static str {
    t!(
        "Кнопки PowerShell на панели",
        "PowerShell buttons on toolbar",
        ja: "ツールバーに PowerShell ボタンを表示",
        pt: "Botões do PowerShell na barra",
        zh: "在工具栏显示 PowerShell 按钮",
        es: "Botones de PowerShell en la barra",
        de: "PowerShell-Schaltflächen in der Symbolleiste",
        fr: "Boutons PowerShell dans la barre d’outils",
        tr: "Araç çubuğunda PowerShell düğmeleri",
        tw: "在工具列顯示 PowerShell 按鈕",
        ko: "도구 모음에 PowerShell 버튼 표시",
        uk: "Кнопки PowerShell на панелі",
        ar: "أزرار PowerShell في شريط الأدوات",
        pl: "Przyciski PowerShell na pasku narzędzi"
    )
}

#[cfg(test)]
pub(crate) struct TestGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev: bool,
}

#[cfg(test)]
impl Drop for TestGuard {
    fn drop(&mut self) {
        ON.store(self.prev, Relaxed);
    }
}

#[cfg(test)]
pub(crate) fn force_for_test(value: bool) -> TestGuard {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = on();
    ON.store(value, Relaxed);
    TestGuard { _lock: lock, prev }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choice_is_kept_and_defaults_to_off() {
        let tmp = std::env::temp_dir().join(format!("winrust-ps-buttons-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        assert!(!load_in(&tmp), "hidden by default when file is absent");
        set_in(&tmp, true);
        assert!(load_in(&tmp));
        set_in(&tmp, false);
        assert!(!load_in(&tmp));
        let _ = fs::remove_dir_all(&tmp);
    }
}
