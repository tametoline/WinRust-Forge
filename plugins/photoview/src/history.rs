//! Records PhotoView deletions into Rust Explorer's shared operation history timeline
//! (`%APPDATA%\rust-explorer\history.jsonl`) and notifies open Explorer windows to refresh.
//!
//! Runs off the UI thread after `SHFileOperationW(FO_DELETE | FOF_ALLOWUNDO)` succeeds:
//! - Locates the freshly created `$I`/`$R` entry in `$Recycle.Bin\<user SID>` (opening only `$I`
//!   files modified since right before the delete so even huge Recycle Bins resolve in <1 ms).
//! - Records a full revertible `"delete"` (`RecycleItem`) entry so Explorer's History popup can
//!   both show the card AND restore/redo the deleted photo.
//! - Falls back to `"perm_delete"` if the file bypassed the Recycle Bin (e.g. Shift+Delete or
//!   a drive/share without a Recycle Bin).

use std::{
    env,
    fs::{self, OpenOptions},
    io::Write,
    path::{Component, Path, PathBuf, Prefix},
    ptr,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, LocalFree},
    Security::{
        Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
    UI::WindowsAndMessaging::{HWND_BROADCAST, PostMessageW, RegisterWindowMessageW},
};

const HISTORY_CHANGED_MSG: &str = "WinRustExplorer.HistoryChanged";

#[derive(Debug, PartialEq, Eq)]
struct RecycleEntry {
    info: PathBuf,
    data: PathBuf,
    orig: PathBuf,
    size: u64,
    deleted: u64,
}

/// Spawns a lightweight background worker to record `deleted_path` in Explorer's History timeline.
pub(crate) fn record_delete_async(deleted_path: PathBuf, started_at: SystemTime) {
    if cfg!(test) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("pv-history".into())
        .spawn(move || {
            record_delete_now(&deleted_path, started_at);
        });
}

fn record_delete_now(deleted_path: &Path, started_at: SystemTime) {
    let Some(hist_file) = history_file() else { return };
    let line = match find_recent_recycle_entry(deleted_path, started_at) {
        Some(rec) => encode_recycle_line(next_entry_id(), now_unix_secs(), &rec),
        None => encode_perm_delete_line(next_entry_id(), now_unix_secs(), deleted_path),
    };
    if append_line(&hist_file, &line).is_ok() {
        broadcast_changed();
    }
}

fn history_file() -> Option<PathBuf> {
    let appdata = env::var_os("APPDATA")?;
    Some(PathBuf::from(appdata).join("rust-explorer").join("history.jsonl"))
}

fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{line}")
}

fn broadcast_changed() {
    let name: Vec<u16> = HISTORY_CHANGED_MSG.encode_utf16().chain([0]).collect();
    unsafe {
        let msg = RegisterWindowMessageW(name.as_ptr());
        if msg != 0 {
            PostMessageW(HWND_BROADCAST, msg, 0, 0);
        }
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn next_entry_id() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) & 0xFFFF;
    // Offset low bits by 0x8000 so IDs generated in the same millisecond as rust-explorer never collide.
    (ms << 16) | (0x8000 | (seq & 0x7FFF))
}

fn drive_root(p: &Path) -> Option<String> {
    match p.components().next()? {
        Component::Prefix(pre) => match pre.kind() {
            Prefix::Disk(b) | Prefix::VerbatimDisk(b) => Some(format!("{}:\\", b as char)),
            _ => None,
        },
        _ => None,
    }
}

fn norm_path(p: &Path) -> String {
    let raw = p.to_string_lossy();
    let s = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    s.trim_end_matches(['\\', '/']).to_lowercase()
}

/// Parses a Windows Recycle Bin `$I` metadata file (version 1 up to Win 8, version 2 since Win 10).
fn parse_recycle_info(b: &[u8]) -> Option<(u64, u64, String)> {
    let u = |o: usize| b.get(o..o + 8).map(|s| u64::from_le_bytes(s.try_into().unwrap()));
    let (ver, size, time) = (u(0)?, u(8)?, u(16)?);
    let (start, n): (usize, usize) = match ver {
        1 => (24, 260),
        2 => (28, u32::from_le_bytes(b.get(24..28)?.try_into().ok()?) as usize),
        _ => return None,
    };
    let raw = b.get(start..start.checked_add(n.checked_mul(2)?)?)?;
    let chars: Vec<u16> = raw
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&c| c != 0)
        .collect();
    (!chars.is_empty()).then(|| (size, time, String::from_utf16_lossy(&chars)))
}

fn user_sid() -> Option<String> {
    unsafe {
        let mut tok = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
            return None;
        }
        let mut buf = [0u64; 64];
        let mut need = 0;
        let ok = GetTokenInformation(
            tok,
            TokenUser,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as u32,
            &mut need,
        ) != 0;
        CloseHandle(tok);
        if !ok {
            return None;
        }
        let mut s = ptr::null_mut();
        if ConvertSidToStringSidW((*(buf.as_ptr() as *const TOKEN_USER)).User.Sid, &mut s) == 0 {
            return None;
        }
        let mut len = 0usize;
        while *s.add(len) != 0 {
            len += 1;
        }
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(s, len));
        LocalFree(s.cast());
        Some(out)
    }
}

fn find_recent_recycle_entry(orig: &Path, started_at: SystemTime) -> Option<RecycleEntry> {
    let root = drive_root(orig)?;
    let sid = user_sid()?;
    let bin_dir = PathBuf::from(format!(r"{root}$Recycle.Bin\{sid}"));
    find_recent_in_dir(&bin_dir, orig, started_at)
}

fn find_recent_in_dir(bin_dir: &Path, orig: &Path, started_at: SystemTime) -> Option<RecycleEntry> {
    let target = norm_path(orig);
    let cutoff = started_at.checked_sub(Duration::from_secs(10)).unwrap_or(UNIX_EPOCH);
    let rd = fs::read_dir(bin_dir).ok()?;
    let mut best: Option<RecycleEntry> = None;

    for entry in rd.flatten() {
        let fname = entry.file_name();
        let Some(name_str) = fname.to_str() else { continue };
        let Some(rest) = name_str.strip_prefix("$I") else { continue };
        // Skip older $I files without opening them using directory-cached metadata timestamps.
        if let Ok(meta) = entry.metadata()
            && let Ok(mtime) = meta.modified()
            && mtime < cutoff
        {
            continue;
        }
        let info_path = entry.path();
        let Ok(bytes) = fs::read(&info_path) else { continue };
        let Some((size, deleted, parsed_orig)) = parse_recycle_info(&bytes) else { continue };
        if norm_path(Path::new(&parsed_orig)) != target {
            continue;
        }
        let data_path = info_path.with_file_name(format!("$R{rest}"));
        if fs::symlink_metadata(&data_path).is_err() {
            continue;
        }
        if best.as_ref().is_none_or(|b| deleted >= b.deleted) {
            best = Some(RecycleEntry {
                info: info_path,
                data: data_path,
                orig: PathBuf::from(parsed_orig),
                size,
                deleted,
            });
        }
    }
    best
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn encode_recycle_line(id: u64, ts_secs: u64, rec: &RecycleEntry) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(240);
    let _ = write!(
        s,
        "{{\"id\":{id},\"ts\":{ts_secs},\"k\":\"delete\",\"n\":1,\"tr\":false,\"rv\":false,\"p\":[{{\"i\":"
    );
    push_json_str(&mut s, &rec.info.to_string_lossy());
    s.push_str(",\"d\":");
    push_json_str(&mut s, &rec.data.to_string_lossy());
    s.push_str(",\"o\":");
    push_json_str(&mut s, &rec.orig.to_string_lossy());
    let _ = write!(s, ",\"sz\":{},\"dt\":{},\"dr\":false}}]}}", rec.size, rec.deleted);
    s
}

fn encode_perm_delete_line(id: u64, ts_secs: u64, path: &Path) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(160);
    let _ = write!(
        s,
        "{{\"id\":{id},\"ts\":{ts_secs},\"k\":\"perm_delete\",\"n\":1,\"tr\":false,\"rv\":false,\"p\":["
    );
    push_json_str(&mut s, &path.to_string_lossy());
    s.push_str("]}");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_v2_info(size: u64, deleted: u64, orig: &str) -> Vec<u8> {
        let wide: Vec<u16> = orig.encode_utf16().chain([0]).collect();
        let mut out = Vec::with_capacity(28 + wide.len() * 2);
        out.extend_from_slice(&2u64.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&deleted.to_le_bytes());
        out.extend_from_slice(&(wide.len() as u32).to_le_bytes());
        for c in wide {
            out.extend_from_slice(&c.to_le_bytes());
        }
        out
    }

    #[test]
    fn finds_newest_matching_recycle_entry_and_formats_explorer_compatible_jsonl() {
        let dir = env::temp_dir().join(format!("pv-history-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let orig = PathBuf::from(r#"D:\Photos\風景 "01".png"#);
        let older_i = dir.join("$IAAA111.png");
        let older_r = dir.join("$RAAA111.png");
        let newer_i = dir.join("$IBBB222.png");
        let newer_r = dir.join("$RBBB222.png");
        let other_i = dir.join("$ICCC333.png");
        let other_r = dir.join("$RCCC333.png");

        fs::write(&older_i, make_v2_info(1234, 100, &orig.to_string_lossy())).unwrap();
        fs::write(&older_r, b"old").unwrap();
        fs::write(&newer_i, make_v2_info(5678, 200, &orig.to_string_lossy())).unwrap();
        fs::write(&newer_r, b"new").unwrap();
        fs::write(&other_i, make_v2_info(999, 300, r"D:\Photos\other.png")).unwrap();
        fs::write(&other_r, b"other").unwrap();

        let found = find_recent_in_dir(&dir, &orig, SystemTime::now()).expect("should match newest");
        assert_eq!(found.info, newer_i);
        assert_eq!(found.data, newer_r);
        assert_eq!(found.size, 5678);
        assert_eq!(found.deleted, 200);

        let line = encode_recycle_line(42, 1_700_000_000, &found);
        assert!(line.contains(r#""k":"delete""#));
        assert!(line.contains(r#""sz":5678,"dt":200,"dr":false"#));
        assert!(line.contains(r#"風景 \"01\".png"#));
        assert!(!line.contains('\n'));

        let perm = encode_perm_delete_line(43, 1_700_000_001, &orig);
        assert!(perm.contains(r#""k":"perm_delete""#));
        assert!(perm.contains(r#"D:\\Photos\\風景 \"01\".png"#));

        let _ = fs::remove_dir_all(&dir);
    }
}
