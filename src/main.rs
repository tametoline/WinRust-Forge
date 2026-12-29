// WinRust-Forge installer (plugin-launcher.exe): installs rust-explorer (standalone app), photoview, and player,
// with signed GitHub Releases updates (notify-only by default, configurable to automatic or off).
// The plugin exes are embedded (payload.txt, build.rs); a cargo target\release build reads payload\ two levels up in the repository. Needs admin (see app.manifest).
#![windows_subsystem = "windows"]
#![allow(unsafe_op_in_unsafe_fn, dead_code)]
#[macro_use]
extern crate winrust_common;
use winrust_common as i18n;
mod cli;
mod install;
mod notify_ui;
mod selection;
mod task;
mod ui;
mod update;
mod updater_ui;
use {cli::*, install::*, selection::*, ui::*, update::*};
use std::{
    cell::Cell,
    env, fs,
    io::Write,
    mem::{size_of, zeroed},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    ptr::{null, null_mut},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    thread,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{
        Dwm::DwmSetWindowAttribute,
        Gdi::*,
        GdiPlus::{
            FillModeAlternate, GdipAddPathArc, GdipClosePathFigure, GdipCreateFromHDC, GdipCreateLineBrushFromRect, GdipCreatePath, GdipCreatePen1, GdipCreateSolidFill, GdipDeleteBrush, GdipDeleteGraphics, GdipDeletePath, GdipDeletePen, GdipDrawLines, GdipFillPath, GdipFillPolygon, GdipFillRectangle,
            GdipSetSmoothingMode, GdiplusStartup, GdiplusStartupInput, GpBrush, GpGraphics, GpLineGradient, GpPath, GpPen, GpSolidFill, LinearGradientModeForwardDiagonal, PointF, RectF, SmoothingModeAntiAlias, UnitPixel, WrapModeTileFlipXY,
        },
    },
    System::{Console::{ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE}, LibraryLoader::GetModuleHandleW},
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

const BG: u32 = rgb(32, 32, 32); // the dialogs, charcoal
const PANEL: u32 = rgb(40, 40, 40);
const BORDER: u32 = rgb(62, 62, 62);
const TEXT: u32 = rgb(240, 240, 240);
const DIM: u32 = rgb(160, 160, 160);
const ACCENT: u32 = rgb(118, 185, 0);
const GOOD: u32 = winrust_common::style::GOOD;
const BAD: u32 = winrust_common::style::BAD;
const WM_DONE: u32 = WM_APP + 1;
const WM_MOUSELEAVE: u32 = 0x02A3; // not exported by windows-sys under the enabled features

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

/// A text in all languages (ru, en, ja, pt, zh) for static tables: `.get()` picks the current one.
#[derive(Clone, Copy)]
struct Tr(&'static str, &'static str, &'static str, &'static str, &'static str);
impl Tr {
    fn get(&self) -> &'static str {
        i18n::tables::extra(self.1, t!(self.0, self.1, ja: self.2, pt: self.3, zh: self.4))
    }
}

struct Plugin {
    name: &'static str,
    desc: Tr,
    warn: Tr, // shown in a confirmation box before install
    installed: fn() -> bool,
    actions: Option<(fn() -> Result<(), String>, fn() -> Result<(), String>)>, // (install, uninstall); None = stub
    settings: bool, // shows a gear button that opens the plugin's settings panel
    bulk: bool, // visible in the window and eligible for bulk install; false = command line only
    glyph: &'static str, // Segoe MDL2 Assets icon
    title: Tr,
    group: u8, // the window's section: SHELL, REPLACE, APPS or CLEANUP
}
// the window's sections, top down
const SHELL: u8 = 0; // the bar and the Explorer replacement
const REPLACE: u8 = 1; // open in place of Windows programs
const APPS: u8 = 2; // change nothing in Windows
const CLEANUP: u8 = 3; // turn off or remove parts of Windows

const PLUGINS: &[Plugin] = &[
    Plugin {
        name: "rust-explorer-app",
        title: Tr("Файловый менеджер", "File manager", "ファイル マネージャー", "Gerenciador de arquivos", "文件管理器"),
        group: APPS,
        desc: Tr(
            "Файловый менеджер rust-explorer (WinRust-Forge) рядом со стандартной панелью задач Windows (ярлык «WinRust Explorer» и опциональная регистрация проводником по умолчанию).",
            "WinRust-Forge rust-explorer file manager alongside the regular Windows taskbar ('WinRust Explorer' shortcut and optional default file manager registration).",
            "WinRust-Forge の rust-explorer ファイル マネージャー。Windows 標準タスクバーをそのまま使い、スタート メニュー追加と「既定のファイラー登録」の切替に対応。",
            "Gerenciador de arquivos rust-explorer (WinRust-Forge) ao lado da barra de tarefas do Windows (atalho 'WinRust Explorer' e registro opcional como gerenciador padrão).",
            "WinRust-Forge rust-explorer 文件管理器，保留原版 Windows 任务栏（添加开始菜单快捷方式，可选注册为默认文件管理器）。"
        ),
        warn: Tr(
            "Ничего системного не меняется: файл в Program Files и ярлык в меню Пуск.",
            "Nothing in the system changes: a file in Program Files and a Start menu shortcut.",
            "システム設定は変更しません: Program Files への配置とスタート メニューのショートカット作成のみです。",
            "Nada no sistema muda: um arquivo em Arquivos de Programas e um atalho no menu Iniciar.",
            "不更改任何系统设置：仅在 Program Files 中放置文件并添加开始菜单快捷方式。"
        ),
        installed: || files_dir().join(FILES_EXE).is_file(),
        actions: Some((files_install, files_uninstall)),
        settings: true,
        bulk: true,
        glyph: "\u{E8B7}", // folder
    },
    Plugin {
        name: "photoview",
        title: Tr("Просмотр фото", "Photo viewer", "フォト ビューアー", "Visualizador de fotos", "图片查看器"),
        group: APPS,
        desc: Tr(
            "Просмотрщик фото WinRust-Forge: панели как в «Фотографиях» Windows 11, обрезка с соотношениями сторон, разметка пером, копирование при редактировании, изменение размера, перетаскивание файлов и синхронизация сортировки с проводником.",
            "WinRust-Forge Photo viewer: Windows 11 Photos-style top/bottom bars, Crop with aspect ratios, Markup pen, Copy while editing, Resize, drag-and-drop file copy, fast prefetching, and synced Explorer sort order.",
            "WinRust-Forge フォト ビューアー: Windows 11 純正風の上下ツールバー、クロップ（比率プリセット・回転・反転・傾き補正）、ペン／蛍光ペン／消しゴム、編集中 Ctrl+C コピー、サイズ変更、ドラッグ＆ドロップコピー、並び順同期・高速先読み対応。",
            "Visualizador de fotos WinRust-Forge: barras superior/inferior estilo Fotos do Windows 11, corte com proporções, marcação com caneta, cópia durante a edição, redimensionamento, arrastar para copiar e pré-carregamento rápido.",
            "WinRust-Forge 图片查看器：Windows 11 照片风格上下工具栏、裁剪与纵横比、画笔标注、编辑中一键复制、调整大小、拖放复制、快速预加载及同步资源管理器排序。"
        ),
        warn: Tr(
            "Программа добавляется в «Открыть с помощью» для jpg, png, bmp, gif, tiff, webp, heic, avif. Приложением по умолчанию её делаете вы сами в Параметрах.",
            "The program is added to 'Open with' for jpg, png, bmp, gif, tiff, webp, heic, avif. You make it the default app yourself in Settings.",
            "jpg、png、bmp、gif、tiff、webp、heic、avif の「プログラムから開く」に追加されます。既定のアプリへの設定は Windows の設定から行えます。",
            "O programa é adicionado a 'Abrir com' para jpg, png, bmp, gif, tiff, webp, heic e avif. Você mesmo o define como app padrão nas Configurações.",
            "程序会被加入 jpg、png、bmp、gif、tiff、webp、heic、avif 的「打开方式」。是否设为默认应用由你在「设置」中决定。"
        ),
        installed: || pv_dir().join("photoview.exe").is_file(),
        actions: Some((pv_install, pv_uninstall)),
        settings: false,
        bulk: true,
        glyph: "\u{E91B}", // picture
    },
    Plugin {
        name: "player",
        title: Tr("Плеер", "Media player", "メディア プレーヤー", "Reprodutor de mídia", "媒体播放器"),
        group: APPS,
        desc: Tr(
            "Медиаплеер WinRust-Forge (аудио и видео через Media Foundation): запуск в одном окне, клик по экрану для паузы, плавное 70 мс затухание при перемотке без щелчков, субтитры .srt и плейлисты .m3u.",
            "WinRust-Forge Media player (audio & video via Media Foundation): single-instance playback, click-to-toggle play/pause, smooth 70 ms S-curve fade on seek/toggle, .srt subtitles, and .m3u playlists.",
            "WinRust-Forge メディア プレーヤー（Media Foundation 対応の軽量音楽・動画プレーヤー）: 単一インスタンス起動、画面クリックで再生／一時停止、シーク／切替時の 70ms S 字フェードによるプツ音低減、.srt 字幕・.m3u プレイリスト対応。",
            "Reprodutor de mídia WinRust-Forge (áudio e vídeo via Media Foundation): instância única, clique na tela para pausar, fade suave de 70 ms ao avançar sem estalos, legendas .srt e playlists .m3u.",
            "WinRust-Forge 媒体播放器（基于 Media Foundation 的轻量音视频播放器）：单实例启动、点击画面播放/暂停、跳转与切换时 70ms 平滑淡入淡出防爆音，支持 .srt 字幕与 .m3u 播放列表。"
        ),
        warn: Tr(
            "Программа добавляется в «Открыть с помощью» для mp3, wav, flac, ogg, m4a, mp4, mkv, mov, webm и др. Приложением по умолчанию её делаете вы сами в Параметрах.",
            "The program is added to 'Open with' for mp3, wav, flac, ogg, m4a, mp4, mkv, mov, webm, etc. You make it the default app yourself in Settings.",
            "mp3、wav、flac、ogg、m4a、mp4、mkv、mov、webm 等の「プログラムから開く」に追加されます。既定のアプリへの設定は Windows の設定から行えます。",
            "O programa é adicionado a 'Abrir com' para mp3, wav, flac, ogg, m4a, mp4, mkv, mov, webm etc. Você mesmo o define como app padrão nas Configurações.",
            "程序会被加入 mp3、wav、flac、ogg、m4a、mp4、mkv、mov、webm 等格式的「打开方式」。是否设为默认应用由你在「设置」中决定。"
        ),
        installed: || pl_dir().join("player.exe").is_file(),
        actions: Some((pl_install, pl_uninstall)),
        settings: false,
        bulk: true,
        glyph: "\u{E768}", // play
    },
];

static BUSY: AtomicBool = AtomicBool::new(false);
static JOB: AtomicUsize = AtomicUsize::new(usize::MAX); // what BUSY is working on: plugin index, or PLUGINS.len() = rollback
static INSTALLED: [AtomicBool; PLUGINS.len()] = [const { AtomicBool::new(false) }; PLUGINS.len()];
/// Installed components whose files differ from the copies this installer carries: the Update page offers only these (#1411).
static STALE: [AtomicBool; PLUGINS.len()] = [const { AtomicBool::new(false) }; PLUGINS.len()];
fn refresh() {
    let mut check = update::StaleCheck::new();
    for ((p, f), stale) in PLUGINS.iter().zip(&INSTALLED).zip(&STALE) {
        let on = (p.installed)();
        f.store(on, Relaxed);
        stale.store(on && p.actions.is_some() && p.group != CLEANUP && check.is_stale(p.name), Relaxed);
    }
    sync_default_filer_ui();
}
// Initialized when the window opens. Refreshing installed state preserves the user's checkbox choices.
static SELECTED: [AtomicBool; PLUGINS.len()] = [const { AtomicBool::new(false) }; PLUGINS.len()];
static MSG: Mutex<(String, bool)> = Mutex::new((String::new(), true));
thread_local! { static SETTINGS: Cell<Option<usize>> = const { Cell::new(None) }; } // plugin whose settings panel is open
thread_local! { static HOVER: Cell<Option<usize>> = const { Cell::new(None) }; }

fn main() {
    winrust_common::launch::trust_env();
    let args: Vec<String> = winrust_common::launch::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--apply-uri") {
        let raw = args.get(1).map(String::as_str).unwrap_or("");
        if let Some(ver) = notify_ui::parse_apply_uri(raw) { notify_ui::launch_update(&ver); }
        return;
    }
    if args.first().map(String::as_str) == Some("--notify") {
        let ver = args.get(1).map(String::as_str).unwrap_or("latest");
        let force = cfg!(debug_assertions) && args.iter().any(|a| a == "--force");
        if !notify_ui::show(ver, force) { std::process::exit(NOTIFY_SUPPRESSED as i32); }
        return;
    }
    if args.first().map(String::as_str) == Some("--updater") {
        let demo = cfg!(debug_assertions) && args.iter().any(|a| a == "--demo-update");
        let apply = args.iter().position(|a| a == "--apply").and_then(|i| args.get(i + 1)).cloned();
        updater_ui::run(demo, apply);
        return;
    }
    if !args.is_empty() {
        std::process::exit(cli(&args));
    }
    refresh();
    reset_selection();
    unsafe {
        let (mut token, mut input): (usize, GdiplusStartupInput) = (0, zeroed());
        input.GdiplusVersion = 1;
        GdiplusStartup(&mut token, &input, null_mut());
        let hi = GetModuleHandleW(null());
        let cls = wide("WinRust");
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: hi, hCursor: LoadCursorW(null_mut(), IDC_ARROW), lpszClassName: cls.as_ptr(), ..zeroed() };
        RegisterClassW(&wc);
        let s = ui::scale();
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let mut r = RECT { left: 0, top: 0, right: (WIN_W * s) as i32, bottom: (WIN_H * s) as i32 };
        AdjustWindowRect(&mut r, style, 0);
        let title = wide("WinRust-Forge");
        let hwnd = CreateWindowExW(0, cls.as_ptr(), title.as_ptr(), style | WS_VISIBLE, CW_USEDEFAULT, CW_USEDEFAULT, r.right - r.left, r.bottom - r.top, null_mut(), null_mut(), hi, null());
        winrust_common::icons::apply(hwnd, 1);
        let h = hwnd as isize;
        thread::spawn(move || {
            if update::look_for_update().is_some() {
                InvalidateRect(h as HWND, null(), 0);
            }
        });
        DwmSetWindowAttribute(hwnd, 20, &1i32 as *const i32 as *const _, 4); // dark title bar
        DwmSetWindowAttribute(hwnd, 35, &ui::HEAD as *const u32 as *const _, 4); // caption colour = the header's (Win11; ignored on Win10)
        let mut m: MSG = zeroed();
        while winrust_common::msg::next(&mut m) {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
}
