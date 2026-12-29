//! rust-explorer: NTFS Directory Junction creation, fast cached detection, and target resolution.
//!
//! - Uses Win32 `FSCTL_SET_REPARSE_POINT` / `FSCTL_GET_REPARSE_POINT` (`IO_REPARSE_TAG_MOUNT_POINT`)
//!   directly — zero administrator elevation and zero child `cmd.exe` flashing.
//! - Cached per `(path, mtime)` for instant 0ms overlay painting of green junction arrows without touching
//!   reparse buffers on ordinary directories or OneDrive cloud placeholders.
#![allow(unsafe_op_in_unsafe_fn)]

use std::{
    collections::{HashMap, HashSet},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    ptr,
    sync::{
        OnceLock, RwLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, GENERIC_WRITE, GetLastError, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, GetVolumeInformationW, OPEN_EXISTING, RemoveDirectoryW,
    },
    System::IO::DeviceIoControl,
};

use crate::*;

const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
const FSCTL_GET_REPARSE_POINT: u32 = 0x0009_00A8;
const FILE_SUPPORTS_REPARSE_POINTS: u32 = 0x0000_0080;

static JUNCTIONS: OnceLock<RwLock<HashSet<String>>> = OnceLock::new();
static HAS_ANY: AtomicBool = AtomicBool::new(false);
static VOL_CACHE: OnceLock<RwLock<HashMap<String, bool>>> = OnceLock::new();

fn junctions() -> &'static RwLock<HashSet<String>> {
    JUNCTIONS.get_or_init(|| RwLock::new(HashSet::new()))
}

fn vol_cache() -> &'static RwLock<HashMap<String, bool>> {
    VOL_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn norm_cache_key(p: &Path) -> Option<String> {
    Some(strip_prefix_and_normalize(p)?.to_lowercase())
}

/// Fast lock-free check: `true` if at least one NTFS junction has been observed in this session.
pub(crate) fn has_any() -> bool {
    HAS_ANY.load(Relaxed)
}

/// Clears cached junction-detection flags (called on F5 refresh; repopulated by worker thread on reload).
pub(crate) fn clear_cache() {
    HAS_ANY.store(false, Relaxed);
    if let Ok(mut g) = junctions().write() {
        g.clear();
    }
}

/// Records or clears a confirmed NTFS junction path in the in-memory set (never touches disk).
pub(crate) fn record_junction(p: &Path, is_junction: bool) {
    if !is_junction && !HAS_ANY.load(Relaxed) {
        return;
    }
    let Some(key) = norm_cache_key(p) else {
        return;
    };
    if is_junction {
        if let Ok(mut g) = junctions().write() {
            if g.len() >= 4096 {
                g.clear();
            }
            g.insert(key);
            HAS_ANY.store(true, Relaxed);
        }
    } else {
        // Avoid taking a write lock on ordinary directories unless this path was previously recorded.
        let present = junctions().read().is_ok_and(|g| g.contains(&key));
        if present && let Ok(mut g) = junctions().write() {
            g.remove(&key);
            HAS_ANY.store(!g.is_empty(), Relaxed);
        }
    }
}

/// Worker-thread probe for a directory whose `WIN32_FIND_DATA` already has `FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT`.
/// Resolves whether it is an NTFS mount point (`IO_REPARSE_TAG_MOUNT_POINT`) and caches the result so UI painting does zero disk I/O.
pub(crate) fn probe_reparse_dir(path: &Path) {
    if strip_prefix_and_normalize(path).is_none() {
        return;
    }
    let is_junc = read_target_open_reparse(path).is_some();
    record_junction(path, is_junc);
}

fn strip_prefix_and_normalize(path: &Path) -> Option<String> {
    let raw = path.to_string_lossy();
    let s = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix(r"\??\"))
        .unwrap_or(&raw)
        .replace('/', "\\");
    // Reject UNC network paths (NTFS mount points only target local drive volumes).
    if s.starts_with(r"\\") {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return None;
    }
    let trimmed = s.trim_end_matches('\\');
    if trimmed.len() == 2 {
        Some(format!(r"{trimmed}\"))
    } else {
        Some(trimmed.to_string())
    }
}

/// Extracts `"X:\"` root string for a local drive path.
fn drive_root(path: &Path) -> Option<String> {
    let clean = strip_prefix_and_normalize(path)?;
    let mut chars = clean.chars();
    let letter = chars.next()?.to_ascii_uppercase();
    if chars.next() != Some(':') {
        return None;
    }
    Some(format!(r"{letter}:\"))
}

/// True when `dest` is a real local folder on a filesystem supporting reparse points (NTFS / ReFS).
pub(crate) fn dest_supports_junctions(dest: &Path) -> bool {
    if no_folder(dest) || is_bin(dest) || zipx::split_zip(dest).is_some() || sh::is_portable(&dest.to_path_buf()) {
        return false;
    }
    let Some(root) = drive_root(dest) else {
        return false;
    };
    if let Ok(g) = vol_cache().read()
        && let Some(&ok) = g.get(&root)
    {
        return ok;
    }
    let mut flags: u32 = 0;
    let ok = unsafe {
        GetVolumeInformationW(
            w(&root).as_ptr(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut flags,
            ptr::null_mut(),
            0,
        ) != 0
            && (flags & FILE_SUPPORTS_REPARSE_POINTS) != 0
    };
    if let Ok(mut g) = vol_cache().write() {
        g.insert(root, ok);
    }
    ok
}

/// True when `src` is a valid local directory target for creating an NTFS junction link.
pub(crate) fn is_junction_source(src: &Path) -> bool {
    src.is_absolute()
        && src.file_name().is_some()
        && !is_bin(src)
        && !no_folder(src)
        && zipx::split_zip(src).is_none()
        && !sh::is_portable(&src.to_path_buf())
        && strip_prefix_and_normalize(src).is_some()
        && src.is_dir()
}

/// True when all `paths` are local folders and `dest` supports NTFS junction links.
pub(crate) fn can_create_junctions(paths: &[PathBuf], dest: &Path) -> bool {
    !paths.is_empty() && dest_supports_junctions(dest) && paths.iter().all(|p| is_junction_source(p))
}

/// True when the clipboard holds local folder(s) eligible to paste as junction link(s) into `dest`.
pub(crate) fn can_paste_junctions(dest: &Path) -> bool {
    if !sh::can_paste_link() || !dest_supports_junctions(dest) {
        return false;
    }
    sh::clip_get().is_some_and(|(paths, _)| can_create_junctions(&paths, dest))
}

/// Builds the binary Win32 `REPARSE_DATA_BUFFER` payload for `IO_REPARSE_TAG_MOUNT_POINT`.
pub(crate) fn build_reparse_buffer(target: &Path) -> Result<Vec<u8>, String> {
    let print_name = strip_prefix_and_normalize(target).ok_or_else(|| {
        t!(
            "Соединение можно создать только для локальной папки",
            "Junction links can only point to local folders",
            ja: "ジャンクション リンクはローカル フォルダーにのみ作成できます",
            zh: "目录联接只能指向本地文件夹"
        )
        .to_string()
    })?;
    let sub_name = format!(r"\??\{print_name}");
    let sub_u16: Vec<u16> = sub_name.encode_utf16().collect();
    let print_u16: Vec<u16> = print_name.encode_utf16().collect();

    let sub_bytes = sub_u16.len() * 2;
    let print_bytes = print_u16.len() * 2;
    let path_buf_bytes = sub_bytes + 2 + print_bytes + 2;
    let reparse_data_len = 8 + path_buf_bytes;
    if reparse_data_len > 16300 {
        return Err("Target path is too long for an NTFS junction".into());
    }

    let mut buf = Vec::with_capacity(8 + reparse_data_len);
    buf.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buf.extend_from_slice(&(reparse_data_len as u16).to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    buf.extend_from_slice(&0u16.to_le_bytes()); // SubstituteNameOffset
    buf.extend_from_slice(&(sub_bytes as u16).to_le_bytes()); // SubstituteNameLength
    buf.extend_from_slice(&((sub_bytes + 2) as u16).to_le_bytes()); // PrintNameOffset
    buf.extend_from_slice(&(print_bytes as u16).to_le_bytes()); // PrintNameLength
    for u in sub_u16 {
        buf.extend_from_slice(&u.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
    for u in print_u16 {
        buf.extend_from_slice(&u.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
    Ok(buf)
}

/// Parses a `REPARSE_DATA_BUFFER` returned by `FSCTL_GET_REPARSE_POINT` into the target folder path.
/// Returns `None` for non-mount-point tags or volume GUID mounts (`Volume{...}`).
pub(crate) fn parse_reparse_buffer(buf: &[u8]) -> Option<PathBuf> {
    if buf.len() < 16 {
        return None;
    }
    let tag = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if tag != IO_REPARSE_TAG_MOUNT_POINT {
        return None;
    }
    let data_len = u16::from_le_bytes([buf[4], buf[5]]) as usize;
    if 8 + data_len > buf.len() || data_len < 8 {
        return None;
    }
    let sub_off = u16::from_le_bytes([buf[8], buf[9]]) as usize;
    let sub_len = u16::from_le_bytes([buf[10], buf[11]]) as usize;
    let print_off = u16::from_le_bytes([buf[12], buf[13]]) as usize;
    let print_len = u16::from_le_bytes([buf[14], buf[15]]) as usize;
    let path_buf = &buf[16..8 + data_len];

    let decode_utf16 = |off: usize, len: usize| -> Option<String> {
        if len == 0 || !len.is_multiple_of(2) || off + len > path_buf.len() {
            return None;
        }
        let units: Vec<u16> = path_buf[off..off + len]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let s = String::from_utf16_lossy(&units);
        let s = s.trim_end_matches('\0');
        (!s.is_empty()).then(|| s.to_string())
    };

    let raw = decode_utf16(print_off, print_len).or_else(|| decode_utf16(sub_off, sub_len))?;
    let stripped = raw
        .strip_prefix(r"\??\")
        .or_else(|| raw.strip_prefix(r"\\?\"))
        .unwrap_or(&raw);
    if stripped.len() >= 7 && stripped[..7].eq_ignore_ascii_case("Volume{") {
        return None;
    }
    let trimmed = stripped.trim_end_matches('\\');
    let clean = if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!(r"{trimmed}\")
    } else {
        trimmed.to_string()
    };
    (!clean.is_empty()).then(|| PathBuf::from(clean))
}

/// Creates an NTFS directory junction inside `dest_dir` pointing to `target`, choosing a free name if one exists.
pub(crate) fn create_junction(target: &Path, dest_dir: &Path) -> Result<PathBuf, String> {
    if !dest_supports_junctions(dest_dir) {
        return Err(t!(
            "Целевой диск не поддерживает соединения NTFS",
            "Destination volume does not support NTFS junction links",
            ja: "作成先のドライブは NTFS ジャンクション リンクに対応していません",
            zh: "目标驱动器不支持 NTFS 目录联接"
        )
        .to_string());
    }
    if !is_junction_source(target) {
        return Err(t!(
            "Соединение можно создать только для локальной папки",
            "Junction links can only point to local folders",
            ja: "ジャンクション リンクはローカル フォルダーにのみ作成できます",
            zh: "目录联接只能指向本地文件夹"
        )
        .to_string());
    }
    let base = target
        .file_name()
        .ok_or_else(|| "no folder name".to_string())?
        .to_string_lossy()
        .into_owned();
    let link_path = crate::jobs::free_name(dest_dir, &base, true);
    let payload = build_reparse_buffer(target)?;
    let exact_link = crate::exact::exact(&link_path);
    let link_w = w(&exact_link.to_string_lossy());

    unsafe {
        if CreateDirectoryW(link_w.as_ptr(), ptr::null()) == 0 {
            let err = std::io::Error::from_raw_os_error(GetLastError() as i32);
            return Err(format!("{}: {err}", link_path.display()));
        }
        let handle = CreateFileW(
            link_w.as_ptr(),
            GENERIC_WRITE,
            0,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            let err = std::io::Error::from_raw_os_error(GetLastError() as i32);
            RemoveDirectoryW(link_w.as_ptr());
            return Err(format!("{}: {err}", link_path.display()));
        }
        let mut returned: u32 = 0;
        let ok = DeviceIoControl(
            handle,
            FSCTL_SET_REPARSE_POINT,
            payload.as_ptr() as *const _,
            payload.len() as u32,
            ptr::null_mut(),
            0,
            &mut returned,
            ptr::null_mut(),
        );
        let last_err = if ok == 0 { GetLastError() as i32 } else { 0 };
        CloseHandle(handle);
        if ok == 0 {
            RemoveDirectoryW(link_w.as_ptr());
            let err = std::io::Error::from_raw_os_error(last_err);
            return Err(format!("{}: {err}", link_path.display()));
        }
    }

    record_junction(&link_path, true);
    Ok(link_path)
}

/// Opens a known reparse-point directory and decodes its `IO_REPARSE_TAG_MOUNT_POINT` target.
fn read_target_open_reparse(path: &Path) -> Option<PathBuf> {
    let exact_p = crate::exact::exact(path);
    let path_w = w(&exact_p.to_string_lossy());
    unsafe {
        let handle = CreateFileW(
            path_w.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return None;
        }
        let mut buf = vec![0u8; 16384];
        let mut returned: u32 = 0;
        let ok = DeviceIoControl(
            handle,
            FSCTL_GET_REPARSE_POINT,
            ptr::null(),
            0,
            buf.as_mut_ptr() as *mut _,
            buf.len() as u32,
            &mut returned,
            ptr::null_mut(),
        );
        CloseHandle(handle);
        if ok == 0 || returned < 16 {
            return None;
        }
        parse_reparse_buffer(&buf[..returned as usize])
    }
}

/// Resolves the destination folder of an NTFS directory junction, or `None` if `path` is not a junction.
pub(crate) fn read_target(path: &Path) -> Option<PathBuf> {
    let meta = crate::exact::symlink_metadata(path).ok()?;
    let attrs = meta.file_attributes();
    let want = FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT;
    if (attrs & want) != want {
        return None;
    }
    read_target_open_reparse(path)
}

/// Pure in-memory predicate used during UI painting (Details, Icons, Columns, Desktop) to draw the green junction arrow.
/// Performs ZERO disk I/O on the UI thread; junctions are probed on worker threads during directory enumeration.
pub(crate) fn is_junction_row(dir: Option<&Path>, name: &str, _mtime: u64) -> bool {
    if !HAS_ANY.load(Relaxed) || name.is_empty() || is_special_row(name) {
        return false;
    }
    let p = Path::new(name);
    let full = if p.is_absolute() {
        p.to_path_buf()
    } else if let Some(d) = dir {
        if no_folder(d) || is_bin(d) || zipx::split_zip(d).is_some() || sh::is_portable(&d.to_path_buf()) {
            return false;
        }
        crate::exact::row_path(d, name)
    } else {
        return false;
    };
    let Some(key) = norm_cache_key(&full) else {
        return false;
    };
    junctions().read().is_ok_and(|g| g.contains(&key))
}

// ---------- Localized labels (all 14 Explorer languages) ----------

pub(crate) fn paste_junction_label() -> &'static str {
    t!(
        "Вставить соединение (junction)",
        "Paste junction link",
        ar: "لصق رابط وصلة (Junction)",
        ja: "ジャンクション リンクの貼り付け",
        pt: "Colar link de junção",
        zh: "粘贴目录联接 (Junction)",
        cs: "Vložit spojení složky (junction)",
        es: "Pegar vínculo de unión (junction)",
        de: "Verzeichnisverbindung (Junction) einfügen",
        fr: "Coller le lien de jonction",
        tr: "Bağlantı noktası (junction) yapıştır",
        tw: "貼上目錄連接點 (Junction)",
        ko: "정션 링크 붙여넣기",
        uk: "Вставити з'єднання (junction)",
        pl: "Wklej połączenie katalogów (junction)"
    )
}

pub(crate) fn drop_junction_label() -> &'static str {
    t!(
        "Создать соединение здесь (junction)",
        "Create junction link here",
        ar: "إنشاء رابط وصلة (Junction) هنا",
        ja: "ここにジャンクション リンクを作成",
        pt: "Criar link de junção aqui",
        zh: "在此处创建目录联接 (Junction)",
        cs: "Vytvořit spojení složky zde",
        es: "Crear vínculo de unión aquí",
        de: "Verzeichnisverbindung hier erstellen",
        fr: "Créer un lien de jonction ici",
        tr: "Buraya bağlantı noktası oluştur",
        tw: "在此處建立目錄連接點 (Junction)",
        ko: "여기에 정션 링크 만들기",
        uk: "Створити з'єднання тут (junction)",
        pl: "Utwórz połączenie katalogów tutaj"
    )
}

pub(crate) fn open_target_label() -> &'static str {
    t!(
        "Открыть исходную папку",
        "Open junction target",
        ar: "فتح المجلد الأصلي للوصلة",
        ja: "元のリンクを開く",
        pt: "Abrir pasta de destino",
        zh: "打开原始链接文件夹",
        cs: "Otevřít cílovou složku odkazu",
        es: "Abrir carpeta de origen",
        de: "Originalordner öffnen",
        fr: "Ouvrir le dossier cible",
        tr: "Hedef klasörü aç",
        tw: "開啟原始連結資料夾",
        ko: "원본 링크 폴더 열기",
        uk: "Відкрити вихідну теку",
        pl: "Otwórz folder docelowy łącza"
    )
}

pub(crate) fn broken_target_msg(target: &Path) -> String {
    tf!(
        "Целевая папка не найдена: {}",
        "Target folder not found: {}",
        ar: "لم يتم العثور على المجلد الهدف: {}",
        ja: "リンク元のフォルダーが見つかりません: {}",
        pt: "Pasta de destino não encontrada: {}",
        zh: "找不到目标文件夹：{}",
        cs: "Cílová složka nebyla nalezena: {}",
        es: "No se encontró la carpeta de destino: {}",
        de: "Zielordner wurde nicht gefunden: {}",
        fr: "Dossier cible introuvable : {}",
        tr: "Hedef klasör bulunamadı: {}",
        tw: "找不到目標資料夾：{}",
        ko: "원본 폴더를 찾을 수 없습니다: {}",
        uk: "Цільову теку не знайдено: {}",
        pl: "Nie znaleziono folderu docelowego: {}",
        target.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reparse_buffer_round_trips_and_rejects_unc_or_volume_mounts() {
        let p = Path::new(r"D:\Work\作曲 2026");
        let buf = build_reparse_buffer(p).expect("builds buffer");
        assert_eq!(parse_reparse_buffer(&buf), Some(PathBuf::from(r"D:\Work\作曲 2026")));

        let root = Path::new(r"C:\");
        let rbuf = build_reparse_buffer(root).expect("builds drive root");
        assert_eq!(parse_reparse_buffer(&rbuf), Some(PathBuf::from(r"C:\")));

        assert!(build_reparse_buffer(Path::new(r"\\server\share\dir")).is_err());

        // Volume GUID mount point must not be reported as a folder junction
        let vol_sub = r"\??\Volume{12345678-1234-1234-1234-123456789abc}\";
        let sub_u16: Vec<u16> = vol_sub.encode_utf16().collect();
        let sub_bytes = sub_u16.len() * 2;
        let data_len = 8 + sub_bytes + 4;
        let mut vbuf = Vec::new();
        vbuf.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        vbuf.extend_from_slice(&(data_len as u16).to_le_bytes());
        vbuf.extend_from_slice(&0u16.to_le_bytes());
        vbuf.extend_from_slice(&0u16.to_le_bytes());
        vbuf.extend_from_slice(&(sub_bytes as u16).to_le_bytes());
        vbuf.extend_from_slice(&((sub_bytes + 2) as u16).to_le_bytes());
        vbuf.extend_from_slice(&0u16.to_le_bytes());
        for u in sub_u16 {
            vbuf.extend_from_slice(&u.to_le_bytes());
        }
        vbuf.extend_from_slice(&[0u8; 4]);
        assert_eq!(parse_reparse_buffer(&vbuf), None);
    }

    #[test]
    fn real_ntfs_junction_creates_resolves_detects_and_removes_safely() {
        let base = std::env::temp_dir().join(format!("rx-junction-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("SourceFolder");
        let dest = base.join("Dest");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dest).unwrap();
        let sentinel = src.join("keep_me.txt");
        fs::write(&sentinel, b"precious").unwrap();

        assert!(dest_supports_junctions(&dest));
        assert!(is_junction_source(&src));
        assert!(!is_junction_source(&sentinel), "files cannot be junction sources");
        assert!(can_create_junctions(std::slice::from_ref(&src), &dest));

        // 1. Create first junction -> Dest\SourceFolder
        let j1 = create_junction(&src, &dest).expect("creates junction without admin");
        assert_eq!(j1, dest.join("SourceFolder"));
        assert!(j1.join("keep_me.txt").is_file(), "junction traverses to source contents");
        assert_eq!(read_target(&j1).map(|p| p.to_string_lossy().to_lowercase()), Some(src.to_string_lossy().to_lowercase()));
        assert!(is_junction_row(Some(&dest), "SourceFolder", 123));
        assert!(!is_junction_row(Some(&base), "SourceFolder", 123), "real folder is not a junction");

        // 2. Collision automatically numbers as "SourceFolder (2)"
        let j2 = create_junction(&src, &dest).expect("creates numbered junction");
        assert_eq!(j2, dest.join("SourceFolder (2)"));
        assert!(is_junction_row(Some(&dest), "SourceFolder (2)", 123));

        // 2b. Cache-only UI lookup never hits disk until worker-thread probe_reparse_dir runs
        clear_cache();
        assert!(!is_junction_row(Some(&dest), "SourceFolder", 123));
        probe_reparse_dir(&j1);
        assert!(is_junction_row(Some(&dest), "SourceFolder", 123));
        assert!(!is_junction_row(Some(&dest), "SourceFolder (2)", 123));

        // 3. Removing the junctions leaves source folder & sentinel intact
        fs::remove_dir(&j1).unwrap();
        fs::remove_dir(&j2).unwrap();
        assert!(sentinel.is_file(), "deleting junction must never delete source files");
        let _ = fs::remove_dir_all(&base);
    }
}
