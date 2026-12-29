//! rust-explorer: Windows 11-faithful Automatic Folder Type Discovery (AFTD).
//!
//! Mirrors Windows 11 Explorer's `FolderTypes` behavior:
//! - Pictures and Videos folders default to Large icons (`96` logical px, matching
//!   `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\FolderTypes` `LogicalViewMode=3, IconSize=96`).
//! - Respects explicit per-folder user views (`folders.txt` `own.view` always wins),
//!   inherited/global non-Details views, `desktop.ini` `[ViewState] FolderType=...`,
//!   Windows Known Folders (`Pictures` / `Videos` vs `Downloads` / `Desktop` / `Documents` / `Music`),
//!   system/virtual/drive-root exclusions, and Windows' own registry opt-out
//!   (`HKCU\Software\Classes\Local Settings\Software\Microsoft\Windows\Shell\Bags\AllFolders\Shell\FolderType`).
//! - Never writes automatic discoveries to `folders.txt`, so manually changing a folder's view overrides it
//!   permanently while untouched folders dynamically adapt if their contents change.

use std::{
    env,
    fs::{self, File},
    io::Read,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use crate::*;

/// Windows 11 default icon size for `Pictures` and `Videos` (`FolderTypes` `LogicalViewMode=3, IconSize=96`).
pub(crate) const AUTO_MEDIA_THUMB_SIZE: i32 = 96;

/// Maximum number of regular files inspected when sniffing folder contents (already in memory from `rows`).
const SNIFF_FILE_SAMPLE_LIMIT: usize = 200;
/// Maximum number of rows scanned in case a folder has thousands of leading subfolders before files.
const SNIFF_ROW_SCAN_LIMIT: usize = 5000;
/// Minimum visual-media percentage (`media / total >= 60%`) required to classify a folder as Pictures/Videos.
const SNIFF_MEDIA_PERCENT: usize = 60;
/// Maximum bytes read from `desktop.ini` to avoid stalling on unusual files.
const DESKTOP_INI_MAX_BYTES: u64 = 64 * 1024;

const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;

const ALL_FOLDERS_SHELL_KEY: &str =
    r"HKCU\Software\Classes\Local Settings\Software\Microsoft\Windows\Shell\Bags\AllFolders\Shell";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FolderTemplate {
    /// `Pictures`, `Videos`, `PhotoAlbum`, `StorageProviderPictures`, `StorageProviderVideos`.
    Media,
    /// `Generic`, `Documents`, `Music`, `Downloads`, `Contacts`, `NotSpecified`, etc.
    NonMedia,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SniffOutcome {
    /// No regular non-metadata files were found (empty folder or subfolders only).
    EmptyOrDirsOnly,
    /// Visual media (images and/or videos) dominates the folder contents.
    Media,
    /// Non-media files dominate, or a folder hierarchy contains only a few stray images.
    NonMedia,
}

struct KnownPaths {
    media_roots: Vec<String>,
    non_media_exact: Vec<String>,
    system_roots: Vec<String>,
}

fn known_paths() -> &'static KnownPaths {
    static PATHS: OnceLock<KnownPaths> = OnceLock::new();
    PATHS.get_or_init(|| {
        use windows::Win32::UI::Shell::{
            FOLDERID_CameraRoll, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music,
            FOLDERID_Pictures, FOLDERID_PublicPictures, FOLDERID_PublicVideos,
            FOLDERID_SavedPictures, FOLDERID_Screenshots, FOLDERID_Videos,
        };

        let mut media_roots = Vec::new();
        for id in [
            &FOLDERID_Pictures,
            &FOLDERID_PublicPictures,
            &FOLDERID_CameraRoll,
            &FOLDERID_SavedPictures,
            &FOLDERID_Screenshots,
            &FOLDERID_Videos,
            &FOLDERID_PublicVideos,
        ] {
            if let Some(p) = sh::known_dir(id) {
                push_unique_norm(&mut media_roots, &p);
            }
        }

        let mut non_media_exact = Vec::new();
        for id in [&FOLDERID_Downloads, &FOLDERID_Documents, &FOLDERID_Music] {
            if let Some(p) = sh::known_dir(id) {
                push_unique_norm(&mut non_media_exact, &p);
            }
        }
        for p in sh::desktop_dirs() {
            push_unique_norm(&mut non_media_exact, &p);
        }

        let mut system_roots = Vec::new();
        for var in ["SystemRoot", "WINDIR", "ProgramFiles", "ProgramFiles(x86)", "ProgramData"] {
            if let Some(val) = env::var_os(var) {
                push_unique_norm(&mut system_roots, Path::new(&val));
            }
        }
        if system_roots.is_empty() {
            for fallback in [r"C:\Windows", r"C:\Program Files", r"C:\Program Files (x86)", r"C:\ProgramData"] {
                push_unique_norm(&mut system_roots, Path::new(fallback));
            }
        }

        KnownPaths { media_roots, non_media_exact, system_roots }
    })
}

fn push_unique_norm(out: &mut Vec<String>, path: &Path) {
    let n = norm_path(path);
    if !n.is_empty() && !out.iter().any(|existing| existing == &n) {
        out.push(n);
    }
}

pub(crate) fn norm_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\").or_else(|| raw.strip_prefix(r"\\?\unc\")) {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };
    trimmed.replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

fn is_same_or_under_norm(dir_norm: &str, root_norm: &str) -> bool {
    if root_norm.is_empty() {
        return false;
    }
    if dir_norm == root_norm {
        return true;
    }
    dir_norm.strip_prefix(root_norm).is_some_and(|rest| rest.starts_with('\\'))
}

fn has_excluded_system_component(dir_norm: &str) -> bool {
    dir_norm
        .split('\\')
        .any(|c| c == "$recycle.bin" || c == "system volume information")
}

/// True when the Windows Registry globally disables Automatic Folder Type Discovery
/// (`AllFolders\Shell\FolderType` set to `"NotSpecified"` or `"Generic"`).
pub(crate) fn aftd_disabled_in_registry() -> bool {
    winrust_common::reg::get_text(ALL_FOLDERS_SHELL_KEY, "FolderType")
        .is_some_and(|v| is_aftd_opt_out_value(&v))
}

fn is_aftd_opt_out_value(val: &str) -> bool {
    let t = val.trim();
    t.eq_ignore_ascii_case("NotSpecified") || t.eq_ignore_ascii_case("Generic")
}

/// Decodes a `desktop.ini` payload (UTF-16LE/BE BOM, UTF-8 BOM, or UTF-8/ANSI).
pub(crate) fn decode_ini_bytes(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        let rest = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        String::from_utf8_lossy(rest).into_owned()
    }
}

/// Parses `[ViewState] FolderType=...` from `desktop.ini` text.
pub(crate) fn parse_desktop_ini_folder_type(text: &str) -> Option<FolderTemplate> {
    let mut in_view_state = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if let Some(section) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_view_state = section.trim().eq_ignore_ascii_case("ViewState");
            continue;
        }
        if !in_view_state {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else { continue };
        if !key.trim().eq_ignore_ascii_case("FolderType") {
            continue;
        }
        let val = val.trim();
        if val.is_empty() {
            continue;
        }
        if val.eq_ignore_ascii_case("Pictures")
            || val.eq_ignore_ascii_case("Videos")
            || val.eq_ignore_ascii_case("PhotoAlbum")
            || val.eq_ignore_ascii_case("StorageProviderPictures")
            || val.eq_ignore_ascii_case("StorageProviderVideos")
        {
            return Some(FolderTemplate::Media);
        }
        if val.eq_ignore_ascii_case("Generic")
            || val.eq_ignore_ascii_case("Documents")
            || val.eq_ignore_ascii_case("Music")
            || val.eq_ignore_ascii_case("Downloads")
            || val.eq_ignore_ascii_case("Contacts")
            || val.eq_ignore_ascii_case("NotSpecified")
            || val.eq_ignore_ascii_case("StorageProviderGeneric")
            || val.eq_ignore_ascii_case("StorageProviderDocuments")
            || val.eq_ignore_ascii_case("StorageProviderMusic")
        {
            return Some(FolderTemplate::NonMedia);
        }
    }
    None
}

/// Reads `desktop.ini` `[ViewState] FolderType=...` when `dir` is flagged ReadOnly or System,
/// matching Windows Shell's fast-path check (zero extra I/O on ordinary folders).
fn read_desktop_ini_folder_type(dir: &Path) -> Option<FolderTemplate> {
    let meta = fs::metadata(dir).ok()?;
    if meta.file_attributes() & (FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_SYSTEM) == 0 {
        return None;
    }
    let ini_path = dir.join("desktop.ini");
    let file = File::open(ini_path).ok()?;
    let mut buf = Vec::new();
    file.take(DESKTOP_INI_MAX_BYTES).read_to_end(&mut buf).ok()?;
    parse_desktop_ini_folder_type(&decode_ini_bytes(&buf))
}

fn is_metadata_file(base_name: &str) -> bool {
    base_name.starts_with("._")
        || base_name.eq_ignore_ascii_case("desktop.ini")
        || base_name.eq_ignore_ascii_case("thumbs.db")
        || base_name.eq_ignore_ascii_case("ehthumbs.db")
        || base_name.eq_ignore_ascii_case("ehthumbs_vista.db")
        || base_name.eq_ignore_ascii_case(".ds_store")
}

fn file_ext(base_name: &str) -> Option<&str> {
    let (stem, ext) = base_name.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty()).then_some(ext)
}

fn is_visual_media_ext(ext: &str) -> bool {
    let lower = ext.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        // Images (standard + modern web + camera RAW + creative)
        "png" | "jpg" | "jpeg" | "jpe" | "jfif" | "webp" | "gif" | "apng"
            | "bmp" | "dib" | "ico" | "tif" | "tiff" | "avif" | "heic" | "heif"
            | "jxl" | "svg" | "tga" | "dds" | "psd" | "psb" | "exr" | "hdr" | "qoi"
            | "raw" | "dng" | "cr2" | "cr3" | "nef" | "nrw" | "arw" | "sr2" | "srw"
            | "raf" | "orf" | "rw2" | "pef" | "3fr" | "iiq"
        // Videos
            | "mp4" | "m4v" | "mkv" | "mov" | "avi" | "webm" | "wmv" | "asf"
            | "flv" | "ts" | "mts" | "m2ts" | "mpg" | "mpeg" | "mpe"
            | "3gp" | "3g2" | "ogv" | "vob" | "rmvb" | "divx"
    )
}

/// Classifies a folder from its already-loaded `rows` without touching the disk.
pub(crate) fn sniff_media_rows(rows: &[Row]) -> SniffOutcome {
    let mut dirs = 0usize;
    let mut total_files = 0usize;
    let mut media_files = 0usize;
    let mut xmp_sidecars = 0usize;

    for r in rows.iter().take(SNIFF_ROW_SCAN_LIMIT) {
        if r.hdr {
            continue;
        }
        if r.dir {
            dirs += 1;
            continue;
        }
        let base = r.name.rsplit(['\\', '/']).next().unwrap_or(&r.name);
        if is_metadata_file(base) {
            continue;
        }
        if let Some(ext) = file_ext(base) {
            if ext.eq_ignore_ascii_case("xmp") {
                xmp_sidecars += 1;
                continue;
            }
            if is_visual_media_ext(ext) {
                media_files += 1;
            }
        }
        total_files += 1;
        if total_files >= SNIFF_FILE_SAMPLE_LIMIT {
            break;
        }
    }

    // `.xmp` camera/Lightroom sidecars don't dilute photo folders, but a folder containing ONLY `.xmp` stays NonMedia.
    if media_files == 0 && xmp_sidecars > 0 {
        total_files += xmp_sidecars;
    }

    if total_files == 0 {
        return SniffOutcome::EmptyOrDirsOnly;
    }
    if media_files == 0 {
        return SniffOutcome::NonMedia;
    }
    // Avoid false positives on project/workspace roots that have many subfolders and 1-2 stray images.
    if dirs >= 4 && media_files < 3 && dirs > media_files * 2 {
        return SniffOutcome::NonMedia;
    }
    if media_files * 100 >= total_files * SNIFF_MEDIA_PERCENT {
        SniffOutcome::Media
    } else {
        SniffOutcome::NonMedia
    }
}

struct ResolveCtx<'a> {
    dir: &'a Path,
    dir_norm: &'a str,
    base: (bool, i32),
    has_own_view: bool,
    in_archive: bool,
    aftd_enabled: bool,
    desktop_ini: Option<FolderTemplate>,
    media_roots: &'a [String],
    non_media_exact: &'a [String],
    system_roots: &'a [String],
}

fn is_hard_excluded(dir: &Path, dir_norm: &str, in_archive: bool, system_roots: &[String]) -> bool {
    if dir.as_os_str().is_empty()
        || in_archive
        || no_folder(dir)
        || unc_server(dir).is_some()
        || dir.parent().is_none()
        || has_excluded_system_component(dir_norm)
    {
        return true;
    }
    system_roots.iter().any(|root| is_same_or_under_norm(dir_norm, root))
}

fn resolve_pure(ctx: &ResolveCtx<'_>, rows: &[Row]) -> (bool, i32) {
    // 1. Explicit per-folder user view or already-active thumbnail/list view always wins.
    if ctx.has_own_view || ctx.base.0 {
        return ctx.base;
    }
    // 2. Virtual, archive, drive-root, and Windows system directories never auto-switch.
    if is_hard_excluded(ctx.dir, ctx.dir_norm, ctx.in_archive, ctx.system_roots) {
        return ctx.base;
    }
    // 3. Explicit `desktop.ini` [ViewState] FolderType overrides both Known Folder defaults and sniffing.
    match ctx.desktop_ini {
        Some(FolderTemplate::Media) => return (true, AUTO_MEDIA_THUMB_SIZE),
        Some(FolderTemplate::NonMedia) => return ctx.base,
        None => {}
    }
    // 4. Exact non-media Known Folders (Downloads, Desktop, Documents, Music) stay Details.
    if ctx.non_media_exact.iter().any(|k| k == ctx.dir_norm) {
        return ctx.base;
    }
    // 5. Known Media Folders (Pictures, Videos, Camera Roll, Screenshots, etc.):
    //    - The root itself defaults to Large icons (96px).
    //    - Subfolders inherit Large icons when empty/subfolders-only or media-dominant, and fall back to Details if non-media.
    let exact_media_root = ctx.media_roots.iter().any(|k| k == ctx.dir_norm);
    if exact_media_root {
        return (true, AUTO_MEDIA_THUMB_SIZE);
    }
    let under_media_root = ctx.media_roots.iter().any(|k| is_same_or_under_norm(ctx.dir_norm, k));
    if under_media_root {
        return match sniff_media_rows(rows) {
            SniffOutcome::Media | SniffOutcome::EmptyOrDirsOnly => (true, AUTO_MEDIA_THUMB_SIZE),
            SniffOutcome::NonMedia => ctx.base,
        };
    }
    // 6. General folders: respect Windows' global AFTD registry opt-out, then sniff `rows`.
    if !ctx.aftd_enabled {
        return ctx.base;
    }
    if sniff_media_rows(rows) == SniffOutcome::Media {
        (true, AUTO_MEDIA_THUMB_SIZE)
    } else {
        ctx.base
    }
}

/// Precomputes `desktop.ini` `[ViewState] FolderType=...` off the UI thread during background directory listing.
/// Skips excluded, virtual, portable, and archive paths so no unnecessary disk I/O occurs.
pub(crate) fn precompute_desktop_ini(dir: &Path) -> Option<FolderTemplate> {
    if desk() || icons_only::on() {
        return None;
    }
    let dir_norm = norm_path(dir);
    let known = known_paths();
    let in_archive = zipx::split_zip(dir).is_some();
    if is_hard_excluded(dir, &dir_norm, in_archive, &known.system_roots) || sh::is_portable(&dir.to_path_buf()) {
        return None;
    }
    read_desktop_ini_folder_type(dir)
}

/// Resolves the effective `(thumbs, logical_size)` for `dir` using Windows 11-faithful AFTD,
/// accepting an already-read `desktop.ini` result from a background worker (`Some(result)`) so the UI
/// thread never performs synchronous `fs::metadata` / `File::open` on a slow disk. Never writes to `folders.txt`.
pub(crate) fn resolve_view_for_rows_with_ini(
    dir: &Path,
    base: (bool, i32),
    has_own_view: bool,
    rows: &[Row],
    precomputed_ini: Option<Option<FolderTemplate>>,
) -> (bool, i32) {
    if has_own_view || base.0 || desk() || icons_only::on() {
        return base;
    }
    let dir_norm = norm_path(dir);
    let known = known_paths();
    let in_archive = zipx::split_zip(dir).is_some();
    if is_hard_excluded(dir, &dir_norm, in_archive, &known.system_roots) {
        return base;
    }
    let desktop_ini = match precomputed_ini {
        Some(ini) => ini,
        None => {
            let dir_buf = PathBuf::from(dir);
            if sh::is_portable(&dir_buf) {
                None
            } else {
                read_desktop_ini_folder_type(dir)
            }
        }
    };
    let ctx = ResolveCtx {
        dir,
        dir_norm: &dir_norm,
        base,
        has_own_view,
        in_archive,
        aftd_enabled: !aftd_disabled_in_registry(),
        desktop_ini,
        media_roots: &known.media_roots,
        non_media_exact: &known.non_media_exact,
        system_roots: &known.system_roots,
    };
    resolve_pure(&ctx, rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str) -> Row {
        Row { display_date: None, name: name.into(), dir: false, size: 100, time: 0, icon: -1, thumb: -2, hdr: false, grp: -1 }
    }

    fn folder(name: &str) -> Row {
        Row { display_date: None, name: name.into(), dir: true, size: SIZE_UNKNOWN, time: 0, icon: -1, thumb: -2, hdr: false, grp: -1 }
    }

    fn hdr() -> Row {
        Row { display_date: None, name: String::new(), dir: false, size: 0, time: 0, icon: -1, thumb: -2, hdr: true, grp: 0 }
    }

    fn test_resolve(
        dir: &str,
        base: (bool, i32),
        has_own_view: bool,
        in_archive: bool,
        aftd_enabled: bool,
        desktop_ini: Option<FolderTemplate>,
        rows: &[Row],
    ) -> (bool, i32) {
        let path = Path::new(dir);
        let dir_norm = norm_path(path);
        let media_roots = vec![r"c:\users\me\pictures".into(), r"c:\users\me\videos".into()];
        let non_media_exact = vec![
            r"c:\users\me\downloads".into(),
            r"c:\users\me\desktop".into(),
            r"c:\users\me\documents".into(),
            r"c:\users\me\music".into(),
        ];
        let system_roots = vec![
            r"c:\windows".into(),
            r"c:\program files".into(),
            r"c:\program files (x86)".into(),
            r"c:\programdata".into(),
        ];
        let ctx = ResolveCtx {
            dir: path,
            dir_norm: &dir_norm,
            base,
            has_own_view,
            in_archive,
            aftd_enabled,
            desktop_ini,
            media_roots: &media_roots,
            non_media_exact: &non_media_exact,
            system_roots: &system_roots,
        };
        resolve_pure(&ctx, rows)
    }

    #[test]
    fn sniffs_images_videos_mixed_media_and_ignores_metadata() {
        assert_eq!(sniff_media_rows(&[file("a.png")]), SniffOutcome::Media);
        assert_eq!(sniff_media_rows(&[file("clip.MP4"), file("movie.mkv")]), SniffOutcome::Media);
        assert_eq!(sniff_media_rows(&[file("IMG_0001.JPG"), file("IMG_0001.RAF"), file("MOV_0001.MOV")]), SniffOutcome::Media);
        // Metadata files and camera .xmp sidecars do not dilute media folders
        assert_eq!(
            sniff_media_rows(&[
                hdr(),
                file("desktop.ini"),
                file("Thumbs.db"),
                file(".DS_Store"),
                file("._IMG_0001.jpg"),
                file("DSCF0001.dng"),
                file("DSCF0001.xmp"),
            ]),
            SniffOutcome::Media
        );
        // A folder containing only metadata is empty; only .xmp is non-media
        assert_eq!(sniff_media_rows(&[file("desktop.ini"), file("Thumbs.db")]), SniffOutcome::EmptyOrDirsOnly);
        assert_eq!(sniff_media_rows(&[file("preset.xmp")]), SniffOutcome::NonMedia);
        // 60% threshold: 3/5 = 60% triggers; 1/2 = 50% stays Details; music + cover art stays Details
        assert_eq!(
            sniff_media_rows(&[file("1.png"), file("2.png"), file("3.png"), file("a.txt"), file("b.json")]),
            SniffOutcome::Media
        );
        assert_eq!(sniff_media_rows(&[file("shot.png"), file("readme.txt")]), SniffOutcome::NonMedia);
        assert_eq!(
            sniff_media_rows(&[file("01.mp3"), file("02.mp3"), file("03.mp3"), file("cover.jpg")]),
            SniffOutcome::NonMedia
        );
        // Shortcuts to images stay NonMedia
        assert_eq!(sniff_media_rows(&[file("photo.png.lnk")]), SniffOutcome::NonMedia);
    }

    #[test]
    fn guards_subfolder_hierarchies_with_stray_images_and_sees_past_many_subfolders() {
        // Workspace root with 6 subfolders and 1-2 stray screenshots stays Details
        let mut stray = (0..6).map(|i| folder(&format!("proj_{i}"))).collect::<Vec<_>>();
        stray.push(file("diagram.png"));
        assert_eq!(sniff_media_rows(&stray), SniffOutcome::NonMedia);
        stray.push(file("banner.png"));
        assert_eq!(sniff_media_rows(&stray), SniffOutcome::NonMedia);
        // Once there are >= 3 photos (and >= 60% media), it qualifies as a gallery folder
        stray.push(file("photo3.jpg"));
        assert_eq!(sniff_media_rows(&stray), SniffOutcome::Media);

        // 250 leading subfolders followed by 10 photos still sees the photos (not blinded by folder-first sorting)
        let mut deep: Vec<Row> = (0..250).map(|i| folder(&format!("sub_{i:03}"))).collect();
        for i in 0..10 {
            deep.push(file(&format!("pic_{i}.webp")));
        }
        assert_eq!(sniff_media_rows(&deep), SniffOutcome::Media);
    }

    #[test]
    fn parses_desktop_ini_viewstate_folder_type_in_utf8_and_utf16() {
        let utf8 = "[.ShellClassInfo]\r\nIconResource=imageres.dll,-113\r\n[ViewState]\r\nMode=\r\nVid=\r\nFolderType=Pictures\r\n";
        assert_eq!(parse_desktop_ini_folder_type(utf8), Some(FolderTemplate::Media));
        assert_eq!(
            parse_desktop_ini_folder_type("[viewstate]\n; comment\nfoldertype = StorageProviderVideos\n"),
            Some(FolderTemplate::Media)
        );
        assert_eq!(
            parse_desktop_ini_folder_type("[ViewState]\nFolderType=Generic\n"),
            Some(FolderTemplate::NonMedia)
        );
        assert_eq!(
            parse_desktop_ini_folder_type("[ViewState]\nFolderType=Documents\n"),
            Some(FolderTemplate::NonMedia)
        );
        assert_eq!(
            parse_desktop_ini_folder_type("[.ShellClassInfo]\nFolderType=Pictures\n"),
            None,
            "FolderType outside [ViewState] is ignored"
        );
        // UTF-16LE with BOM round-trip
        let mut utf16 = vec![0xFFu8, 0xFE];
        for u in "[ViewState]\r\nFolderType=Videos\r\n".encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(parse_desktop_ini_folder_type(&decode_ini_bytes(&utf16)), Some(FolderTemplate::Media));
    }

    #[test]
    fn precedence_exclusions_and_known_folders_match_windows_11() {
        let photos = vec![file("1.jpg"), file("2.png"), file("3.webp")];
        let docs = vec![file("notes.txt"), file("spec.md")];
        let subdirs_only = vec![folder("2025"), folder("2026")];
        let details = (false, 64);

        // Regular image folder auto-switches to 96px Large icons
        assert_eq!(test_resolve(r"D:\Photos\Trip", details, false, false, true, None, &photos), (true, 96));
        // Explicit user choice (own.view = Details) always wins over sniffing, desktop.ini, and Pictures root
        assert_eq!(
            test_resolve(r"D:\Photos\Trip", details, true, false, true, Some(FolderTemplate::Media), &photos),
            details
        );
        assert_eq!(
            test_resolve(r"C:\Users\me\Pictures", details, true, false, true, None, &photos),
            details
        );
        // Already-active inherited/global thumbnail view (e.g. 256px Extra Large) is never downgraded to 96px
        assert_eq!(test_resolve(r"D:\Gallery\Set1", (true, 256), false, false, true, None, &photos), (true, 256));
        assert_eq!(
            test_resolve(r"D:\Gallery\Set1", (true, viewmode::LIST_SIZE), false, false, true, None, &photos),
            (true, viewmode::LIST_SIZE)
        );
        // desktop.ini Generic suppresses sniffing on image folder; desktop.ini Pictures activates on subfolder-only folder
        assert_eq!(
            test_resolve(r"D:\Photos\Trip", details, false, false, true, Some(FolderTemplate::NonMedia), &photos),
            details
        );
        assert_eq!(
            test_resolve(r"D:\Albums", details, false, false, true, Some(FolderTemplate::Media), &subdirs_only),
            (true, 96)
        );
        // Inside a ZIP archive never auto-switches
        assert_eq!(
            test_resolve(r"D:\archive.zip\photos", details, false, true, true, None, &photos),
            details
        );
        // Excluded folders never auto-switch: drive roots, Downloads, Desktop, Documents, Music, Windows/Program Files
        for excluded in [
            r"C:\",
            r"D:\",
            r"\\server\share",
            r"C:\Users\me\Downloads",
            r"C:\Users\me\Desktop",
            r"C:\Users\me\Documents",
            r"C:\Users\me\Music",
            r"C:\Windows\Web\Wallpaper",
            r"C:\Program Files\App\icons",
            r"C:\ProgramData\Icons",
            r"D:\$RECYCLE.BIN\S-1-5-21",
            THIS_PC,
            HOME,
            NETWORK,
        ] {
            assert_eq!(test_resolve(excluded, details, false, false, true, None, &photos), details, "should exclude {excluded}");
        }
        // Subfolders inside Downloads / Desktop / Documents DO sniff normally
        assert_eq!(test_resolve(r"C:\Users\me\Downloads\Export", details, false, false, true, None, &photos), (true, 96));
        assert_eq!(test_resolve(r"C:\Users\me\Desktop\Shots", details, false, false, true, None, &photos), (true, 96));
        // Known Media Folders (Pictures / Videos) default to 96px even with only subfolders,
        // while non-media subfolders under Pictures stay Details
        assert_eq!(test_resolve(r"C:\Users\me\Pictures", details, false, false, true, None, &subdirs_only), (true, 96));
        assert_eq!(test_resolve(r"C:\Users\me\Pictures\2026", details, false, false, true, None, &subdirs_only), (true, 96));
        assert_eq!(test_resolve(r"C:\Users\me\Pictures\Scripts", details, false, false, true, None, &docs), details);
        assert_eq!(test_resolve(r"C:\Users\me\Pictures2\Empty", details, false, false, true, None, &subdirs_only), details);
        // Windows registry opt-out disables general sniffing while preserving Pictures/Videos and explicit desktop.ini
        assert_eq!(test_resolve(r"D:\Photos\Trip", details, false, false, false, None, &photos), details);
        assert_eq!(test_resolve(r"C:\Users\me\Pictures", details, false, false, false, None, &subdirs_only), (true, 96));
        assert_eq!(
            test_resolve(r"D:\Albums", details, false, false, false, Some(FolderTemplate::Media), &subdirs_only),
            (true, 96)
        );
        // Registry opt-out parser
        assert!(is_aftd_opt_out_value("NotSpecified"));
        assert!(is_aftd_opt_out_value(" generic "));
        assert!(!is_aftd_opt_out_value("Pictures"));
    }
}
