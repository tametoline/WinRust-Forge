//! Right-click menus, Top/Bottom bar dropdown menus, clipboard operations (file, bitmap, edited canvas, path),
//! Save As / Overwrite Save / Resize workflows, and Open With launcher.
use crate::{
    APP, canvas_rect, chrome, decode,
    edit::{ALL_ASPECTS, EditState},
    encode::{self, ResizeAction, SaveFormat},
    full, info, load, prefetch, title, wide,
    wndproc::{KeyAction, run},
};
use std::{
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Command,
    ptr::null,
    sync::Arc,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::{BI_RGB, BITMAPINFOHEADER, ClientToScreen, InvalidateRect},
    System::{DataExchange::*, Memory::*},
    UI::{
        Shell::{DROPFILES, FO_DELETE, FOF_ALLOWUNDO, SHFILEOPSTRUCTW, SHFileOperationW},
        WindowsAndMessaging::*,
    },
};
use winrust_common::{live_wallpaper, shortcuts::{self, Action}, t, wallpaper};

/// The file on screen. The previous picture stays there while the next one decodes.
pub(crate) fn shown() -> Option<PathBuf> {
    APP.with_borrow(|a| a.files.get(a.idx).filter(|_| a.note != "...").cloned())
}

/// Moves the current file to the Recycle Bin and shows the next picture.
pub(crate) fn delete_current(hwnd: HWND) {
    let Some(p) = shown() else { return };
    let started_at = std::time::SystemTime::now();
    let mut from = wide(&p.to_string_lossy());
    from.push(0); // double NUL terminator
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    (op.hwnd, op.wFunc, op.pFrom, op.fFlags) = (hwnd, FO_DELETE, from.as_ptr(), FOF_ALLOWUNDO as u16);
    if unsafe { SHFileOperationW(&mut op) } == 0 && op.fAnyOperationsAborted == 0 {
        crate::history::record_delete_async(p.clone(), started_at);
        prefetch::evict(&p);
        APP.with_borrow_mut(|a| {
            a.edit = None;
            a.files.remove(a.idx);
            a.idx = a.idx.min(a.files.len().saturating_sub(1));
            (a.img, a.anim_pbgra, a.has_alpha, a.info) = (None, None, false, None);
        });
        load(hwnd);
    }
}

/// File-level actions (Reveal, Set as wallpaper).
pub(crate) fn file(hwnd: HWND, act: KeyAction) {
    let Some(p) = shown() else { return };
    match act {
        KeyAction::Reveal => winrust_common::reveal(&p.to_string_lossy()),
        _ => {
            if let Err(e) = background(&p.to_string_lossy()) {
                unsafe { MessageBoxW(hwnd, wide(&e.to_string()).as_ptr(), wide("WinRust").as_ptr(), MB_OK | MB_ICONWARNING) };
            } else {
                chrome::show_toast(hwnd, t!("Фон рабочего стола обновлён", "Desktop background updated", ja: "デスクトップの背景に設定しました"));
            }
        }
    }
}

fn background(path: &str) -> std::io::Result<()> {
    if !wallpaper::set(path) {
        return Err(std::io::Error::last_os_error());
    }
    live_wallpaper::off();
    wallpaper::end_slideshow();
    wallpaper::clear_screens()
}

/// Anchor point in screen coordinates directly below (or above) a chrome button rect.
fn anchor_screen(hwnd: HWND, r: RECT, above: bool) -> POINT {
    let mut pt = POINT { x: r.left, y: if above { r.top } else { r.bottom } };
    unsafe { ClientToScreen(hwnd, &mut pt) };
    pt
}

/// Right-click context menu on the canvas.
pub(crate) fn open(hwnd: HWND, lp: LPARAM) {
    if shown().is_none() {
        return;
    }
    let mut pt = POINT { x: (lp & 0xFFFF) as i16 as i32, y: (lp >> 16) as i16 as i32 };
    if lp as i32 == -1 {
        let vp = canvas_rect(hwnd);
        pt = POINT { x: (vp.left + vp.right) / 2, y: (vp.top + vp.bottom) / 2 };
        unsafe { ClientToScreen(hwnd, &mut pt) };
    }
    // Edit-mode context menu: quick copy/save/undo/reset.
    let in_edit = APP.with_borrow(|a| a.edit.is_some());
    if in_edit {
        open_edit_context_menu(hwnd, pt);
        return;
    }

    let picture = APP.with_borrow(|a| a.img.is_some());
    let own = |a: Action| {
        let key = shortcuts::get(a);
        if key.is_none() { a.label().to_string() } else { format!("{}\t{}", a.label(), key.format()) }
    };
    let edit_lbl = t!("Изменить\tCtrl+E", "Edit\tCtrl+E", ja: "編集\tCtrl+E");
    let save_as = t!("Сохранить как…\tCtrl+S", "Save as…\tCtrl+S", ja: "名前を付けて保存\tCtrl+S");
    let copy_lbl = t!("Копировать\tCtrl+C", "Copy\tCtrl+C", ja: "コピー\tCtrl+C");
    let copy_path_lbl = t!("Копировать путь\tCtrl+Shift+C", "Copy path\tCtrl+Shift+C", ja: "パスのコピー\tCtrl+Shift+C");
    let resize_lbl = t!("Изменить размер…", "Resize image…", ja: "画像のサイズ変更");
    let folder = t!("Открыть расположение файла", "Open file location", ja: "ファイルの場所を開く");
    let bg_lbl = t!("Сделать фоновым изображением рабочего стола", "Set as desktop background", ja: "デスクトップの背景に設定");
    let full_lbl = if full::on() {
        t!("Выйти из полноэкранного режима\tF11", "Exit full screen\tF11", ja: "全画面表示を終了\tF11")
    } else {
        t!("Во весь экран\tF11", "Full screen\tF11", ja: "全画面表示\tF11")
    };

    let items: Vec<Option<(KeyAction, String, bool)>> = vec![
        Some((KeyAction::ToggleEdit, edit_lbl.to_string(), picture)),
        Some((KeyAction::SaveAs, save_as.to_string(), picture)),
        Some((KeyAction::Copy, copy_lbl.to_string(), true)),
        Some((KeyAction::CopyPath, copy_path_lbl.to_string(), true)),
        Some((KeyAction::Resize, resize_lbl.to_string(), picture)),
        None,
        Some((KeyAction::Print, own(Action::PhotoPrint), picture)),
        Some((KeyAction::Reveal, folder.to_string(), true)),
        Some((KeyAction::Background, bg_lbl.to_string(), picture)),
        None,
        Some((KeyAction::ActualSize, own(Action::PhotoActualSize), picture)),
        Some((KeyAction::Fit, own(Action::PhotoFit), picture)),
        Some((KeyAction::Rotate(true), own(Action::PhotoRotateCw), picture)),
        Some((KeyAction::Rotate(false), own(Action::PhotoRotateCcw), picture)),
        Some((KeyAction::FullScreen, full_lbl.to_string(), true)),
        None,
        Some((KeyAction::Delete, own(Action::PhotoDelete), true)),
    ];

    let cmd = unsafe {
        let m = CreatePopupMenu();
        for (i, item) in items.iter().enumerate() {
            match item {
                Some((_, label, on)) => {
                    AppendMenuW(m, MF_STRING | if *on { 0 } else { MF_GRAYED }, i + 1, wide(label).as_ptr());
                }
                None => { AppendMenuW(m, MF_SEPARATOR, 0, null()); }
            }
        }
        let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, null());
        DestroyMenu(m);
        cmd as usize
    };
    if let Some(Some((act, ..))) = cmd.checked_sub(1).and_then(|i| items.get(i)) {
        run(hwnd, *act);
    }
}

fn open_edit_context_menu(hwnd: HWND, pt: POINT) {
    let (can_undo, can_redo, dirty) = APP.with_borrow(|a| {
        a.edit.as_ref().map_or((false, false, false), |e| (e.can_undo(), e.can_redo(), e.is_dirty()))
    });
    let items: [Option<(usize, &str, bool)>; 7] = [
        Some((1, t!("Копировать в буфер обмена\tCtrl+C", "Copy to clipboard\tCtrl+C", ja: "クリップボードにコピー\tCtrl+C"), true)),
        Some((2, t!("Сохранить копию…\tCtrl+S", "Save a copy…\tCtrl+S", ja: "コピーとして保存\tCtrl+S"), true)),
        Some((3, t!("Сохранить (перезаписать)\tCtrl+Shift+S", "Save (overwrite)\tCtrl+Shift+S", ja: "上書き保存\tCtrl+Shift+S"), true)),
        None,
        Some((4, t!("Отменить\tCtrl+Z", "Undo\tCtrl+Z", ja: "元に戻す\tCtrl+Z"), can_undo)),
        Some((5, t!("Повторить\tCtrl+Y", "Redo\tCtrl+Y", ja: "やり直し\tCtrl+Y"), can_redo)),
        Some((6, t!("Сбросить изменения", "Reset edits", ja: "すべてリセット"), dirty)),
    ];
    let cmd = unsafe {
        let m = CreatePopupMenu();
        for it in items {
            match it {
                Some((id, lbl, on)) => { AppendMenuW(m, MF_STRING | if on { 0 } else { MF_GRAYED }, id, wide(lbl).as_ptr()); }
                None => { AppendMenuW(m, MF_SEPARATOR, 0, null()); }
            }
        }
        let c = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, null()) as usize;
        DestroyMenu(m);
        c
    };
    match cmd {
        1 => copy(hwnd),
        2 => { save_as_copy(hwnd); }
        3 => save_overwrite(hwnd),
        4 => run(hwnd, KeyAction::EditUndo),
        5 => run(hwnd, KeyAction::EditRedo),
        6 => run(hwnd, KeyAction::EditReset),
        _ => {}
    }
}

/// Top bar `⋯` More menu (matching Windows 11 Photos screenshot).
pub(crate) fn open_more_menu(hwnd: HWND, anchor: RECT) {
    let pt = anchor_screen(hwnd, anchor, false);
    let picture = APP.with_borrow(|a| a.img.is_some());
    let items: [Option<(KeyAction, &str, bool)>; 8] = [
        Some((KeyAction::SaveAs, t!("Сохранить как\tCtrl+S", "Save as\tCtrl+S", ja: "名前を付けて保存\tCtrl+S"), picture)),
        Some((KeyAction::Copy, t!("Копировать\tCtrl+C", "Copy\tCtrl+C", ja: "コピー\tCtrl+C"), true)),
        Some((KeyAction::CopyPath, t!("Копировать путь\tCtrl+Shift+C", "Copy path\tCtrl+Shift+C", ja: "パスのコピー\tCtrl+Shift+C"), true)),
        None,
        Some((KeyAction::Resize, t!("Изменить размер изображения", "Resize image", ja: "画像のサイズ変更"), picture)),
        Some((KeyAction::Background, t!("Сделать фоном рабочего стола", "Set as desktop background", ja: "デスクトップの背景に設定"), picture)),
        None,
        Some((KeyAction::Reveal, t!("Открыть расположение файла", "Open file location", ja: "ファイルの場所を開く"), true)),
    ];
    let cmd = unsafe {
        let m = CreatePopupMenu();
        for (i, item) in items.iter().enumerate() {
            match item {
                Some((_, lbl, on)) => { AppendMenuW(m, MF_STRING | if *on { 0 } else { MF_GRAYED }, i + 1, wide(lbl).as_ptr()); }
                None => { AppendMenuW(m, MF_SEPARATOR, 0, null()); }
            }
        }
        let c = TrackPopupMenu(m, TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN, pt.x, pt.y, 0, hwnd, null()) as usize;
        DestroyMenu(m);
        c
    };
    if let Some(Some((act, ..))) = cmd.checked_sub(1).and_then(|i| items.get(i)) {
        run(hwnd, *act);
    }
}

/// Top bar `プログラムから開く ⌄` dropdown.
pub(crate) fn open_with_menu(hwnd: HWND, anchor: RECT) {
    let Some(path) = shown() else { return };
    let pt = anchor_screen(hwnd, anchor, false);
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let mspaint = PathBuf::from(winrust_common::launch::system_program("mspaint.exe"));
    if mspaint.is_file() {
        entries.push((t!("Paint", "Paint", ja: "ペイント").into(), mspaint));
    }
    let choose_idx = entries.len() + 1;
    let cmd = unsafe {
        let m = CreatePopupMenu();
        for (i, (label, _)) in entries.iter().enumerate() {
            AppendMenuW(m, MF_STRING, i + 1, wide(label).as_ptr());
        }
        if !entries.is_empty() {
            AppendMenuW(m, MF_SEPARATOR, 0, null());
        }
        let choose_lbl = t!("Выбрать другое приложение…", "Choose another app…", ja: "別のアプリを選択…");
        AppendMenuW(m, MF_STRING, choose_idx, wide(choose_lbl).as_ptr());
        let c = TrackPopupMenu(m, TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN, pt.x, pt.y, 0, hwnd, null()) as usize;
        DestroyMenu(m);
        c
    };
    if cmd == choose_idx {
        use windows_sys::Win32::UI::Shell::{OAIF_ALLOW_REGISTRATION, OAIF_EXEC, OPENASINFO, SHOpenWithDialog};
        let wide_path = wide(&path.to_string_lossy());
        let info = OPENASINFO {
            pcszFile: wide_path.as_ptr(),
            pcszClass: null(),
            oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_EXEC,
        };
        unsafe { SHOpenWithDialog(hwnd, &info) };
    } else if let Some((_, exe)) = cmd.checked_sub(1).and_then(|i| entries.get(i)) {
        let _ = Command::new(exe).arg(&path).spawn();
    }
}

/// Bottom bar `66% ⌄` zoom preset dropdown.
pub(crate) fn open_zoom_menu(hwnd: HWND, anchor: RECT) {
    let pt = anchor_screen(hwnd, anchor, true);
    let presets: [(Option<f64>, &str); 8] = [
        (None, t!("По размеру окна", "Zoom to fit", ja: "画面に合わせる")),
        (Some(1.0), t!("100% (исходный размер)", "100% (Actual size)", ja: "100% (原寸)")),
        (Some(0.25), "25%"),
        (Some(0.50), "50%"),
        (Some(0.75), "75%"),
        (Some(1.50), "150%"),
        (Some(2.00), "200%"),
        (Some(4.00), "400%"),
    ];
    let cmd = unsafe {
        let m = CreatePopupMenu();
        for (i, (_, lbl)) in presets.iter().enumerate() {
            if i == 2 {
                AppendMenuW(m, MF_SEPARATOR, 0, null());
            }
            AppendMenuW(m, MF_STRING, i + 1, wide(lbl).as_ptr());
        }
        let c = TrackPopupMenu(m, TPM_RETURNCMD | TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, null()) as usize;
        DestroyMenu(m);
        c
    };
    if let Some(&(z_opt, _)) = cmd.checked_sub(1).and_then(|i| presets.get(i)) {
        match z_opt {
            None => run(hwnd, KeyAction::Fit),
            Some(z) => crate::set_zoom_centered(hwnd, z),
        }
    }
}

/// Edit mode `保存オプション ⌄` dropdown (matching Windows 11 Photos Save options + Copy to clipboard!).
pub(crate) fn open_save_options_menu(hwnd: HWND, anchor: RECT) {
    let pt = anchor_screen(hwnd, anchor, false);
    let can_overwrite = shown().is_some_and(|p| encode::is_overwritable(&p));
    let copy_save = t!("Сохранить копию…\tCtrl+S", "Save a copy…\tCtrl+S", ja: "コピーとして保存\tCtrl+S");
    let overwrite = if can_overwrite {
        t!("Сохранить (перезаписать)\tCtrl+Shift+S", "Save\tCtrl+Shift+S", ja: "上書き保存\tCtrl+Shift+S")
    } else {
        t!("Сохранить (только копия для RAW)", "Save (copy only for RAW)", ja: "上書き保存 (RAW形式はコピー保存)")
    };
    let copy_clip = t!("Копировать в буфер обмена\tCtrl+C", "Copy to clipboard\tCtrl+C", ja: "クリップボードにコピー\tCtrl+C");
    let cmd = unsafe {
        let m = CreatePopupMenu();
        AppendMenuW(m, MF_STRING, 1, wide(copy_save).as_ptr());
        AppendMenuW(m, MF_STRING | if can_overwrite { 0 } else { MF_GRAYED }, 2, wide(overwrite).as_ptr());
        AppendMenuW(m, MF_SEPARATOR, 0, null());
        AppendMenuW(m, MF_STRING, 3, wide(copy_clip).as_ptr());
        let c = TrackPopupMenu(m, TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN, pt.x, pt.y, 0, hwnd, null()) as usize;
        DestroyMenu(m);
        c
    };
    match cmd {
        1 => { save_as_copy(hwnd); }
        2 => save_overwrite(hwnd),
        3 => copy(hwnd),
        _ => {}
    }
}

/// Edit mode Crop Aspect Ratio dropdown (all 9 Windows 11 Photos ratios).
pub(crate) fn open_aspect_menu(hwnd: HWND, anchor: RECT) {
    let pt = anchor_screen(hwnd, anchor, true);
    let (cur, portrait) = APP.with_borrow(|a| {
        a.edit.as_ref().map_or((crate::edit::AspectRatio::Free, false), |e| (e.aspect, e.portrait))
    });
    let cmd = unsafe {
        let m = CreatePopupMenu();
        for (i, &asp) in ALL_ASPECTS.iter().enumerate() {
            let flags = MF_STRING | if asp == cur { MF_CHECKED } else { 0 };
            AppendMenuW(m, flags, i + 1, wide(asp.label(portrait)).as_ptr());
        }
        let c = TrackPopupMenu(m, TPM_RETURNCMD | TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, null()) as usize;
        DestroyMenu(m);
        c
    };
    if let Some(&asp) = cmd.checked_sub(1).and_then(|i| ALL_ASPECTS.get(i)) {
        APP.with_borrow_mut(|a| {
            if let Some(ed) = a.edit.as_mut() {
                ed.set_aspect(asp);
            }
        });
        unsafe { InvalidateRect(hwnd, null(), 0) };
    }
}

/// Enters or exits Edit mode (asking confirmation if discarding unsaved edits).
pub(crate) fn toggle_edit(hwnd: HWND) {
    let in_edit = APP.with_borrow(|a| a.edit.is_some());
    if in_edit {
        exit_edit(hwnd, true);
        return;
    }
    let ok = APP.with_borrow_mut(|a| {
        let Some(img) = a.img.clone() else { return false };
        a.edit = Some(EditState::new(img));
        a.zoom = None;
        a.off = (0.0, 0.0);
        a.small.clear();
        a.immediate_hq = true;
        true
    });
    if ok {
        crate::render::cancel_hq(hwnd);
        unsafe { InvalidateRect(hwnd, null(), 0) };
        title(hwnd);
    }
}

/// Leaves Edit mode. If `confirm_if_dirty` is true and there are unsaved changes, shows the dark Fluent dialog.
pub(crate) fn exit_edit(hwnd: HWND, confirm_if_dirty: bool) -> bool {
    let (dirty, dpi) = APP.with_borrow(|a| (a.edit.as_ref().is_some_and(EditState::is_dirty), a.dpi.max(96)));
    if confirm_if_dirty && dirty {
        match chrome::confirm_discard_dialog(hwnd, dpi) {
            chrome::DiscardChoice::SaveCopy => return save_as_copy(hwnd),
            chrome::DiscardChoice::Discard => {}
            chrome::DiscardChoice::Cancel => return false,
        }
    }
    APP.with_borrow_mut(|a| {
        if let Some(ed) = a.edit.take() {
            a.img = Some(ed.source);
            a.img_gen = a.img_gen.wrapping_add(1);
            a.zoom = None;
            a.off = (0.0, 0.0);
            a.small.clear();
            a.immediate_hq = true;
        }
    });
    crate::render::cancel_hq(hwnd);
    unsafe { InvalidateRect(hwnd, null(), 0) };
    title(hwnd);
    true
}

/// Copies the current edited image (`CF_DIB` only so apps paste the edited pixels!), or in View mode copies
/// file + bitmap (`CF_HDROP` + `CF_DIB`, or `CF_DIB` only when view-rotated).
pub(crate) fn copy(hwnd: HWND) {
    let edited = APP.with_borrow(|a| a.edit.as_ref().map(EditState::render_final));
    if let Some(img) = edited {
        copy_dib_only(hwnd, &img);
        chrome::show_toast(
            hwnd,
            t!("Отредактированное фото скопировано", "Edited image copied to clipboard", ja: "編集中の画像をクリップボードにコピーしました"),
        );
        return;
    }
    let Some(path) = shown() else { return };
    let (img, turns) = APP.with_borrow(|a| (a.img.clone(), a.turns));
    if turns != 0
        && let Some(i) = img.as_ref()
    {
        copy_dib_only(hwnd, i);
        chrome::show_toast(hwnd, t!("Скопировано в буфер обмена", "Copied to clipboard", ja: "クリップボードにコピーしました"));
        return;
    }
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return;
        }
        EmptyClipboard();
        put(CF_HDROP, &[&drop_files(&path)]);
        if let Some(i) = img {
            let (head, rows) = dib(&i);
            put(CF_DIB, &[&[&head[..]], &rows[..]].concat());
        }
        CloseClipboard();
    }
    chrome::show_toast(hwnd, t!("Скопировано в буфер обмена", "Copied to clipboard", ja: "クリップボードにコピーしました"));
}

/// Copies `img` purely as `CF_DIB` (without `CF_HDROP`), guaranteeing Discord/Chrome/Paint/Word paste these exact pixels.
pub(crate) fn copy_dib_only(hwnd: HWND, img: &decode::Img) {
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return;
        }
        EmptyClipboard();
        let (head, rows) = dib(img);
        put(CF_DIB, &[&[&head[..]], &rows[..]].concat());
        CloseClipboard();
    }
}

/// Copies the full file path as UTF-16 text (`CF_UNICODETEXT`).
pub(crate) fn copy_path(hwnd: HWND) {
    let Some(path) = shown() else { return };
    let text = path.to_string_lossy();
    let utf16: Vec<u8> = text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return;
        }
        EmptyClipboard();
        put(CF_UNICODETEXT, &[&utf16]);
        CloseClipboard();
    }
    chrome::show_toast(hwnd, t!("Путь скопирован", "Path copied to clipboard", ja: "パスをコピーしました"));
}

/// Saves the current image (edited canvas if in Edit Mode, else current view image) via Save As dialog.
/// Returns `true` if a file was actually written.
pub(crate) fn save_as_copy(hwnd: HWND) -> bool {
    let Some(orig_path) = shown() else { return false };
    let (img, editing) = APP.with_borrow(|a| {
        if let Some(ed) = a.edit.as_ref() {
            (Some(ed.render_final()), true)
        } else {
            (a.img.as_ref().map(|i| decode::Img { w: i.w, h: i.h, bgra: i.bgra.clone() }), false)
        }
    });
    let Some(img) = img else { return false };
    let suffix = if editing { "_edited" } else { "" };
    let suggested = encode::suggested_copy_path(&orig_path, suffix, None);
    let Some((dst, _fmt)) = encode::save_as_dialog(hwnd, &suggested) else { return false };
    if let Err(e) = encode::save_img(&dst, &img, 0.92) {
        unsafe { MessageBoxW(hwnd, wide(&e).as_ptr(), wide("PhotoView").as_ptr(), MB_OK | MB_ICONERROR) };
        return false;
    }
    prefetch::evict(&dst);
    let fname = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if editing {
        // Exit edit mode and show the newly saved copy seamlessly!
        let new_img = Arc::new(img);
        let new_info = info::read_info(&dst);
        APP.with_borrow_mut(|a| {
            a.edit = None;
            a.turns = 0;
            a.img = Some(new_img);
            a.img_gen = a.img_gen.wrapping_add(1);
            a.zoom = None;
            a.off = (0.0, 0.0);
            a.small.clear();
            a.immediate_hq = true;
            a.info = Some(new_info);
            if let Some(pos) = a.files.iter().position(|p| p.as_os_str().eq_ignore_ascii_case(dst.as_os_str())) {
                a.idx = pos;
            } else if orig_path.parent() == dst.parent() {
                let insert_at = (a.idx + 1).min(a.files.len());
                a.files.insert(insert_at, dst.clone());
                a.idx = insert_at;
            }
        });
        crate::render::cancel_hq(hwnd);
        title(hwnd);
    }
    chrome::show_toast(hwnd, format!("{}: {fname}", t!("Сохранено", "Saved", ja: "保存しました")));
    true
}

/// Overwrites the original file with the current edited canvas (redirects to Save As for read-only formats like RAW/DNG).
pub(crate) fn save_overwrite(hwnd: HWND) {
    let Some(orig_path) = shown() else { return };
    if !encode::is_overwritable(&orig_path) {
        save_as_copy(hwnd);
        return;
    }
    let Some(img) = APP.with_borrow(|a| a.edit.as_ref().map(EditState::render_final)) else { return };
    if let Err(e) = encode::save_img(&orig_path, &img, 0.92) {
        unsafe { MessageBoxW(hwnd, wide(&e).as_ptr(), wide("PhotoView").as_ptr(), MB_OK | MB_ICONERROR) };
        return;
    }
    prefetch::evict(&orig_path);
    let new_img = Arc::new(img);
    let new_info = info::read_info(&orig_path);
    APP.with_borrow_mut(|a| {
        a.edit = None;
        a.turns = 0;
        a.img = Some(new_img);
        a.img_gen = a.img_gen.wrapping_add(1);
        a.zoom = None;
        a.off = (0.0, 0.0);
        a.small.clear();
        a.immediate_hq = true;
        a.info = Some(new_info);
    });
    crate::render::cancel_hq(hwnd);
    title(hwnd);
    chrome::show_toast(hwnd, t!("Изменения сохранены", "Saved changes", ja: "上書き保存しました"));
}

/// Opens the dark "画像のサイズ変更" dialog and either saves a resized copy or copies the resized pixels to clipboard.
pub(crate) fn resize_current(hwnd: HWND) {
    let Some(orig_path) = shown() else { return };
    let (img, dpi) = APP.with_borrow(|a| {
        let cur = if let Some(ed) = a.edit.as_ref() {
            Some(ed.render_final())
        } else {
            a.img.as_ref().map(|i| decode::Img { w: i.w, h: i.h, bgra: i.bgra.clone() })
        };
        (cur, a.dpi.max(96))
    });
    let Some(img) = img else { return };
    let def_fmt = SaveFormat::from_path(&orig_path).unwrap_or(SaveFormat::Png);
    let Some(act) = encode::resize_dialog(hwnd, img.w, img.h, def_fmt, dpi) else { return };
    match act {
        ResizeAction::CopyClipboard { w, h } => match encode::resize_img(&img, w, h) {
            Ok(resized) => {
                copy_dib_only(hwnd, &resized);
                chrome::show_toast(hwnd, format!("{} ({w}×{h})", t!("Скопировано", "Copied resized image", ja: "リサイズ画像をコピーしました")));
            }
            Err(e) => unsafe { MessageBoxW(hwnd, wide(&e).as_ptr(), wide("PhotoView").as_ptr(), MB_OK | MB_ICONERROR); },
        },
        ResizeAction::SaveCopy { w, h, fmt, quality } => match encode::resize_img(&img, w, h) {
            Ok(resized) => {
                let suggested = encode::suggested_copy_path(&orig_path, &format!("_{w}x{h}"), Some(fmt));
                if let Some((dst, _)) = encode::save_as_dialog(hwnd, &suggested) {
                    if let Err(e) = encode::save_img(&dst, &resized, quality as f32 / 100.0) {
                        unsafe { MessageBoxW(hwnd, wide(&e).as_ptr(), wide("PhotoView").as_ptr(), MB_OK | MB_ICONERROR); }
                    } else {
                        prefetch::evict(&dst);
                        let fname = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        chrome::show_toast(hwnd, format!("{}: {fname}", t!("Сохранено", "Saved", ja: "保存しました")));
                    }
                }
            }
            Err(e) => unsafe { MessageBoxW(hwnd, wide(&e).as_ptr(), wide("PhotoView").as_ptr(), MB_OK | MB_ICONERROR); },
        },
    }
}

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;

unsafe fn put(format: u32, parts: &[&[u8]]) {
    unsafe {
        let block = GlobalAlloc(GMEM_MOVEABLE, parts.iter().map(|p| p.len()).sum());
        let mut to = GlobalLock(block).cast::<u8>();
        if to.is_null() {
            GlobalFree(block);
            return;
        }
        for p in parts {
            to.copy_from_nonoverlapping(p.as_ptr(), p.len());
            to = to.add(p.len());
        }
        GlobalUnlock(block);
        if SetClipboardData(format, block).is_null() {
            GlobalFree(block);
        }
    }
}

fn drop_files(path: &Path) -> Vec<u8> {
    let head = DROPFILES { pFiles: size_of::<DROPFILES>() as u32, pt: POINT { x: 0, y: 0 }, fNC: 0, fWide: 1 };
    let mut b = unsafe { std::slice::from_raw_parts((&raw const head).cast::<u8>(), size_of::<DROPFILES>()) }.to_vec();
    b.extend(path.as_os_str().encode_wide().chain([0, 0]).flat_map(u16::to_le_bytes));
    b
}

fn dib(i: &decode::Img) -> ([u8; size_of::<BITMAPINFOHEADER>()], Vec<&[u8]>) {
    let mut head: BITMAPINFOHEADER = unsafe { std::mem::zeroed() };
    (head.biSize, head.biWidth, head.biHeight) = (size_of::<BITMAPINFOHEADER>() as u32, i.w, i.h);
    (head.biPlanes, head.biBitCount, head.biCompression) = (1, 32, BI_RGB);
    (
        unsafe { std::mem::transmute::<BITMAPINFOHEADER, [u8; size_of::<BITMAPINFOHEADER>()]>(head) },
        i.bgra.chunks_exact(i.w as usize * 4).rev().collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copied_file_is_a_list_of_one_path() {
        let b = drop_files(Path::new(r"C:\é.png"));
        assert_eq!((b[0], b[16]), (20, 1));
        let text: Vec<u16> = b[20..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(String::from_utf16(&text).unwrap(), "C:\\é.png\0\0");
    }

    #[test]
    fn copied_pixels_start_with_the_lowest_row() {
        let i = decode::Img { w: 1, h: 2, bgra: vec![1, 2, 3, 255, 4, 5, 6, 255] };
        let (head, rows) = dib(&i);
        assert_eq!((head[0], head[4], head[8], head[14]), (40, 1, 2, 32));
        assert_eq!(rows, [[4, 5, 6, 255], [1, 2, 3, 255]]);
    }
}
