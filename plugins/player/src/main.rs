#![windows_subsystem = "windows"]
#![allow(dead_code, unused_imports)]
//! Standalone WinRust-Forge Media Player (`player.exe [file]`).
//! Reuses the shared player engine, MFPlay audio/video backend, single-instance handover,
//! and WinRust themed window chrome without bundling unrelated Windows accessories.

#[path = "../../wintools/src/anim.rs"]
mod anim;
#[path = "../../wintools/src/draw.rs"]
mod draw;
#[path = "../../wintools/src/gui/mod.rs"]
mod gui;
#[path = "../../wintools/src/player/mod.rs"]
mod player;
#[path = "../../wintools/src/richedit.rs"]
mod richedit;
#[path = "../../wintools/src/theme/mod.rs"]
mod theme;

mod notepad {
    #[path = "../../../wintools/src/notepad/codec.rs"]
    mod codec;
    pub use codec::{decode, write_atomic};
}

/// Keeps tool index 7 aligned with `gui` / `theme` icon lookup (`player` = resource id 7 & 700..727).
const TOOLS: [&str; 8] = ["notepad", "calc", "regedit", "events", "devices", "disks", "player", "notify"];

fn main() {
    let file = std::env::args_os().nth(1).map(std::path::PathBuf::from);
    gui::ICON.store(7, std::sync::atomic::Ordering::Relaxed);
    unsafe {
        windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(
            gui::w("WinRust.player").as_ptr(),
        );
    }
    theme::load();
    player::run(file);
}
