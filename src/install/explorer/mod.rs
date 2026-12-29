//! Minimal per-user folder verb backup/restore helpers for standalone `rust-explorer-app` (`default_filer.rs`).
pub(crate) const RX_FOLDERS: [&str; 3] = [
    r"HKCU\Software\Classes\Directory\shell\open",
    r"HKCU\Software\Classes\Folder\shell\open",
    r"HKCU\Software\Classes\Drive\shell\open",
];

pub(crate) mod folder_backup;
pub(crate) mod folder_bindings;
