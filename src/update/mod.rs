//! Automatic updates without a UAC prompt: a scheduled task runs `WinRust.exe autoupdate watch` as SYSTEM every hour.
//! It reads the latest release's signed manifest (manifest.rs), downloads only the exes whose hash differs from the
//! installed copy, checks each against the manifest and swaps it in. Nothing new is installed and no setting is changed:
//! only files that are already in Program Files get replaced.
//!
//! A running exe cannot be overwritten but can be renamed: the old one becomes `<name>.exe.old` (deleted on the next run)
//! and the new one is used from the program's next start (sign-in, reboot, or when rs-shell restarts it).
use crate::*;
mod engine;
mod manifest;
mod schedule;
mod swap;
pub(crate) use swap::target_files;
use engine::{ReleaseTransport, apply_targets, needs_update, place_own};
use i18n::install::{ARP_KEY as ARP, home, self_exe, version_file};
use manifest::sha256_hex;

/// The owner's ed25519 public key (`winrust-sign keygen`). The private half never enters the repository.
const KEY: &str = include_str!("../../update-key.pub");
pub(crate) const BASE: &str = i18n::install::RELEASE_BASE;
const TASK: &str = "WinRust-update";
const UPDATER_LNK: &str = "WinRust Updater";

mod apply;
mod locks;
mod settings;
mod release_targets;
mod stage2;
mod watch;

use release_targets::*;

pub(crate) use apply::{autoupdate, autoupdate_apply};
pub(crate) use settings::{
    manual_check, probe_latest, set_autoupdate, set_notify_only, tracked_version, updater_sync,
};
pub(crate) use release_targets::StaleCheck;
pub(crate) use watch::{
    autoupdate_watch, current, internet_online, NOTIFY_SUPPRESSED,
};
