//! Persistent JSONL storage for Explorer operation history (`%APPDATA%\rust-explorer\history.jsonl`).
//!
//! Zero external crates, zero startup disk I/O (loaded lazily only when the History pane is opened),
//! and O(1) append-only recording whenever a file operation completes.
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) const MAX_ENTRIES: usize = 300;
pub(crate) const MAX_ITEMS_PER_ENTRY: usize = 200;
const PREVIEW_TRUNCATED_ITEMS: usize = 24;
const COMPACT_THRESHOLD_BYTES: u64 = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpKind {
    Rename,
    BatchRename,
    Move,
    Copy,
    Delete,
    PermanentDelete,
    Create,
}

impl OpKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Rename => "rename",
            Self::BatchRename => "batch_rename",
            Self::Move => "move",
            Self::Copy => "copy",
            Self::Delete => "delete",
            Self::PermanentDelete => "perm_delete",
            Self::Create => "create",
        }
    }

    pub(crate) fn from_str(s: &str) -> Option<Self> {
        match s {
            "rename" => Some(Self::Rename),
            "batch_rename" => Some(Self::BatchRename),
            "move" => Some(Self::Move),
            "copy" => Some(Self::Copy),
            "delete" => Some(Self::Delete),
            "perm_delete" => Some(Self::PermanentDelete),
            "create" => Some(Self::Create),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CopyItem {
    pub(crate) src: PathBuf,
    pub(crate) dst: PathBuf,
    pub(crate) stamp: Option<(u64, u64)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecycleItem {
    pub(crate) info: PathBuf,
    pub(crate) data: PathBuf,
    pub(crate) orig: PathBuf,
    pub(crate) size: u64,
    pub(crate) deleted: u64,
    pub(crate) dir: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EntryPayload {
    Rename { from: PathBuf, to: PathBuf },
    Renames(Vec<(PathBuf, PathBuf)>),
    Move(Vec<(PathBuf, PathBuf)>),
    Copy(Vec<CopyItem>),
    Recycle(Vec<RecycleItem>),
    PermanentDelete(Vec<PathBuf>),
    Create { path: PathBuf, dir: bool, size: u64, mtime_ns: Option<u128> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HistoryEntry {
    pub(crate) id: u64,
    pub(crate) ts_secs: u64,
    pub(crate) kind: OpKind,
    pub(crate) total_count: usize,
    pub(crate) truncated: bool,
    pub(crate) payload: EntryPayload,
    pub(crate) reverted: bool,
    pub(crate) reverted_ts: Option<u64>,
}

impl HistoryEntry {
    pub(crate) fn can_revert(&self) -> bool {
        !self.reverted
            && !self.truncated
            && !matches!(self.kind, OpKind::PermanentDelete)
    }

    pub(crate) fn can_redo(&self) -> bool {
        if !self.reverted || self.truncated {
            return false;
        }
        match &self.payload {
            EntryPayload::PermanentDelete(_) => false,
            // Non-empty ShellNew template files cannot be reconstructed once deleted.
            EntryPayload::Create { dir, size, .. } => *dir || *size == 0,
            _ => true,
        }
    }

    /// Returns `(directory, optional_item_name_to_select)` when clicking a card to jump to the change.
    pub(crate) fn jump_target(&self) -> Option<(PathBuf, Option<String>)> {
        let split = |p: &Path, select: bool| -> Option<(PathBuf, Option<String>)> {
            let parent = p.parent().filter(|d| !d.as_os_str().is_empty());
            match parent {
                Some(d) => {
                    let item = select
                        .then(|| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                        .flatten();
                    Some((d.to_path_buf(), item))
                }
                None => Some((p.to_path_buf(), None)),
            }
        };
        match &self.payload {
            EntryPayload::Rename { from, to } => split(if self.reverted { from } else { to }, true),
            EntryPayload::Renames(v) => v.first().and_then(|(f, t)| split(if self.reverted { f } else { t }, true)),
            EntryPayload::Move(v) => v.first().and_then(|(f, t)| split(if self.reverted { f } else { t }, true)),
            EntryPayload::Copy(v) => v.first().and_then(|c| split(if self.reverted { &c.src } else { &c.dst }, true)),
            EntryPayload::Recycle(v) => v.first().and_then(|r| split(&r.orig, self.reverted)),
            EntryPayload::PermanentDelete(v) => v.first().and_then(|p| split(p, false)),
            EntryPayload::Create { path, .. } => split(path, !self.reverted),
        }
    }

    /// Folder to open when clicking a card.
    pub(crate) fn jump_folder(&self) -> Option<PathBuf> {
        self.jump_target().map(|(dir, _)| dir)
    }
}

pub(crate) fn now_unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub(crate) fn next_entry_id() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) & 0xFFFF;
    (ms << 16) | seq
}

pub(crate) fn history_file() -> PathBuf {
    crate::place_file().with_file_name("history.jsonl")
}

pub(crate) fn height_file() -> PathBuf {
    crate::place_file().with_file_name("history-popup-h")
}

pub(crate) fn build_entry(kind: OpKind, mut payload: EntryPayload) -> HistoryEntry {
    let (total_count, truncated) = match &mut payload {
        EntryPayload::Rename { .. } => (1, false),
        EntryPayload::Create { .. } => (1, false),
        EntryPayload::Renames(v) | EntryPayload::Move(v) => {
            let n = v.len();
            if n > MAX_ITEMS_PER_ENTRY {
                v.truncate(PREVIEW_TRUNCATED_ITEMS);
                (n, true)
            } else {
                (n, false)
            }
        }
        EntryPayload::Copy(v) => {
            let n = v.len();
            if n > MAX_ITEMS_PER_ENTRY {
                v.truncate(PREVIEW_TRUNCATED_ITEMS);
                (n, true)
            } else {
                (n, false)
            }
        }
        EntryPayload::Recycle(v) => {
            let n = v.len();
            if n > MAX_ITEMS_PER_ENTRY {
                v.truncate(PREVIEW_TRUNCATED_ITEMS);
                (n, true)
            } else {
                (n, false)
            }
        }
        EntryPayload::PermanentDelete(v) => {
            let n = v.len();
            if n > PREVIEW_TRUNCATED_ITEMS {
                v.truncate(PREVIEW_TRUNCATED_ITEMS);
                (n, true)
            } else {
                (n, false)
            }
        }
    };
    HistoryEntry {
        id: next_entry_id(),
        ts_secs: now_unix_secs(),
        kind,
        total_count: total_count.max(1),
        truncated,
        payload,
        reverted: false,
        reverted_ts: None,
    }
}

/// Loads entries from `path`, newest first (skipping any corrupted line gracefully).
pub(crate) fn load_from(path: &Path) -> Vec<HistoryEntry> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut entries: Vec<HistoryEntry> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(decode_line)
        .collect();
    if entries.len() > MAX_ENTRIES {
        let drop_n = entries.len() - MAX_ENTRIES;
        entries.drain(0..drop_n);
    }
    entries.reverse(); // newest first for timeline display
    entries
}

/// Appends one entry in O(1) time; compacts only when the file grows past `COMPACT_THRESHOLD_BYTES`.
pub(crate) fn append_to(path: &Path, entry: &HistoryEntry) {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let line = encode_line(entry);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
    if fs::metadata(path).is_ok_and(|m| m.len() > COMPACT_THRESHOLD_BYTES) {
        let entries = load_from(path);
        save_all_newest_first(path, &entries);
    }
}

/// Atomically rewrites `path` from a newest-first slice (keeps at most `MAX_ENTRIES`).
pub(crate) fn save_all_newest_first(path: &Path, newest_first: &[HistoryEntry]) {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let keep = newest_first.len().min(MAX_ENTRIES);
    let mut out = String::with_capacity(keep * 180);
    // Stored oldest -> newest on disk so append_to preserves chronological order.
    for e in newest_first[..keep].iter().rev() {
        out.push_str(&encode_line(e));
        out.push('\n');
    }
    let tmp = path.with_extension("jsonl.tmp");
    if fs::write(&tmp, out).is_ok() {
        if fs::rename(&tmp, path).is_err() {
            let _ = fs::remove_file(path);
            let _ = fs::rename(&tmp, path);
        }
    }
}

pub(crate) fn update_entry_in(
    path: &Path,
    id: u64,
    reverted: bool,
    ts: Option<u64>,
    updated_payload: Option<EntryPayload>,
) -> Vec<HistoryEntry> {
    let mut entries = load_from(path);
    for e in &mut entries {
        if e.id == id {
            e.reverted = reverted;
            e.reverted_ts = ts;
            if let Some(p) = updated_payload {
                e.payload = p;
            }
            break;
        }
    }
    save_all_newest_first(path, &entries);
    entries
}

pub(crate) fn clear_file(path: &Path) {
    let _ = fs::remove_file(path);
}

// ---------- minimal zero-dependency JSONL codec ----------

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

fn push_path(out: &mut String, p: &Path) {
    push_json_str(out, &p.to_string_lossy());
}

pub(crate) fn encode_line(e: &HistoryEntry) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(200);
    let _ = write!(
        s,
        "{{\"id\":{},\"ts\":{},\"k\":\"{}\",\"n\":{},\"tr\":{},\"rv\":{}",
        e.id,
        e.ts_secs,
        e.kind.as_str(),
        e.total_count,
        e.truncated,
        e.reverted,
    );
    if let Some(rts) = e.reverted_ts {
        let _ = write!(s, ",\"rts\":{rts}");
    }
    s.push_str(",\"p\":");
    match &e.payload {
        EntryPayload::Rename { from, to } => {
            s.push_str("{\"f\":");
            push_path(&mut s, from);
            s.push_str(",\"t\":");
            push_path(&mut s, to);
            s.push('}');
        }
        EntryPayload::Renames(pairs) | EntryPayload::Move(pairs) => {
            s.push('[');
            for (i, (f, t)) in pairs.iter().enumerate() {
                if i > 0 { s.push(','); }
                s.push('[');
                push_path(&mut s, f);
                s.push(',');
                push_path(&mut s, t);
                s.push(']');
            }
            s.push(']');
        }
        EntryPayload::Copy(items) => {
            s.push('[');
            for (i, it) in items.iter().enumerate() {
                if i > 0 { s.push(','); }
                s.push_str("{\"s\":");
                push_path(&mut s, &it.src);
                s.push_str(",\"d\":");
                push_path(&mut s, &it.dst);
                if let Some((c, sum)) = it.stamp {
                    let _ = write!(s, ",\"sc\":{c},\"ss\":{sum}");
                }
                s.push('}');
            }
            s.push(']');
        }
        EntryPayload::Recycle(items) => {
            s.push('[');
            for (i, it) in items.iter().enumerate() {
                if i > 0 { s.push(','); }
                s.push_str("{\"i\":");
                push_path(&mut s, &it.info);
                s.push_str(",\"d\":");
                push_path(&mut s, &it.data);
                s.push_str(",\"o\":");
                push_path(&mut s, &it.orig);
                let _ = write!(s, ",\"sz\":{},\"dt\":{},\"dr\":{}", it.size, it.deleted, it.dir);
                s.push('}');
            }
            s.push(']');
        }
        EntryPayload::PermanentDelete(paths) => {
            s.push('[');
            for (i, p) in paths.iter().enumerate() {
                if i > 0 { s.push(','); }
                push_path(&mut s, p);
            }
            s.push(']');
        }
        EntryPayload::Create { path, dir, size, mtime_ns } => {
            s.push_str("{\"p\":");
            push_path(&mut s, path);
            let _ = write!(s, ",\"dr\":{dir},\"sz\":{size}");
            if let Some(ns) = mtime_ns {
                let _ = write!(s, ",\"mt\":\"{ns}\"");
            }
            s.push('}');
        }
    }
    s.push('}');
    s
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn new(s: &'a str) -> Self { Self { b: s.as_bytes(), i: 0 } }
    fn skip_ws(&mut self) { while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() { self.i += 1; } }
    fn peek(&mut self) -> Option<u8> { self.skip_ws(); self.b.get(self.i).copied() }
    fn expect(&mut self, c: u8) -> Option<()> {
        self.skip_ws();
        if self.b.get(self.i) == Some(&c) { self.i += 1; Some(()) } else { None }
    }

    fn parse_str(&mut self) -> Option<String> {
        self.expect(b'"')?;
        let mut out = String::new();
        while self.i < self.b.len() {
            let ch = self.b[self.i];
            self.i += 1;
            if ch == b'"' { return Some(out); }
            if ch == b'\\' {
                let esc = *self.b.get(self.i)?;
                self.i += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = std::str::from_utf8(self.b.get(self.i..self.i + 4)?).ok()?;
                        self.i += 4;
                        let code = u16::from_str_radix(hex, 16).ok()?;
                        if (0xD800..=0xDBFF).contains(&code)
                            && self.b.get(self.i..self.i + 2) == Some(b"\\u")
                        {
                            self.i += 2;
                            let hex2 = std::str::from_utf8(self.b.get(self.i..self.i + 4)?).ok()?;
                            self.i += 4;
                            let low = u16::from_str_radix(hex2, 16).ok()?;
                            let cp = 0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            out.push(char::from_u32(cp)?);
                        } else {
                            out.push(char::from_u32(code as u32)?);
                        }
                    }
                    _ => return None,
                }
            } else {
                // Multi-byte UTF-8 sequence starting at self.i - 1
                let start = self.i - 1;
                let s = std::str::from_utf8(&self.b[start..]).ok()?;
                let c = s.chars().next()?;
                out.push(c);
                self.i = start + c.len_utf8();
            }
        }
        None
    }

    fn parse_u64(&mut self) -> Option<u64> {
        self.skip_ws();
        let start = self.i;
        while self.i < self.b.len() && self.b[self.i].is_ascii_digit() { self.i += 1; }
        if self.i == start { return None; }
        std::str::from_utf8(&self.b[start..self.i]).ok()?.parse().ok()
    }

    fn parse_bool(&mut self) -> Option<bool> {
        self.skip_ws();
        if self.b[self.i..].starts_with(b"true") { self.i += 4; Some(true) }
        else if self.b[self.i..].starts_with(b"false") { self.i += 5; Some(false) }
        else { None }
    }

    fn skip_val(&mut self) -> Option<()> {
        match self.peek()? {
            b'"' => { self.parse_str()?; Some(()) }
            b'{' => {
                self.expect(b'{')?;
                if self.peek() == Some(b'}') { self.i += 1; return Some(()); }
                loop {
                    self.parse_str()?;
                    self.expect(b':')?;
                    self.skip_val()?;
                    match self.peek()? {
                        b',' => self.i += 1,
                        b'}' => { self.i += 1; return Some(()); }
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.expect(b'[')?;
                if self.peek() == Some(b']') { self.i += 1; return Some(()); }
                loop {
                    self.skip_val()?;
                    match self.peek()? {
                        b',' => self.i += 1,
                        b']' => { self.i += 1; return Some(()); }
                        _ => return None,
                    }
                }
            }
            b't' => { self.parse_bool()?; Some(()) }
            b'f' => { self.parse_bool()?; Some(()) }
            b'n' if self.b[self.i..].starts_with(b"null") => { self.i += 4; Some(()) }
            b'-' | b'0'..=b'9' => {
                if self.b[self.i] == b'-' { self.i += 1; }
                while self.i < self.b.len() && (self.b[self.i].is_ascii_digit() || matches!(self.b[self.i], b'.' | b'e' | b'E' | b'+' | b'-')) {
                    self.i += 1;
                }
                Some(())
            }
            _ => None,
        }
    }

    fn parse_pair_array(&mut self) -> Option<Vec<(PathBuf, PathBuf)>> {
        self.expect(b'[')?;
        let mut out = Vec::new();
        if self.peek() == Some(b']') { self.i += 1; return Some(out); }
        loop {
            self.expect(b'[')?;
            let f = PathBuf::from(self.parse_str()?);
            self.expect(b',')?;
            let t = PathBuf::from(self.parse_str()?);
            self.expect(b']')?;
            out.push((f, t));
            match self.peek()? {
                b',' => self.i += 1,
                b']' => { self.i += 1; return Some(out); }
                _ => return None,
            }
        }
    }

    fn parse_payload(&mut self, kind: OpKind) -> Option<EntryPayload> {
        match kind {
            OpKind::Rename => {
                self.expect(b'{')?;
                let (mut from, mut to) = (None, None);
                if self.peek() != Some(b'}') {
                    loop {
                        let k = self.parse_str()?;
                        self.expect(b':')?;
                        match k.as_str() {
                            "f" => from = Some(PathBuf::from(self.parse_str()?)),
                            "t" => to = Some(PathBuf::from(self.parse_str()?)),
                            _ => self.skip_val()?,
                        }
                        match self.peek()? { b',' => self.i += 1, b'}' => break, _ => return None }
                    }
                }
                self.expect(b'}')?;
                Some(EntryPayload::Rename { from: from?, to: to? })
            }
            OpKind::BatchRename => Some(EntryPayload::Renames(self.parse_pair_array()?)),
            OpKind::Move => Some(EntryPayload::Move(self.parse_pair_array()?)),
            OpKind::Copy => {
                self.expect(b'[')?;
                let mut out = Vec::new();
                if self.peek() == Some(b']') { self.i += 1; return Some(EntryPayload::Copy(out)); }
                loop {
                    self.expect(b'{')?;
                    let (mut src, mut dst, mut sc, mut ss) = (None, None, None, None);
                    if self.peek() != Some(b'}') {
                        loop {
                            let k = self.parse_str()?;
                            self.expect(b':')?;
                            match k.as_str() {
                                "s" => src = Some(PathBuf::from(self.parse_str()?)),
                                "d" => dst = Some(PathBuf::from(self.parse_str()?)),
                                "sc" => sc = Some(self.parse_u64()?),
                                "ss" => ss = Some(self.parse_u64()?),
                                _ => self.skip_val()?,
                            }
                            match self.peek()? { b',' => self.i += 1, b'}' => break, _ => return None }
                        }
                    }
                    self.expect(b'}')?;
                    out.push(CopyItem { src: src?, dst: dst?, stamp: sc.zip(ss) });
                    match self.peek()? { b',' => self.i += 1, b']' => { self.i += 1; return Some(EntryPayload::Copy(out)); } _ => return None }
                }
            }
            OpKind::Delete => {
                self.expect(b'[')?;
                let mut out = Vec::new();
                if self.peek() == Some(b']') { self.i += 1; return Some(EntryPayload::Recycle(out)); }
                loop {
                    self.expect(b'{')?;
                    let (mut info, mut data, mut orig, mut size, mut deleted, mut dir) = (None, None, None, 0u64, 0u64, false);
                    if self.peek() != Some(b'}') {
                        loop {
                            let k = self.parse_str()?;
                            self.expect(b':')?;
                            match k.as_str() {
                                "i" => info = Some(PathBuf::from(self.parse_str()?)),
                                "d" => data = Some(PathBuf::from(self.parse_str()?)),
                                "o" => orig = Some(PathBuf::from(self.parse_str()?)),
                                "sz" => size = self.parse_u64()?,
                                "dt" => deleted = self.parse_u64()?,
                                "dr" => dir = self.parse_bool()?,
                                _ => self.skip_val()?,
                            }
                            match self.peek()? { b',' => self.i += 1, b'}' => break, _ => return None }
                        }
                    }
                    self.expect(b'}')?;
                    out.push(RecycleItem { info: info?, data: data?, orig: orig?, size, deleted, dir });
                    match self.peek()? { b',' => self.i += 1, b']' => { self.i += 1; return Some(EntryPayload::Recycle(out)); } _ => return None }
                }
            }
            OpKind::PermanentDelete => {
                self.expect(b'[')?;
                let mut out = Vec::new();
                if self.peek() == Some(b']') { self.i += 1; return Some(EntryPayload::PermanentDelete(out)); }
                loop {
                    out.push(PathBuf::from(self.parse_str()?));
                    match self.peek()? { b',' => self.i += 1, b']' => { self.i += 1; return Some(EntryPayload::PermanentDelete(out)); } _ => return None }
                }
            }
            OpKind::Create => {
                self.expect(b'{')?;
                let (mut path, mut dir, mut size, mut mtime_ns) = (None, false, 0u64, None);
                if self.peek() != Some(b'}') {
                    loop {
                        let k = self.parse_str()?;
                        self.expect(b':')?;
                        match k.as_str() {
                            "p" => path = Some(PathBuf::from(self.parse_str()?)),
                            "dr" => dir = self.parse_bool()?,
                            "sz" => size = self.parse_u64()?,
                            "mt" => mtime_ns = self.parse_str()?.parse::<u128>().ok(),
                            _ => self.skip_val()?,
                        }
                        match self.peek()? { b',' => self.i += 1, b'}' => break, _ => return None }
                    }
                }
                self.expect(b'}')?;
                Some(EntryPayload::Create { path: path?, dir, size, mtime_ns })
            }
        }
    }
}

pub(crate) fn decode_line(line: &str) -> Option<HistoryEntry> {
    let mut p = Parser::new(line);
    p.expect(b'{')?;
    let (mut id, mut ts_secs, mut kind, mut total_count, mut truncated, mut reverted, mut reverted_ts) =
        (None, None, None, None, false, false, None);
    let mut payload_range: Option<usize> = None;
    let mut payload: Option<EntryPayload> = None;
    if p.peek() != Some(b'}') {
        loop {
            let k = p.parse_str()?;
            p.expect(b':')?;
            match k.as_str() {
                "id" => id = Some(p.parse_u64()?),
                "ts" => ts_secs = Some(p.parse_u64()?),
                "k" => kind = OpKind::from_str(&p.parse_str()?),
                "n" => total_count = Some(p.parse_u64()? as usize),
                "tr" => truncated = p.parse_bool()?,
                "rv" => reverted = p.parse_bool()?,
                "rts" => reverted_ts = Some(p.parse_u64()?),
                "p" => {
                    if let Some(kd) = kind {
                        payload = Some(p.parse_payload(kd)?);
                    } else {
                        p.skip_ws();
                        payload_range = Some(p.i);
                        p.skip_val()?;
                    }
                }
                _ => p.skip_val()?,
            }
            match p.peek()? { b',' => p.i += 1, b'}' => break, _ => return None }
        }
    }
    p.expect(b'}')?;
    let kind = kind?;
    let payload = match payload {
        Some(v) => v,
        None => {
            let mut sub = Parser::new(&line[payload_range?..]);
            sub.parse_payload(kind)?
        }
    };
    Some(HistoryEntry {
        id: id?,
        ts_secs: ts_secs?,
        kind,
        total_count: total_count.unwrap_or(1).max(1),
        truncated,
        payload,
        reverted,
        reverted_ts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonl_roundtrips_all_operation_kinds_with_unicode_paths() {
        let cases = vec![
            build_entry(
                OpKind::Rename,
                EntryPayload::Rename {
                    from: PathBuf::from(r#"C:\Users\Demo\写真 "01".png"#),
                    to: PathBuf::from(r#"C:\Users\Demo\表紙_完成.png"#),
                },
            ),
            build_entry(
                OpKind::BatchRename,
                EntryPayload::Renames(vec![
                    (PathBuf::from(r"D:\Work\a.txt"), PathBuf::from(r"D:\Work\01.txt")),
                    (PathBuf::from(r"D:\Work\b.txt"), PathBuf::from(r"D:\Work\02.txt")),
                ]),
            ),
            build_entry(
                OpKind::Move,
                EntryPayload::Move(vec![(PathBuf::from(r"C:\Downloads\clip.mp4"), PathBuf::from(r"E:\Video\clip.mp4"))]),
            ),
            build_entry(
                OpKind::Copy,
                EntryPayload::Copy(vec![CopyItem {
                    src: PathBuf::from(r"C:\A\note.md"),
                    dst: PathBuf::from(r"D:\B\note.md"),
                    stamp: Some((1, 0xDEAD_BEEF_1234)),
                }]),
            ),
            build_entry(
                OpKind::Delete,
                EntryPayload::Recycle(vec![RecycleItem {
                    info: PathBuf::from(r"C:\$Recycle.Bin\S-1-5-21\$I123456.txt"),
                    data: PathBuf::from(r"C:\$Recycle.Bin\S-1-5-21\$R123456.txt"),
                    orig: PathBuf::from(r"C:\Docs\古いメモ.txt"),
                    size: 4096,
                    deleted: 133_500_000_000_000_000,
                    dir: false,
                }]),
            ),
            build_entry(OpKind::PermanentDelete, EntryPayload::PermanentDelete(vec![PathBuf::from(r"C:\Temp\big.iso")])),
            build_entry(
                OpKind::Create,
                EntryPayload::Create {
                    path: PathBuf::from(r"C:\Work\新しいフォルダー"),
                    dir: true,
                    size: 0,
                    mtime_ns: Some(1_735_000_000_123_456_789),
                },
            ),
        ];

        for entry in cases {
            let line = encode_line(&entry);
            assert!(!line.contains('\n'), "JSONL line must not contain raw newlines");
            let decoded = decode_line(&line).expect("should decode");
            assert_eq!(decoded, entry);
        }
    }

    #[test]
    fn append_load_mark_reverted_persists_newest_first_and_skips_corrupt_lines() {
        let dir = std::env::temp_dir().join(format!("rx-history-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("history.jsonl");
        let e1 = build_entry(OpKind::Create, EntryPayload::Create { path: dir.join("a"), dir: true, size: 0, mtime_ns: None });
        let e2 = build_entry(OpKind::Rename, EntryPayload::Rename { from: dir.join("a"), to: dir.join("b") });
        append_to(&file, &e1);
        // Inject a malformed line to ensure graceful resilience.
        let _ = OpenOptions::new().append(true).open(&file).and_then(|mut f| writeln!(f, "{{corrupted json"));
        append_to(&file, &e2);

        let loaded = load_from(&file);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].id, e2.id, "newest entry comes first");
        assert_eq!(loaded[1].id, e1.id);

        // Marking older entry reverted leaves newer entry untouched; redoing flips it back.
        let after = update_entry_in(&file, e1.id, true, Some(9999), None);
        assert!(!after[0].reverted);
        assert!(after[1].reverted && after[1].reverted_ts == Some(9999));

        let reloaded = load_from(&file);
        assert!(!reloaded[0].reverted);
        assert!(reloaded[1].reverted);

        let redone = update_entry_in(&file, e1.id, false, None, None);
        assert!(!redone[1].reverted && redone[1].reverted_ts.is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
