//! First-time and on-demand 3-way update preference modal for WinRust-Forge (`Notify only` / `Auto-update` / `Off`).
use super::*;
use i18n::install::UpdateMode;

pub(crate) const WM_PREF_DONE: u32 = WM_APP + 10;

pub(crate) struct UpdatePrefModal {
    pub(crate) selected: UpdateMode,
    pub(crate) first_time: bool,
    pub(crate) saving: bool,
}

thread_local! {
    pub(crate) static UPDATE_PREF: std::cell::RefCell<Option<UpdatePrefModal>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn pref_open() -> bool {
    UPDATE_PREF.with_borrow(|p| p.is_some())
}

pub(crate) fn pref_saving() -> bool {
    UPDATE_PREF.with_borrow(|p| p.as_ref().is_some_and(|m| m.saving))
}

/// Pure decision helper: show the first-time update choice modal once right after installing/updating
/// when at least one plugin is installed, CPU matches releases, we aren't uninstalling, and the user hasn't chosen yet.
pub(crate) const fn should_prompt_first_time(
    any_installed: bool,
    removing_all: bool,
    releases_fit_cpu: bool,
    already_asked: bool,
) -> bool {
    any_installed && !removing_all && releases_fit_cpu && !already_asked
}

pub(crate) fn cycle_mode(cur: UpdateMode, down: bool) -> UpdateMode {
    match (cur, down) {
        (UpdateMode::NotifyOnly, true) => UpdateMode::AutoInstall,
        (UpdateMode::AutoInstall, true) => UpdateMode::Off,
        (UpdateMode::Off, true) => UpdateMode::NotifyOnly,
        (UpdateMode::NotifyOnly, false) => UpdateMode::Off,
        (UpdateMode::AutoInstall, false) => UpdateMode::NotifyOnly,
        (UpdateMode::Off, false) => UpdateMode::AutoInstall,
    }
}

pub(crate) unsafe fn open_update_pref(hwnd: HWND, first_time: bool) {
    let initial = if first_time { UpdateMode::NotifyOnly } else { i18n::install::update_mode() };
    UPDATE_PREF.set(Some(UpdatePrefModal { selected: initial, first_time, saving: false }));
    HOVER.set(None);
    InvalidateRect(hwnd, null(), 0);
}

pub(crate) fn pref_boxes(w: f32) -> (Box4, [Box4; 3], Box4, Box4) {
    let (dw, dh) = (600.0, 382.0);
    let (l, t) = ((w - dw) / 2.0, (WIN_H - dh) / 2.0);
    let panel = [l, t, l + dw, t + dh];
    let card_l = l + 24.0;
    let card_r = l + dw - 24.0;
    let card_h = 62.0;
    let gap = 8.0;
    let y0 = t + 106.0;
    let cards = [
        [card_l, y0, card_r, y0 + card_h],
        [card_l, y0 + card_h + gap, card_r, y0 + 2.0 * card_h + gap],
        [card_l, y0 + 2.0 * (card_h + gap), card_r, y0 + 3.0 * card_h + 2.0 * gap],
    ];
    let bt = t + dh - 20.0 - BTN_H;
    let r = l + dw - 24.0;
    let save_w = 176.0;
    let save = [r - save_w, bt, r, bt + BTN_H];
    let cancel = [save[0] - 10.0 - BTN_W, bt, save[0] - 10.0, bt + BTN_H];
    (panel, cards, cancel, save)
}

pub(crate) fn hit_update_pref(w: f32, inside: impl Fn(Box4) -> bool) -> Option<usize> {
    let (first_time, saving) = UPDATE_PREF.with_borrow(|p| p.as_ref().map(|m| (m.first_time, m.saving)))?;
    if saving {
        return None;
    }
    let (_, cards, cancel, save) = pref_boxes(w);
    if inside(cards[0]) {
        Some(ID_PREF_NOTIFY)
    } else if inside(cards[1]) {
        Some(ID_PREF_AUTO)
    } else if inside(cards[2]) {
        Some(ID_PREF_OFF)
    } else if inside(save) {
        Some(ID_PREF_SAVE)
    } else if !first_time && inside(cancel) {
        Some(ID_PREF_CANCEL)
    } else {
        None
    }
}

pub(crate) unsafe fn commit_update_pref(hwnd: HWND, mode: UpdateMode) {
    let already_saving = UPDATE_PREF.with_borrow_mut(|p| {
        if let Some(m) = p.as_mut() {
            if m.saving { return true; }
            m.selected = mode;
            m.saving = true;
            false
        } else {
            true
        }
    });
    if already_saving {
        return;
    }
    HOVER.set(None);
    InvalidateRect(hwnd, null(), 0);
    let h = hwnd as isize;
    thread::spawn(move || {
        let _ = update::apply_update_mode(mode);
        unsafe { PostMessageW(h as HWND, WM_PREF_DONE, 0, 0) };
    });
}

pub(crate) unsafe fn click_update_pref(hwnd: HWND, id: usize) {
    match id {
        ID_PREF_NOTIFY => {
            UPDATE_PREF.with_borrow_mut(|p| if let Some(m) = p.as_mut() { m.selected = UpdateMode::NotifyOnly; });
            InvalidateRect(hwnd, null(), 0);
        }
        ID_PREF_AUTO => {
            UPDATE_PREF.with_borrow_mut(|p| if let Some(m) = p.as_mut() { m.selected = UpdateMode::AutoInstall; });
            InvalidateRect(hwnd, null(), 0);
        }
        ID_PREF_OFF => {
            UPDATE_PREF.with_borrow_mut(|p| if let Some(m) = p.as_mut() { m.selected = UpdateMode::Off; });
            InvalidateRect(hwnd, null(), 0);
        }
        ID_PREF_SAVE => {
            if let Some(mode) = UPDATE_PREF.with_borrow(|p| p.as_ref().map(|m| m.selected)) {
                commit_update_pref(hwnd, mode);
            }
        }
        ID_PREF_CANCEL => {
            UPDATE_PREF.set(None);
            HOVER.set(None);
            InvalidateRect(hwnd, null(), 0);
        }
        _ => {}
    }
}

pub(crate) unsafe fn key_update_pref(hwnd: HWND, vk: u16) {
    let Some((sel, first_time, saving)) = UPDATE_PREF.with_borrow(|p| p.as_ref().map(|m| (m.selected, m.first_time, m.saving))) else {
        return;
    };
    if saving {
        return;
    }
    match vk {
        x if x == VK_UP => {
            UPDATE_PREF.with_borrow_mut(|p| if let Some(m) = p.as_mut() { m.selected = cycle_mode(sel, false); });
            InvalidateRect(hwnd, null(), 0);
        }
        x if x == VK_DOWN => {
            UPDATE_PREF.with_borrow_mut(|p| if let Some(m) = p.as_mut() { m.selected = cycle_mode(sel, true); });
            InvalidateRect(hwnd, null(), 0);
        }
        x if x == VK_RETURN => commit_update_pref(hwnd, sel),
        x if x == VK_ESCAPE => {
            if first_time {
                commit_update_pref(hwnd, UpdateMode::NotifyOnly);
            } else {
                UPDATE_PREF.set(None);
                HOVER.set(None);
                InvalidateRect(hwnd, null(), 0);
            }
        }
        _ => {}
    }
}

pub(crate) unsafe fn finish_update_pref(hwnd: HWND) {
    UPDATE_PREF.set(None);
    HOVER.set(None);
    InvalidateRect(hwnd, null(), 0);
}

pub(crate) fn mode_short_label(mode: UpdateMode) -> &'static str {
    match mode {
        UpdateMode::NotifyOnly => t!("уведомления", "Notify only", ja: "通知のみ", zh: "仅通知", tw: "僅通知", ko: "알림만", de: "Nur benachrichtigen", fr: "Notifier", es: "Solo avisar", pt: "Apenas notificar"),
        UpdateMode::AutoInstall => t!("авто", "Auto", ja: "自動更新", zh: "自动更新", tw: "自動更新", ko: "자동 업데이트", de: "Automatisch", fr: "Auto", es: "Automático", pt: "Automático"),
        UpdateMode::Off => t!("выкл.", "Off", ja: "オフ", zh: "关闭", tw: "關閉", ko: "끄기", de: "Aus", fr: "Désactivé", es: "Desactivado", pt: "Desativado"),
    }
}

pub(crate) unsafe fn paint_update_pref(ui: &Ui, w: f32, hover: Option<usize>) {
    let Some((selected, first_time, saving)) = UPDATE_PREF.with_borrow(|p| p.as_ref().map(|m| (m.selected, m.first_time, m.saving))) else {
        return;
    };
    let hot = |id: usize| hover == Some(id);
    ui.shape([0.0, 0.0, w, WIN_H + 1.0], 0.0, argb(0, 165));
    let (d, cards, cancel, save) = pref_boxes(w);
    ui.round(d, 5.0, PANEL, BORDER);
    ui.shape([d[0], d[1], d[2], d[1] + 3.0], 0.0, argb(ACCENT, 255));

    let title = t!(
        "Настройка обновлений WinRust-Forge",
        "Choose how WinRust-Forge updates",
        ja: "アップデートの方法を選んでください",
        zh: "选择 WinRust-Forge 更新方式",
        tw: "選擇 WinRust-Forge 更新方式",
        ko: "WinRust-Forge 업데이트 방식 선택",
        de: "Update-Verhalten für WinRust-Forge wählen",
        fr: "Choisir le mode de mise à jour de WinRust-Forge",
        es: "Elige cómo se actualiza WinRust-Forge",
        pt: "Escolha como o WinRust-Forge atualiza"
    );
    let sub = t!(
        "Выберите действие при выходе новой версии на GitHub. Это можно изменить в любое время в WinRust-Forge Updater.",
        "Choose what happens when a new release is published on GitHub. You can change this anytime in WinRust-Forge Updater.",
        ja: "新しいバージョンが GitHub にリリースされたときの動作を選べます。あとから「WinRust-Forge Updater」や画面下からいつでも変更できます。",
        zh: "选择在 GitHub 发布新版本时的操作。您随时可以在 WinRust-Forge Updater 中修改。",
        tw: "選擇在 GitHub 發布新版本時的動作。您隨時可以在 WinRust-Forge Updater 中變更。",
        ko: "GitHub에 새 버전이 출시될 때의 동작을 선택하세요. WinRust-Forge Updater에서 언제든지 변경할 수 있습니다."
    );
    ui.text(title, [d[0] + 24.0, d[1] + 20.0, d[2] - 24.0, d[1] + 46.0], 16.5, 600, TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
    ui.text(sub, [d[0] + 24.0, d[1] + 50.0, d[2] - 24.0, d[1] + 96.0], 12.0, 400, DIM, DT_LEFT | DT_WORDBREAK | DT_EDITCONTROL);

    let items = [
        (
            ID_PREF_NOTIFY,
            UpdateMode::NotifyOnly,
            t!("Только уведомлять", "Notify only", ja: "通知のみ", zh: "仅通知", tw: "僅通知", ko: "알림만 표시"),
            Some(t!("Рекомендуется", "Recommended", ja: "おすすめ", zh: "推荐", tw: "建議", ko: "권장")),
            t!(
                "Показывать уведомление о новой версии и обновлять после нажатия «Обновить»",
                "Show a notification when a new release is out; install when you click Update now",
                ja: "新バージョンが出たら通知でお知らせし、「今すぐ更新」を押したときだけ更新します",
                zh: "有新版本时显示通知，点击「立即更新」后才安装",
                tw: "有新版本時顯示通知，按一下「立即更新」後才安裝"
            ),
        ),
        (
            ID_PREF_AUTO,
            UpdateMode::AutoInstall,
            t!("Автообновление", "Automatic updates", ja: "自動更新", zh: "自动更新", tw: "自動更新", ko: "자동 업데이트"),
            None,
            t!(
                "Тихо загружать и устанавливать подписанные обновления в фоне без запроса UAC",
                "Automatically download and apply signed updates in the background (no UAC prompt)",
                ja: "バックグラウンドで自動的に最新バージョンへ更新します（UAC 確認なし）",
                zh: "在后台静默下载并安装已签名的更新（无 UAC 提示）",
                tw: "在背景靜默下載並安裝已簽署的更新（無 UAC 提示）"
            ),
        ),
        (
            ID_PREF_OFF,
            UpdateMode::Off,
            t!("Выключить", "Off", ja: "オフ", zh: "关闭", tw: "關閉", ko: "끄기"),
            None,
            t!(
                "Не проверять обновления автоматически (ручная проверка всегда доступна)",
                "Do not check automatically (you can still check manually anytime)",
                ja: "自動確認・更新を行いません（手動での確認はいつでも可能です）",
                zh: "不自动检查更新（仍可随时手动检查）",
                tw: "不自動檢查更新（仍可隨時手動檢查）"
            ),
        ),
    ];

    for ((id, mode, label, badge, desc), card) in items.into_iter().zip(cards) {
        let is_sel = selected == mode;
        let is_hot = hot(id);
        let fill = if is_sel {
            lerp(rgb(52, 52, 52), ACCENT, 0.14)
        } else if is_hot {
            rgb(56, 56, 56)
        } else {
            rgb(48, 48, 48)
        };
        let line = if is_sel {
            ACCENT
        } else if is_hot {
            lerp(BORDER, TEXT, 0.28)
        } else {
            BORDER
        };
        ui.round(card, 6.0, fill, line);

        // Radio indicator circle
        let rcx = card[0] + 22.0;
        let rcy = (card[1] + card[3]) / 2.0;
        let outer = [rcx - 8.5, rcy - 8.5, rcx + 8.5, rcy + 8.5];
        ui.round(outer, 8.5, if is_sel { ACCENT } else { rgb(34, 34, 34) }, if is_sel { ACCENT } else { rgb(128, 128, 128) });
        if is_sel {
            let dot = [rcx - 3.5, rcy - 3.5, rcx + 3.5, rcy + 3.5];
            ui.shape(dot, 3.5, argb(ON_ACCENT, 255));
        }

        let tx = card[0] + 42.0;
        let tr = card[2] - 14.0;
        ui.text(label, [tx, card[1] + 9.0, tr, card[1] + 30.0], 13.5, 600, TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
        if let Some(btxt) = badge {
            let lw = ui.width(label, 13.5, 600);
            let bw = ui.width(btxt, 10.5, 600) + 14.0;
            let bl = (tx + lw + 10.0).min(tr - bw);
            let pill = [bl, card[1] + 11.0, bl + bw, card[1] + 28.0];
            ui.round(pill, 8.5, lerp(fill, ACCENT, 0.28), ACCENT);
            ui.text(btxt, pill, 10.5, 600, TEXT, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
        ui.text(desc, [tx, card[1] + 32.0, tr, card[3] - 7.0], 11.5, 400, DIM, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
    }

    if !first_time {
        button(ui, cancel, t!("Отмена", "Cancel", ja: "キャンセル", zh: "取消", tw: "取消", ko: "취소"), 1, hot(ID_PREF_CANCEL));
    }
    let save_lbl = if saving {
        t!("Сохранение…", "Saving…", ja: "保存中…", zh: "保存中…", tw: "儲存中…", ko: "저장 중…")
    } else {
        t!("Сохранить", "Save preference", ja: "この設定で保存", zh: "保存设置", tw: "儲存設定", ko: "설정 저장")
    };
    button(ui, save, save_lbl, if saving { 3 } else { 0 }, hot(ID_PREF_SAVE));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_time_prompt_only_fires_when_installed_and_unasked() {
        assert!(should_prompt_first_time(true, false, true, false));
        assert!(!should_prompt_first_time(false, false, true, false));
        assert!(!should_prompt_first_time(true, true, true, false));
        assert!(!should_prompt_first_time(true, false, false, false));
        assert!(!should_prompt_first_time(true, false, true, true));
    }

    #[test]
    fn cycle_mode_wraps_in_both_directions() {
        assert_eq!(cycle_mode(UpdateMode::NotifyOnly, true), UpdateMode::AutoInstall);
        assert_eq!(cycle_mode(UpdateMode::AutoInstall, true), UpdateMode::Off);
        assert_eq!(cycle_mode(UpdateMode::Off, true), UpdateMode::NotifyOnly);
        assert_eq!(cycle_mode(UpdateMode::NotifyOnly, false), UpdateMode::Off);
        assert_eq!(cycle_mode(UpdateMode::Off, false), UpdateMode::AutoInstall);
        assert_eq!(cycle_mode(UpdateMode::AutoInstall, false), UpdateMode::NotifyOnly);
    }

    #[test]
    fn pref_boxes_place_three_non_overlapping_cards_inside_modal() {
        let (panel, cards, cancel, save) = pref_boxes(WIN_W);
        assert!(panel[0] >= 0.0 && panel[2] <= WIN_W);
        assert!(panel[1] >= 0.0 && panel[3] <= WIN_H);
        assert!(cards[0][3] < cards[1][1] && cards[1][3] < cards[2][1]);
        assert!(cards[2][3] < save[1]);
        assert!(cancel[2] < save[0]);
    }
}
