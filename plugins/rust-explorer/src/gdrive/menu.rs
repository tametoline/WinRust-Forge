//! Google Drive (`DriveFS 28 or later`) COM context menu bridge for WinRust's quick right-click menu.
//! Queries the live Offline Access options ("オフラインで使用可能にする" / "オンラインでのみ使用可能にする")
//! on a short-lived STA helper thread with a bounded timeout, keeping the exact `IContextMenu` instance alive
//! until the user either invokes an item or dismisses the menu.

use super::{GDriveState, context_menu_clsid, is_gdrive_path};
use crate::sh;
use std::ffi::c_void;
use std::mem::size_of;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;
use windows::core::{Interface, PCSTR};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::UI::Shell::{
    CMF_NORMAL, CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX, CMIC_MASK_PTINVOKE,
    IContextMenu, IShellExtInit,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, DestroyMenu, GetMenuItemCount, GetMenuItemInfoW, GetMenuStringW,
    HMENU, MENUITEMINFOW, MF_BYPOSITION, MFS_CHECKED, MFS_DISABLED, MFS_GRAYED, MFT_SEPARATOR,
    MIIM_FTYPE, MIIM_ID, MIIM_STATE, MIIM_SUBMENU, SW_SHOWNORMAL,
};

const QUERY_TIMEOUT: Duration = Duration::from_millis(350);
const CMIC_MASK_NOASYNC: u32 = 0x0000_0100;

/// One live Google Drive Offline Access action discovered from `DriveFS 28 or later`.
#[derive(Clone, Debug)]
pub(crate) struct OfflineMenuItem {
    pub(crate) cmd_offset: usize,
    pub(crate) label: String,
    pub(crate) checked: bool,
    pub(crate) disabled: bool,
    pub(crate) badge: GDriveState,
}

struct InvokeReq {
    cmd_offset: usize,
    hwnd: isize,
    pt: (i32, i32),
}

/// Active DriveFS COM session tied to one open `quick_menu()` popup.
/// Dropping the session without calling `invoke()` signals the STA worker to clean up and exit.
pub(crate) struct GDriveMenuSession {
    items: Vec<OfflineMenuItem>,
    cmd_tx: mpsc::Sender<InvokeReq>,
}

impl GDriveMenuSession {
    /// Queries DriveFS's Offline Access items for `paths`.
    /// Returns `None` immediately (zero COM overhead) for non-Google-Drive paths, or if DriveFS isn't running / times out.
    pub(crate) fn query(paths: &[PathBuf]) -> Option<Self> {
        if paths.is_empty() || !paths.iter().all(|p| is_gdrive_path(p)) {
            return None;
        }
        let clsid = context_menu_clsid()?;
        let owned_paths = paths.to_vec();
        let (info_tx, info_rx) = mpsc::channel::<Option<Vec<OfflineMenuItem>>>();
        let (cmd_tx, cmd_rx) = mpsc::channel::<InvokeReq>();

        let spawned = std::thread::Builder::new()
            .name("rx-gdrive-menu".into())
            .spawn(move || unsafe {
                struct OleGuard(bool);
                impl Drop for OleGuard {
                    fn drop(&mut self) { if self.0 { unsafe { OleUninitialize(); } } }
                }
                let _ole = OleGuard(OleInitialize(None).is_ok());

                let built = (|| -> windows::core::Result<(IContextMenu, HMENU, Vec<OfflineMenuItem>)> {
                    let data = sh::data_object_for(std::ptr::null_mut(), &owned_paths)?;
                    let ext: IShellExtInit = CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER)?;
                    ext.Initialize(None, Some(&data), None)?;
                    let cm: IContextMenu = ext.cast()?;
                    let hmenu = CreatePopupMenu()?;
                    if let Err(e) = cm.QueryContextMenu(hmenu, 0, 1, 0x7FFF, CMF_NORMAL).ok()
                        && GetMenuItemCount(Some(hmenu)) <= 0
                    {
                        let _ = DestroyMenu(hmenu);
                        return Err(e);
                    }
                    let items = extract_offline_items(hmenu);
                    if items.is_empty() {
                        let _ = DestroyMenu(hmenu);
                        return Ok((cm, HMENU::default(), Vec::new()));
                    }
                    Ok((cm, hmenu, items))
                })();

                let (cm, hmenu, items) = match built {
                    Ok(v) if !v.2.is_empty() => v,
                    _ => {
                        let _ = info_tx.send(None);
                        return;
                    }
                };
                if info_tx.send(Some(items)).is_err() {
                    let _ = DestroyMenu(hmenu);
                    return;
                }
                if let Ok(req) = cmd_rx.recv() {
                    let ci = CMINVOKECOMMANDINFOEX {
                        cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                        fMask: CMIC_MASK_PTINVOKE | CMIC_MASK_NOASYNC,
                        hwnd: HWND(req.hwnd as *mut c_void),
                        lpVerb: PCSTR(req.cmd_offset as *const u8),
                        nShow: SW_SHOWNORMAL.0,
                        ptInvoke: POINT { x: req.pt.0, y: req.pt.1 },
                        ..Default::default()
                    };
                    let _ = cm.InvokeCommand(&ci as *const _ as *const CMINVOKECOMMANDINFO);
                }
                let _ = DestroyMenu(hmenu);
                drop(cm);
            });
        if spawned.is_err() { return None; }

        let items = info_rx.recv_timeout(QUERY_TIMEOUT).ok()??;
        if items.is_empty() { return None; }
        Some(Self { items, cmd_tx })
    }

    pub(crate) fn items(&self) -> &[OfflineMenuItem] {
        &self.items
    }

    /// Invokes item `idx` on the live STA `IContextMenu` instance without blocking the UI thread.
    pub(crate) fn invoke(self, hwnd: windows_sys::Win32::Foundation::HWND, idx: usize, pt: windows_sys::Win32::Foundation::POINT) -> bool {
        let Some(item) = self.items.get(idx) else { return false };
        if item.disabled { return false; }
        self.cmd_tx.send(InvokeReq { cmd_offset: item.cmd_offset, hwnd: hwnd as isize, pt: (pt.x, pt.y) }).is_ok()
    }
}

/// Classifies a Google Drive Offline Access child item as Offline (green check) vs Online-only (cloud).
pub(crate) fn classify_offline_badge(index: usize, cmd_offset: usize, label: &str) -> GDriveState {
    let lower = label.to_lowercase();
    if lower.contains("オンライン") || lower.contains("online only") || lower.contains("online-only") {
        return GDriveState::Cloud;
    }
    if lower.contains("オフライン") || lower.contains("available offline") || lower.contains("offline") {
        return GDriveState::Offline;
    }
    // DriveFS standard command offsets: 7 (id 8) = Make available offline, 8 (id 9) = Online only;
    // fallback to position 0 = Offline, 1 = Online only.
    match cmd_offset {
        7 => GDriveState::Offline,
        8 => GDriveState::Cloud,
        _ if index == 0 => GDriveState::Offline,
        _ => GDriveState::Cloud,
    }
}

unsafe fn menu_text(hmenu: HMENU, pos: u32) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetMenuStringW(hmenu, pos, Some(&mut buf), MF_BYPOSITION) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize]).replace('&', "")
}

/// Scans the `HMENU` populated by `DriveFS 28 or later` and extracts the 2-item Offline Access submenu.
unsafe fn extract_offline_items(root: HMENU) -> Vec<OfflineMenuItem> {
    let count = unsafe { GetMenuItemCount(Some(root)) }.max(0) as u32;
    let mut best: Option<(u8, Vec<OfflineMenuItem>)> = None;

    for pos in 0..count {
        let mut mi = MENUITEMINFOW {
            cbSize: size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_SUBMENU | MIIM_FTYPE,
            ..Default::default()
        };
        if unsafe { GetMenuItemInfoW(root, pos, true, &mut mi) }.is_err() { continue; }
        if mi.hSubMenu.is_invalid() || (mi.fType.0 & MFT_SEPARATOR.0) != 0 { continue; }

        let sub = mi.hSubMenu;
        let sub_count = unsafe { GetMenuItemCount(Some(sub)) }.max(0) as u32;
        let mut children = Vec::new();
        for j in 0..sub_count {
            let mut smi = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_ID | MIIM_STATE | MIIM_FTYPE | MIIM_SUBMENU,
                ..Default::default()
            };
            if unsafe { GetMenuItemInfoW(sub, j, true, &mut smi) }.is_err() { continue; }
            if !smi.hSubMenu.is_invalid() || (smi.fType.0 & MFT_SEPARATOR.0) != 0 { continue; }
            if smi.wID == 0 || smi.wID > 0x7FFF { continue; }
            let label = unsafe { menu_text(sub, j) };
            if label.is_empty() { continue; }
            let cmd_offset = (smi.wID - 1) as usize;
            let checked = (smi.fState.0 & MFS_CHECKED.0) != 0;
            let disabled = (smi.fState.0 & (MFS_DISABLED.0 | MFS_GRAYED.0)) != 0;
            let badge = classify_offline_badge(children.len(), cmd_offset, &label);
            children.push(OfflineMenuItem { cmd_offset, label, checked, disabled, badge });
        }

        if children.len() != 2 { continue; }
        let title = unsafe { menu_text(root, pos) }.to_lowercase();
        let score = if title.contains("オフライン") || title.contains("offline") {
            3
        } else if children[0].cmd_offset == 7 && children[1].cmd_offset == 8 {
            2
        } else {
            1
        };
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, children));
        }
    }

    best.map_or_else(Vec::new, |(_, v)| v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_offline_and_online_labels_across_locales() {
        assert_eq!(classify_offline_badge(0, 7, "オフラインで使用可能にする"), GDriveState::Offline);
        assert_eq!(classify_offline_badge(1, 8, "オンラインでのみ使用可能にする"), GDriveState::Cloud);
        assert_eq!(classify_offline_badge(0, 7, "Available offline"), GDriveState::Offline);
        assert_eq!(classify_offline_badge(1, 8, "Online only"), GDriveState::Cloud);
        // Unknown locale falls back to standard DriveFS offsets / positions
        assert_eq!(classify_offline_badge(0, 7, "Hors connexion"), GDriveState::Offline);
        assert_eq!(classify_offline_badge(1, 8, "En ligne uniquement"), GDriveState::Cloud);
    }

    #[test]
    fn non_gdrive_query_returns_none_immediately() {
        assert!(GDriveMenuSession::query(&[]).is_none());
        assert!(GDriveMenuSession::query(&[PathBuf::from(r"C:\Windows")]).is_none());
    }

    #[test]
    fn live_gdrive_menu_session_reports_offline_and_cloud_states() {
        let (Some(cloud_dir), Some(offline_dir)) = (
            std::env::var_os("WINRUST_TEST_GDRIVE_CLOUD").map(PathBuf::from),
            std::env::var_os("WINRUST_TEST_GDRIVE_OFFLINE").map(PathBuf::from),
        ) else {
            return;
        };
        if !cloud_dir.exists() || !offline_dir.exists() { return; }

        let s_cloud = GDriveMenuSession::query(std::slice::from_ref(&cloud_dir)).expect("cloud menu");
        assert_eq!(s_cloud.items().len(), 2);
        assert_eq!(s_cloud.items()[0].badge, GDriveState::Offline);
        assert!(!s_cloud.items()[0].checked && !s_cloud.items()[0].disabled);
        assert_eq!(s_cloud.items()[1].badge, GDriveState::Cloud);
        assert!(s_cloud.items()[1].checked && !s_cloud.items()[1].disabled);
        drop(s_cloud);

        let s_off = GDriveMenuSession::query(std::slice::from_ref(&offline_dir)).expect("offline menu");
        assert_eq!(s_off.items().len(), 2);
        assert!(s_off.items()[0].checked && !s_off.items()[0].disabled);
        assert!(!s_off.items()[1].checked && !s_off.items()[1].disabled);
        drop(s_off);

        let s_mix = GDriveMenuSession::query(&[cloud_dir, offline_dir]).expect("mixed menu");
        assert_eq!(s_mix.items().len(), 2);
        assert!(!s_mix.items()[0].checked && !s_mix.items()[1].checked);
        drop(s_mix);
    }
}
