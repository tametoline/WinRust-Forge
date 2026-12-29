//! Win32 child window (`RxColumnsWnd`), mouse/keyboard interaction, inline rename, drag-and-drop,
//! and asynchronous ancestor/child/preview/icon workers for Column View.
#![allow(unsafe_op_in_unsafe_fn)]

use super::*;
use std::mem::size_of;
use windows_sys::Win32::{
    Graphics::Gdi::*,
    Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL},
    System::LibraryLoader::GetModuleHandleW,
    UI::Input::KeyboardAndMouse::*,
};

const COL_CLASS: &str = "RxColumnsWnd";
const WM_MOUSELEAVE: u32 = 0x02A3;
const WHEEL_LINES: i32 = 3;

pub(super) fn client_width(hwnd: HWND) -> i32 {
    if hwnd.is_null() {
        return 0;
    }
    let mut cr: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(hwnd, &mut cr); }
    cr.right
}

pub(super) fn content_height(hwnd: HWND) -> i32 {
    if hwnd.is_null() {
        return 0;
    }
    let mut cr: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(hwnd, &mut cr); }
    let need_h = CS.with(|c| c.try_borrow().is_ok_and(|s| paint::hscroll_needed(&s, cr.right)));
    if need_h { (cr.bottom - ui::sc(HSCROLL_H_DIP)).max(0) } else { cr.bottom }
}

pub(super) fn rows_view_h(hwnd: HWND) -> i32 {
    (content_height(hwnd) - hdr_h_px()).max(0)
}

pub(super) unsafe fn ensure_window(main: HWND) -> HWND {
    let existing = CS.with_borrow(|s| s.hwnd);
    if !existing.is_null() {
        return existing;
    }
    if main.is_null() || desk() {
        return ptr::null_mut();
    }
    let inst = GetModuleHandleW(ptr::null());
    let cls = w(COL_CLASS);
    let mut wc: WNDCLASSEXW = std::mem::zeroed();
    wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
    wc.style = CS_DBLCLKS;
    wc.lpfnWndProc = Some(col_proc);
    wc.hInstance = inst;
    wc.hCursor = LoadCursorW(ptr::null_mut(), IDC_ARROW);
    wc.lpszClassName = cls.as_ptr();
    RegisterClassExW(&wc);

    let hwnd = CreateWindowExW(
        0,
        cls.as_ptr(),
        ptr::null(),
        WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS | WS_TABSTOP,
        0,
        0,
        0,
        0,
        main,
        ptr::null_mut(),
        inst,
        ptr::null(),
    );
    if !hwnd.is_null() {
        CS.with_borrow_mut(|s| {
            s.hwnd = hwnd;
            s.main = main;
        });
        let _ = sh::register_drop(hwnd as *mut _, main as isize);
    }
    hwnd
}

// ---------- async workers ----------

pub(super) fn enqueue_dir_load(epoch: u64, hwnd: isize, dir: PathBuf, order: (usize, bool)) {
    let tx = DIR_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<(u64, isize, PathBuf, (usize, bool))>();
        std::thread::spawn(move || {
            for (g, hw, d, ord) in rx {
                if g < DIR_GEN.load(AOrd::Relaxed).saturating_sub(4) {
                    continue;
                }
                let res = match listing::rows_of_dir(&d, ord) {
                    Some(rows) => Ok(rows.into_iter().filter(|r| !r.hdr).collect()),
                    None => Err(t!(
                        "Не удалось открыть папку",
                        "Couldn't open folder",
                        ja: "フォルダーを開けませんでした",
                        zh: "无法打开文件夹"
                    )
                    .to_string()),
                };
                if let Ok(mut inbox) = dir_inbox().lock() {
                    inbox.push(DirAnswer { dir: d, sort: ord, rows: res });
                }
                unsafe { PostMessageW(hw as HWND, WM_COL_DIR, g as usize, 0); }
            }
        });
        tx
    });
    let _ = tx.send((epoch, hwnd, dir, order));
}

pub(super) fn request_preview(path: PathBuf, name: String, size: u64, time: u64) {
    let hwnd = CS.with_borrow(|s| s.hwnd);
    if hwnd.is_null() {
        return;
    }
    let already_same = CS.with_borrow(|s| {
        s.preview.as_ref().is_some_and(|p| p.path == path && p.size == size && p.time == time)
    });
    if already_same {
        return;
    }
    let type_text = listing::type_text(&name, false);
    let px = ui::sc(256).clamp(128, 384);
    let epoch = PREVIEW_GEN.fetch_add(1, AOrd::Relaxed) + 1;
    CS.with_borrow_mut(|s| {
        s.preview = Some(PreviewState {
            path: path.clone(),
            name,
            size,
            time,
            type_text,
            bmp: 0,
            dims: None,
            loading: true,
        });
    });
    let tx = PREVIEW_TX.get_or_init(|| {
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
        let (tx, rx) = mpsc::channel::<(u64, isize, PathBuf, i32)>();
        std::thread::spawn(move || {
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            for (g, hw, p, req_px) in rx {
                if g != PREVIEW_GEN.load(AOrd::Relaxed) {
                    continue;
                }
                let bmp = if !icons_only::on() { sh::image(&p, req_px).unwrap_or(0) } else { 0 };
                if g != PREVIEW_GEN.load(AOrd::Relaxed) {
                    if bmp != 0 {
                        unsafe { DeleteObject(bmp as HGDIOBJ); }
                    }
                    continue;
                }
                let dims = if is_pic(&p) { image_dims(&p) } else { None };
                let ans = PreviewAnswer { epoch: g, path: p, bmp, dims };
                if let Ok(mut slot) = preview_done().lock() {
                    if let Some(old) = slot.replace(ans) {
                        if old.bmp != 0 {
                            unsafe { DeleteObject(old.bmp as HGDIOBJ); }
                        }
                    }
                }
                unsafe { PostMessageW(hw as HWND, WM_COL_PREVIEW, g as usize, 0); }
            }
        });
        tx
    });
    let _ = tx.send((epoch, hwnd as isize, path, px));
}

fn image_dims(path: &Path) -> Option<(u32, u32)> {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::{Foundation::GENERIC_READ, Graphics::Imaging::*, System::Com::*};
    use windows::core::HSTRING;
    if fs::metadata(path).is_ok_and(|m| m.file_attributes() & 0x0044_0000 != 0) {
        return None; // online-only OneDrive placeholder
    }
    unsafe {
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let dec = f
            .CreateDecoderFromFilename(&HSTRING::from(path.to_string_lossy().as_ref()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let frame = dec.GetFrame(0).ok()?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).ok()?;
        (w > 0 && h > 0).then_some((w, h))
    }
}

pub(super) fn icon_for(hwnd: HWND, full_path: &Path, name: &str, is_dir: bool) -> i32 {
    let pkey = norm_key(full_path);
    if let Some(idx) = PATH_ICONS.with_borrow(|m| m.get(&pkey).copied()) {
        return idx;
    }
    let ext_key = if is_dir {
        "\\".to_string()
    } else {
        let base = name.rsplit(['\\', '/']).next().unwrap_or(name);
        base.rfind('.').map_or_else(String::new, |i| base[i..].to_lowercase())
    };
    let fallback = EXT_ICONS.with_borrow_mut(|m| {
        if let Some(&idx) = m.get(&ext_key) {
            return idx;
        }
        let mut fi: SHFILEINFOW = unsafe { std::mem::zeroed() };
        let sample = if is_dir { "x".to_string() } else if ext_key.is_empty() { "x".to_string() } else { format!("x{ext_key}") };
        let attr = if is_dir { FILE_ATTRIBUTE_DIRECTORY } else { FILE_ATTRIBUTE_NORMAL };
        unsafe {
            SHGetFileInfoW(
                w(&sample).as_ptr(),
                attr,
                &mut fi,
                size_of::<SHFILEINFOW>() as u32,
                SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
            );
        }
        m.insert(ext_key.clone(), fi.iIcon);
        fi.iIcon
    });

    let per_file = is_dir
        || matches!(
            ext_key.as_str(),
            ".exe" | ".lnk" | ".ico" | ".url" | ".cur" | ".ani" | ".scr" | ".msi" | ".appref-ms"
        );
    if per_file && !hwnd.is_null() {
        let ask = PATH_ICONS_ASKED.with_borrow_mut(|s| s.insert(pkey.clone()));
        if ask {
            let tx = ICON_TX.get_or_init(|| {
                let (tx, rx) = mpsc::channel::<(isize, String, PathBuf)>();
                std::thread::spawn(move || {
                    for (hw, key, path) in rx {
                        let mut fi: SHFILEINFOW = unsafe { std::mem::zeroed() };
                        let ok = unsafe {
                            SHGetFileInfoW(
                                w(&path.to_string_lossy()).as_ptr(),
                                0,
                                &mut fi,
                                size_of::<SHFILEINFOW>() as u32,
                                SHGFI_SYSICONINDEX | SHGFI_SMALLICON,
                            )
                        } != 0;
                        if ok && fi.iIcon >= 0 {
                            if let Ok(mut inbox) = icon_inbox().lock() {
                                inbox.push(IconAnswer { key, icon: fi.iIcon });
                            }
                            unsafe { PostMessageW(hw as HWND, WM_COL_ICON, 0, 0); }
                        }
                    }
                });
                tx
            });
            let _ = tx.send((hwnd as isize, pkey, full_path.to_path_buf()));
        }
    }
    fallback
}

// ---------- hit testing ----------

enum Hit {
    Divider(usize),
    PreviewDivider,
    HScrollTrack(i32),
    HScrollThumb,
    VScrollThumb(usize),
    ColSortChip(usize),
    ColHeader(usize),
    RowMark(usize, usize),
    Row(usize, usize),
    ColEmpty(usize),
    Preview,
    None,
}

fn hit_test(st: &ColState, x: i32, y: i32, cw: i32, ch: i32) -> Hit {
    if let Some(bar) = paint::hscroll_bar_rect(st, cw, ch) {
        if y >= bar.top {
            if let Some(thumb) = paint::hscroll_thumb_rect(st, cw, ch) {
                if x >= thumb.left && x <= thumb.right {
                    return Hit::HScrollThumb;
                }
            }
            return Hit::HScrollTrack(x);
        }
    }
    let content_h = if paint::hscroll_needed(st, cw) { (ch - ui::sc(HSCROLL_H_DIP)).max(0) } else { ch };
    if y < 0 || y >= content_h {
        return Hit::None;
    }
    let hdr_h = hdr_h_px().min(content_h);
    let grip = ui::sc(DIVIDER_GRIP_DIP) / 2;
    let rh = row_h_px();
    let mut cx = -st.scroll_x;
    for (ci, col) in st.cols.iter().enumerate() {
        let w = col_w_px(col);
        let col_l = cx;
        let col_r = cx + w;
        cx = col_r;
        if (x - col_r).abs() <= grip {
            return Hit::Divider(ci);
        }
        if x >= col_l && x < col_r {
            if y < hdr_h {
                let chip = paint::sort_chip_rect(col_l, col_r, hdr_h);
                if x >= chip.left && x <= chip.right && y >= chip.top && y <= chip.bottom {
                    return Hit::ColSortChip(ci);
                }
                return Hit::ColHeader(ci);
            }
            if let Some(thumb) = paint::vscroll_thumb_rect(col, col_r, hdr_h, content_h) {
                if x >= thumb.left - ui::sc(2) && y >= thumb.top && y <= thumb.bottom {
                    return Hit::VScrollThumb(ci);
                }
            }
            let rel_y = y - hdr_h + col.scroll_y - ui::sc(4);
            if rel_y >= 0 {
                let ri = (rel_y / rh) as usize;
                if ri < col.rows.len() {
                    if marks::on() && !col.rows[ri].hdr && !is_special_row(&col.rows[ri].name) {
                        let rr = paint::row_rect_at(col, col_l, col_r, hdr_h, content_h, rh, ri);
                        let geom = marks::column_mark_geometry(rr);
                        if marks::pt_in_rect(geom.hit, POINT { x, y }) {
                            return Hit::RowMark(ci, ri);
                        }
                    }
                    return Hit::Row(ci, ri);
                }
            }
            return Hit::ColEmpty(ci);
        }
    }
    if st.preview.is_some() {
        let pw = preview_w_px(st);
        let pr = cx + pw;
        if (x - pr).abs() <= grip {
            return Hit::PreviewDivider;
        }
        if x >= cx && x < pr {
            return Hit::Preview;
        }
    }
    Hit::None
}

// ---------- navigation & selection core ----------

/// Synchronizes `ST.dir`, `ST.rows`, sort state, address bar, window/tab titles, history, and status line to `cols[active_col]`.
fn sync_browser_to_active_col(record_history: bool) {
    let info = CS.with_borrow(|s| {
        let col = s.cols.get(s.active_col)?;
        Some((s.main, col.dir.clone(), col.rows.clone(), col.sort))
    });
    let Some((main, dir, rows, sort)) = info else { return };
    let prev_dir = ST.with_borrow(|st| st.dir.clone());
    let changed_dir = prev_dir != dir;
    if changed_dir && filter::is_active() {
        if let Some(full) = filter::with_full_rows(&prev_dir, |r| r.to_vec()) {
            let prev_key = norm_key(&prev_dir);
            CS.with_borrow_mut(|s| {
                for col in &mut s.cols {
                    if norm_key(&col.dir) == prev_key {
                        col.rows = full;
                        break;
                    }
                }
            });
        }
    }
    SORT_COL.store(sort.0, Relaxed);
    SORT_ASC.store(sort.1, Relaxed);
    ST.with_borrow_mut(|st| {
        if let Some(t) = st.tabs.get_mut(st.active) {
            t.set_dir(dir.clone());
        }
        st.dir = dir.clone();
        st.rows = rows.clone();
        st.labels.clear();
        st.hidden.clear();
        st.groups.clear();
        if record_history && changed_dir && !NAV.load(Relaxed) {
            st.hist.visit(dir.clone());
        }
    });
    if changed_dir {
        filter::on_dir_changed(main, &dir);
        if filter::can_filter_dir(&dir) {
            filter::note_rows(&dir, &rows);
        }
        unsafe { filter::sync_visibility(main); }
        folders::visited(&dir);
        SEEN_CHANGE.set(listing::changed_at(&dir));
        let (edit, tab, active) = ST.with_borrow(|st| (st.edit, st.tab, st.active));
        unsafe {
            SetWindowTextW(main, w(&window_title(&dir)).as_ptr());
            SetWindowTextW(edit, w(&address_text(&dir)).as_ptr());
        }
        tab_text(tab, active, &label(&dir), false);
        ui::place_edit(tab);
        ui::nav_follow();
        ui::nav_dirty();
    }
    details::refresh();
    unsafe {
        ui::status_dirty(main);
        dual::invalidate_headers();
    }
}

/// Applies a selection click or keyboard step on `(ci, ri)` and opens child folder / preview column cleanly.
pub(super) fn select_item(ci: usize, ri: usize, ctrl: bool, shift: bool) {
    let (hwnd, child_to_load, preview_req, changed_active) = CS.with_borrow_mut(|s| {
        if ci >= s.cols.len() || ri >= s.cols[ci].rows.len() {
            return (ptr::null_mut(), None, None, false);
        }
        let changed_active = s.active_col != ci;
        s.active_col = ci;

        // Update ancestor trail names up to `ci`
        for k in 0..ci {
            let child_dir = s.cols[k + 1].dir.clone();
            let parent_dir = s.cols[k].dir.clone();
            s.cols[k].trail_name = child_name_of(&parent_dir, &child_dir);
        }

        let col = &mut s.cols[ci];
        if ctrl {
            if let Some(pos) = col.selected.iter().position(|&x| x == ri) {
                col.selected.remove(pos);
            } else {
                col.selected.push(ri);
                col.selected.sort_unstable();
            }
            col.focus_row = Some(ri);
            col.anchor = Some(ri);
        } else if shift {
            let anc = col.anchor.unwrap_or(ri).min(col.rows.len().saturating_sub(1));
            let (lo, hi) = if anc <= ri { (anc, ri) } else { (ri, anc) };
            col.selected = (lo..=hi).collect();
            col.focus_row = Some(ri);
        } else {
            col.selected = vec![ri];
            col.focus_row = Some(ri);
            col.anchor = Some(ri);
        }

        let view_h = rows_view_h(s.hwnd);
        let rh = row_h_px();
        s.cols[ci].scroll_y = ensure_row_visible(s.cols[ci].scroll_y, ri, s.cols[ci].rows.len(), rh, view_h);

        let mut child_to_load: Option<(PathBuf, (usize, bool))> = None;
        let mut preview_req = None;

        if s.cols[ci].selected.len() == 1 {
            let sel_i = s.cols[ci].selected[0];
            let (row_name, is_dir, size, time) = {
                let r = &s.cols[ci].rows[sel_i];
                (r.name.clone(), r.dir, r.size, r.time)
            };
            let full_path = crate::exact::row_path(&s.cols[ci].dir, &row_name);
            if is_dir {
                s.preview = None;
                s.cols[ci].trail_name = Some(row_name);
                let already_open = s.cols.get(ci + 1).is_some_and(|c| norm_key(&c.dir) == norm_key(&full_path));
                if already_open {
                    s.cols.truncate(ci + 2);
                    // Clear selection inside child preview column so active focus is clear
                    s.cols[ci + 1].selected.clear();
                    s.cols[ci + 1].focus_row = None;
                    s.cols[ci + 1].trail_name = None;
                } else {
                    s.cols.truncate(ci + 1);
                    let key = norm_key(&full_path);
                    let width = s.saved_widths.get(&key).copied().unwrap_or(COL_DEFAULT_W_DIP);
                    let want_sort = folders::for_dir(&full_path).0;
                    if let Some((cached_sort, mut cached_rows)) = s.dir_cache.get(&key).cloned() {
                        if cached_sort != want_sort {
                            listing::sort_rows_in(&mut cached_rows, Some(&full_path), want_sort.0, want_sort.1, None);
                            s.dir_cache.insert(key.clone(), (want_sort, cached_rows.clone()));
                        }
                        let mut child = Column::new(full_path, width, want_sort, false);
                        child.rows = cached_rows;
                        s.cols.push(child);
                    } else {
                        s.cols.push(Column::new(full_path.clone(), width, want_sort, true));
                        child_to_load = Some((full_path, want_sort));
                    }
                }
            } else {
                s.cols[ci].trail_name = None;
                s.cols.truncate(ci + 1);
                preview_req = Some((full_path, row_name, size, time));
            }
        } else {
            s.cols[ci].trail_name = None;
            s.cols.truncate(ci + 1);
            s.preview = None;
        }

        // Auto-scroll horizontally so active column and its newly opened child/preview stay visible
        let view_w = client_width(s.hwnd);
        let span_l = col_left_unscrolled(s, ci);
        let span_r = total_content_w(s);
        s.scroll_x = ensure_x_visible(s.scroll_x, span_l, span_r, span_r, view_w);
        (s.hwnd, child_to_load, preview_req, changed_active)
    });

    if let Some((child_dir, child_sort)) = child_to_load {
        if !hwnd.is_null() {
            let epoch = DIR_GEN.fetch_add(1, AOrd::Relaxed) + 1;
            enqueue_dir_load(epoch, hwnd as isize, child_dir, child_sort);
        }
    }
    if let Some((path, name, size, time)) = preview_req {
        request_preview(path, name, size, time);
    }
    sync_browser_to_active_col(changed_active);
    if quicklook::is_open() {
        let info = CS.with_borrow(|s| {
            let col = s.cols.get(s.active_col)?;
            let paths = col.selected_paths();
            (paths.len() == 1).then(|| (s.main, paths[0].clone()))
        });
        if let Some((main, path)) = info {
            unsafe { quicklook::sync_selection(main, path); }
        }
    }
    if !hwnd.is_null() {
        unsafe { InvalidateRect(hwnd, ptr::null(), 0); }
    }
}

pub(super) fn context_menu_pos() -> POINT {
    CS.with_borrow(|s| {
        let mut pt = POINT { x: ui::sc(12), y: hdr_h_px() + ui::sc(12) };
        if let Some(col) = s.cols.get(s.active_col) {
            let col_l = col_left_unscrolled(s, s.active_col) - s.scroll_x;
            pt.x = (col_l + ui::sc(28)).max(ui::sc(8));
            if let Some(ri) = col.primary_row() {
                let rh = row_h_px();
                pt.y = (hdr_h_px() + ui::sc(4) + (ri as i32 + 1) * rh - col.scroll_y).max(hdr_h_px() + ui::sc(8));
            }
        }
        if !s.hwnd.is_null() {
            unsafe { ClientToScreen(s.hwnd, &mut pt); }
        }
        pt
    })
}

/// Focuses column `ci` without collapsing/truncating any child columns to its right.
fn focus_column_keep(ci: usize) {
    let info = CS.with_borrow_mut(|s| {
        if ci >= s.cols.len() {
            return None;
        }
        let changed = s.active_col != ci;
        s.active_col = ci;
        let trail = s.cols[ci].trail_name.clone();
        if s.cols[ci].selected.is_empty() {
            if let Some(pos) = trail
                .as_deref()
                .and_then(|tn| s.cols[ci].rows.iter().position(|r| r.name.eq_ignore_ascii_case(tn)))
            {
                s.cols[ci].selected = vec![pos];
                s.cols[ci].focus_row = Some(pos);
                s.cols[ci].anchor = Some(pos);
            }
        }
        let view_w = client_width(s.hwnd);
        let span_l = col_left_unscrolled(s, ci);
        let span_r = span_l + col_w_px(&s.cols[ci]);
        let total = total_content_w(s);
        s.scroll_x = ensure_x_visible(s.scroll_x, span_l, span_r, total, view_w);
        Some((s.hwnd, changed))
    });
    let Some((hwnd, changed)) = info else { return };
    if changed {
        sync_browser_to_active_col(false);
    }
    if !hwnd.is_null() {
        unsafe { InvalidateRect(hwnd, ptr::null(), 0); }
    }
}

/// Toggles the blue diamond quick-marker on row `(ci, ri)` without changing selection or starting a drag.
fn toggle_column_row_mark(hwnd: HWND, ci: usize, ri: usize) {
    let info = CS.with_borrow(|s| {
        let col = s.cols.get(ci)?;
        let r = col.rows.get(ri)?;
        if r.hdr || is_special_row(&r.name) {
            return None;
        }
        Some((s.main, crate::exact::row_path(&col.dir, &r.name), col.sort))
    });
    let Some((main, path, col_sort)) = info else { return };
    marks::toggle_path(main, &path);
    if filter::marked_only() {
        filter::reapply(main);
    } else if col_sort.0 == marks::SORT_COL_MARK {
        sort_column_at(main, ci, col_sort.0, col_sort.1);
    } else if !hwnd.is_null() {
        unsafe { InvalidateRect(hwnd, ptr::null(), 0); }
    }
    unsafe { dual::invalidate_partner_list(); }
}

/// Opens the per-column Sort popup menu for column `ci` anchored at `at`.
fn open_column_sort_menu(ci: usize, at: POINT) {
    let info = CS.with_borrow(|s| {
        let col = s.cols.get(ci)?;
        Some((s.main, col.sort))
    });
    let Some((main, (cur_col, cur_asc))) = info else { return };
    if let Some((new_col, new_asc)) = menus::track_column_sort_menu(main, cur_col, cur_asc, Some(at)) {
        sort_column_at(main, ci, new_col, new_asc);
    }
}

/// Focuses column `ci` with empty selection (clicking blank space in a column, or entering an empty folder).
fn focus_column_empty(ci: usize) {
    let (hwnd, changed) = CS.with_borrow_mut(|s| {
        if ci >= s.cols.len() {
            return (ptr::null_mut(), false);
        }
        let changed = s.active_col != ci;
        s.active_col = ci;
        s.cols[ci].selected.clear();
        s.cols[ci].focus_row = None;
        s.cols[ci].anchor = None;
        s.cols[ci].trail_name = None;
        s.cols.truncate(ci + 1);
        s.preview = None;
        for k in 0..ci {
            let child_dir = s.cols[k + 1].dir.clone();
            let parent_dir = s.cols[k].dir.clone();
            s.cols[k].trail_name = child_name_of(&parent_dir, &child_dir);
        }
        let view_w = client_width(s.hwnd);
        let span_l = col_left_unscrolled(s, ci);
        let span_r = span_l + col_w_px(&s.cols[ci]);
        let total = total_content_w(s);
        s.scroll_x = ensure_x_visible(s.scroll_x, span_l, span_r, total, view_w);
        (s.hwnd, changed)
    });
    sync_browser_to_active_col(changed);
    if !hwnd.is_null() {
        unsafe { InvalidateRect(hwnd, ptr::null(), 0); }
    }
}

/// Steps into the next column on the right (`→` or double-clicking a folder).
fn step_right() {
    let target = CS.with_borrow(|s| {
        let next = s.active_col + 1;
        let child = s.cols.get(next)?;
        Some((next, !child.rows.is_empty()))
    });
    let Some((next, has_rows)) = target else { return };
    if has_rows {
        select_item(next, 0, false, false);
    } else {
        focus_column_empty(next);
    }
}

/// Steps back to the parent column on the left (`←`), keeping the child folder selected.
fn step_left() {
    let target = CS.with_borrow(|s| {
        if s.active_col == 0 {
            return None;
        }
        let prev = s.active_col - 1;
        let child_dir = &s.cols[s.active_col].dir;
        let tn = child_name_of(&s.cols[prev].dir, child_dir);
        let row = tn
            .as_deref()
            .and_then(|t| s.cols[prev].rows.iter().position(|r| r.name.eq_ignore_ascii_case(t)))
            .or(s.cols[prev].focus_row)
            .or_else(|| (!s.cols[prev].rows.is_empty()).then_some(0));
        Some((prev, row))
    });
    let Some((prev, row)) = target else { return };
    match row {
        Some(r) => select_item(prev, r, false, false),
        None => focus_column_empty(prev),
    }
}

/// Moves vertically within the active column (`↑`, `↓`, `Home`, `End`, `PageUp`, `PageDown`).
fn step_vertical(delta: i32, shift: bool, edge: Option<bool>) {
    let target = CS.with_borrow(|s| {
        let ci = s.active_col;
        let col = s.cols.get(ci)?;
        if col.rows.is_empty() {
            return None;
        }
        let last = col.rows.len() - 1;
        let next_row = match edge {
            Some(true) => 0,
            Some(false) => last,
            None => match col.focus_row {
                Some(cur) => (cur as i32 + delta).clamp(0, last as i32) as usize,
                None => if delta >= 0 { 0 } else { last },
            },
        };
        Some((ci, next_row))
    });
    if let Some((ci, next_row)) = target {
        select_item(ci, next_row, false, shift);
    }
}

/// Opens the primary selected item (Enter / double-click): enters folder column or launches file.
fn activate_primary() {
    let info = CS.with_borrow(|s| {
        let col = s.cols.get(s.active_col)?;
        let ri = col.primary_row()?;
        let r = col.rows.get(ri)?;
        let path = crate::exact::row_path(&col.dir, &r.name);
        Some((s.main, path, r.dir))
    });
    let Some((main, path, is_dir)) = info else { return };
    if is_dir {
        step_right();
    } else {
        unsafe { activate(main, path, false); }
    }
}

/// Auto-fits column `ci`'s width to its longest displayed filename (on divider double-click).
fn autofit_column(ci: usize) {
    let hwnd = CS.with_borrow_mut(|s| {
        let Some(col) = s.cols.get(ci) else { return ptr::null_mut() };
        let mut max_px = ui::sc(COL_MIN_W_DIP);
        unsafe {
            let dc = GetDC(s.hwnd);
            let f = ui::font(13, 600, winrust_common::style::ui_face()) as HFONT;
            let old = SelectObject(dc, f as HGDIOBJ);
            let extra = ui::sc(62);
            for r in col.rows.iter().take(400) {
                let shown = shown_name(&r.name, r.dir);
                let wide = w(&shown);
                let mut sz: SIZE = std::mem::zeroed();
                if GetTextExtentPoint32W(dc, wide.as_ptr(), (wide.len() as i32 - 1).max(0), &mut sz) != 0 {
                    max_px = max_px.max(sz.cx + extra);
                }
            }
            SelectObject(dc, old);
            DeleteObject(f as HGDIOBJ);
            ReleaseDC(s.hwnd, dc);
        }
        let scale = ui::sc(100).max(50) as f32 / 100.0;
        let dip = ((max_px as f32 / scale).round() as i32).clamp(COL_MIN_W_DIP, COL_MAX_W_DIP);
        let key = norm_key(&s.cols[ci].dir);
        s.cols[ci].width_dip = dip;
        s.saved_widths.insert(key, dip);
        let view_w = client_width(s.hwnd);
        let total = total_content_w(s);
        s.scroll_x = clamp_scroll_x(s.scroll_x, total, view_w);
        s.hwnd
    });
    if !hwnd.is_null() {
        unsafe { InvalidateRect(hwnd, ptr::null(), 0); }
    }
}

// ---------- inline F2 rename ----------

pub(super) fn begin_inline_rename(main: HWND) {
    let target = CS.with_borrow_mut(|s| {
        if !s.visible || s.hwnd.is_null() {
            return None;
        }
        if !s.rename_edit.is_null() {
            let old = s.rename_edit;
            s.rename_edit = ptr::null_mut();
            s.rename_target = None;
            unsafe { DestroyWindow(old); }
        }
        let ci = s.active_col;
        let col = s.cols.get(ci)?;
        let ri = col.primary_row()?;
        let r = col.rows.get(ri)?;
        let rh = row_h_px();
        let col_l = col_left_unscrolled(s, ci) - s.scroll_x;
        let col_r = col_l + col_w_px(col);
        let ry = hdr_h_px() + ui::sc(4) + ri as i32 * rh - col.scroll_y;
        let ex = col_l + ui::sc(if marks::on() { 40 } else { 32 });
        let ew = (col_r - ex - ui::sc(10)).max(ui::sc(60));
        let eh = (rh - ui::sc(4)).max(ui::sc(18));
        let rect = RECT { left: ex, top: ry + ui::sc(2), right: ex + ew, bottom: ry + ui::sc(2) + eh };
        Some((s.hwnd, main, ci, ri, col.dir.clone(), r.name.clone(), r.dir, rect))
    });
    let Some((hwnd, _main, ci, ri, dir, name, is_dir, rect)) = target else { return };

    let shown = shown_name(&name, is_dir);
    let edit = unsafe {
        let e = CreateWindowExW(
            WS_EX_CLIENTEDGE,
            w("EDIT").as_ptr(),
            w(&shown).as_ptr(),
            WS_CHILD | WS_VISIBLE | ES_AUTOHSCROLL as u32,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            hwnd,
            ptr::null_mut(),
            GetModuleHandleW(ptr::null()),
            ptr::null(),
        );
        if !e.is_null() {
            let f = ui::font(13, 400, winrust_common::style::ui_face());
            SendMessageW(e, WM_SETFONT, f as usize, 1);
            let old = SetWindowLongPtrW(e, GWLP_WNDPROC, rename_edit_proc as *const () as isize);
            RENAME_OLD_PROC.set(old);
            SetFocus(e);
            // Select stem (up to last '.') for files, full name for folders
            let sel_end = if is_dir {
                shown.encode_utf16().count()
            } else {
                shown
                    .rfind('.')
                    .filter(|&dot| dot > 0)
                    .map_or_else(|| shown.encode_utf16().count(), |dot| shown[..dot].encode_utf16().count())
            };
            SendMessageW(e, EM_SETSEL, 0, sel_end as isize);
        }
        e
    };
    if !edit.is_null() {
        CS.with_borrow_mut(|s| {
            s.rename_edit = edit;
            s.rename_target = Some((ci, ri, dir, name, is_dir));
        });
    }
}

unsafe fn finish_inline_rename(commit: bool) {
    let info = CS.with_borrow_mut(|s| {
        let edit = s.rename_edit;
        s.rename_edit = ptr::null_mut();
        let target = s.rename_target.take();
        (s.hwnd, s.main, edit, target)
    });
    let (hwnd, main, edit, target) = info;
    if edit.is_null() {
        return;
    }
    let typed = if commit {
        let len = GetWindowTextLengthW(edit) as usize;
        let mut buf = vec![0u16; len + 1];
        GetWindowTextW(edit, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..len]).trim().to_string()
    } else {
        String::new()
    };
    DestroyWindow(edit);
    SetFocus(hwnd);

    let Some((_ci, _ri, dir, old_name, is_dir)) = target else { return };
    if !commit || typed.is_empty() {
        return;
    }
    if ui::has_invalid_name_chars(&typed) {
        warn(main, t!("ファイル名に使えない文字が含まれています。", "A file name can't contain \\ / : * ? \" < > |", ja: "ファイル名に次の文字を含めることはできません:\n\\ / : * ? \" < > |"));
        return;
    }
    // Preserve hidden .lnk / .url / .pif extension if the user edited the stem
    let new_name = restore_hidden_ext(&old_name, &typed, is_dir);
    if new_name == old_name {
        return;
    }
    let from = crate::exact::row_path(&dir, &old_name);
    let to = crate::exact::row_path(&dir, &new_name);
    match fs::rename(&from, &to) {
        Ok(()) => {
            record(UndoAction::Renames(vec![(from, to.clone())]));
            reload_then(main, move || { select_paths(&[to]); });
        }
        Err(e) => warn(main, &format!("{e}")),
    }
}

fn restore_hidden_ext(old_name: &str, typed: &str, is_dir: bool) -> String {
    if is_dir {
        return typed.to_string();
    }
    let old_lower = old_name.to_ascii_lowercase();
    for ext in [".lnk", ".url", ".pif"] {
        if old_lower.ends_with(ext) && !typed.to_ascii_lowercase().ends_with(ext) {
            return format!("{typed}{ext}");
        }
    }
    typed.to_string()
}

unsafe extern "system" fn rename_edit_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_KEYDOWN => {
            if wp == 0x0D {
                finish_inline_rename(true);
                return 0;
            }
            if wp == 0x1B {
                finish_inline_rename(false);
                return 0;
            }
        }
        WM_KILLFOCUS => {
            finish_inline_rename(true);
            return 0;
        }
        _ => {}
    }
    let old = RENAME_OLD_PROC.get();
    if old != 0 {
        CallWindowProcW(Some(std::mem::transmute::<isize, unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>(old)), h, m, wp, lp)
    } else {
        DefWindowProcW(h, m, wp, lp)
    }
}

// ---------- OLE drop targeting ----------

pub(super) fn drop_target_at(pt: POINT, dragged: &[PathBuf]) -> Option<crate::sh::DropAt> {
    let (hwnd, res) = CS.with_borrow_mut(|s| {
        if !s.visible || s.hwnd.is_null() {
            return (ptr::null_mut(), None);
        }
        let mut cr: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(s.hwnd, &mut cr); }
        let hit = hit_test(s, pt.x, pt.y, cr.right, cr.bottom);
        let (lit, target) = match hit {
            Hit::Row(ci, ri) | Hit::RowMark(ci, ri) => {
                let col = &s.cols[ci];
                let r = &col.rows[ri];
                let row_path = crate::exact::row_path(&col.dir, &r.name);
                if r.dir && !dragged.iter().any(|p| p == &row_path) && zipx::split_zip(&row_path).is_none() {
                    (Some(DropLit::Row(ci, ri)), Some(crate::sh::DropAt::Folder(row_path)))
                } else if !r.dir && sh::takes_files(Path::new(&r.name)) && !dragged.iter().any(|p| p == &row_path) {
                    (Some(DropLit::Row(ci, ri)), Some(crate::sh::DropAt::File(row_path)))
                } else if zipx::split_zip(&col.dir).is_none() && !no_folder(&col.dir) {
                    (Some(DropLit::Col(ci)), Some(crate::sh::DropAt::Folder(col.dir.clone())))
                } else {
                    (None, None)
                }
            }
            Hit::ColEmpty(ci) | Hit::ColHeader(ci) | Hit::ColSortChip(ci) => {
                let dir = s.cols[ci].dir.clone();
                if zipx::split_zip(&dir).is_none() && !no_folder(&dir) {
                    (Some(DropLit::Col(ci)), Some(crate::sh::DropAt::Folder(dir)))
                } else {
                    (None, None)
                }
            }
            _ => (None, None),
        };
        let changed = s.drop_lit != lit;
        s.drop_lit = lit;
        (if changed { s.hwnd } else { ptr::null_mut() }, target)
    });
    if !hwnd.is_null() {
        unsafe { InvalidateRect(hwnd, ptr::null(), 0); }
    }
    res
}

// ---------- wheel handling ----------

pub(super) fn handle_wheel(msg: &MSG) -> bool {
    let hwnd = CS.with_borrow(|s| if s.visible { s.hwnd } else { ptr::null_mut() });
    if hwnd.is_null() {
        return false;
    }
    let pt = POINT { x: (msg.lParam & 0xFFFF) as i16 as i32, y: ((msg.lParam >> 16) & 0xFFFF) as i16 as i32 };
    let mut wr: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetWindowRect(hwnd, &mut wr); }
    if pt.x < wr.left || pt.x >= wr.right || pt.y < wr.top || pt.y >= wr.bottom {
        return false;
    }
    let delta = ((msg.wParam >> 16) & 0xFFFF) as i16 as i32;
    let shift = unsafe { GetKeyState(VK_SHIFT as i32) < 0 };
    let ctrl = unsafe { GetKeyState(VK_CONTROL as i32) < 0 };
    if ctrl {
        return false; // let Explorer's Ctrl+wheel zoom work
    }
    let mut cp = pt;
    unsafe { ScreenToClient(hwnd, &mut cp); }
    let horiz = msg.message == WM_MOUSEHWHEEL || shift;
    let h_delta = if msg.message == WM_MOUSEHWHEEL { -delta } else { delta };
    scroll_at(hwnd, cp.x, if horiz { h_delta } else { delta }, horiz);
    true
}

fn scroll_at(hwnd: HWND, client_x: i32, delta: i32, horiz: bool) {
    let changed = CS.with_borrow_mut(|s| {
        let mut cr: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(hwnd, &mut cr); }
        if horiz {
            let step = ui::sc(64);
            let dir = if delta == 0 { 0 } else { -(delta * step) / 120 };
            let total = total_content_w(s);
            let next = clamp_scroll_x(s.scroll_x + dir, total, cr.right);
            let ch = next != s.scroll_x;
            s.scroll_x = next;
            ch
        } else {
            let mut cx = -s.scroll_x;
            let view_h = rows_view_h(hwnd);
            let rh = row_h_px();
            for col in &mut s.cols {
                let w = col_w_px(col);
                let l = cx;
                let r = cx + w;
                cx = r;
                if client_x >= l && client_x < r {
                    let by = -(delta * rh * WHEEL_LINES) / 120;
                    let next = clamp_scroll_y(col.scroll_y + by, col.rows.len(), rh, view_h);
                    let ch = next != col.scroll_y;
                    col.scroll_y = next;
                    return ch;
                }
            }
            false
        }
    });
    if changed {
        unsafe { InvalidateRect(hwnd, ptr::null(), 0); }
    }
}

// ---------- window proc ----------

unsafe fn should_defer_col_mouse_activate(h: HWND, lp: LPARAM, pt: POINT) -> bool {
    let ht_code = (lp & 0xFFFF) as u16;
    let mouse_msg = ((lp >> 16) & 0xFFFF) as u32;
    let inactive = ui::is_inactive_window(h);
    if !ui::should_defer_mouse_activate(desk(), inactive, ht_code, mouse_msg, true, false) {
        return false;
    }
    CS.with_borrow(|s| {
        if !s.rename_edit.is_null() {
            return false;
        }
        let mut cr: RECT = std::mem::zeroed();
        GetClientRect(h, &mut cr);
        match hit_test(s, pt.x, pt.y, cr.right, cr.bottom) {
            Hit::Row(ci, ri) => s
                .cols
                .get(ci)
                .and_then(|c| c.rows.get(ri))
                .is_some_and(|r| !r.hdr && !is_special_row(&r.name)),
            _ => false,
        }
    })
}

unsafe extern "system" fn col_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_MOUSEACTIVATE => {
            let mut pt: POINT = std::mem::zeroed();
            if GetCursorPos(&mut pt) != 0 {
                ScreenToClient(h, &mut pt);
                if should_defer_col_mouse_activate(h, lp, pt) {
                    return MA_NOACTIVATE as isize;
                }
            }
            DefWindowProcW(h, m, wp, lp)
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint::paint(h);
            0
        }
        WM_SETFOCUS | WM_KILLFOCUS => {
            InvalidateRect(h, ptr::null(), 0);
            0
        }
        WM_SIZE => {
            CS.with_borrow_mut(|s| {
                let cw = (lp & 0xFFFF) as i32;
                let ch = ((lp >> 16) & 0xFFFF) as i32;
                let total = total_content_w(s);
                s.scroll_x = clamp_scroll_x(s.scroll_x, total, cw);
                let content_h = if paint::hscroll_needed(s, cw) { (ch - ui::sc(HSCROLL_H_DIP)).max(0) } else { ch };
                let view_h = (content_h - hdr_h_px()).max(0);
                let rh = row_h_px();
                for col in &mut s.cols {
                    col.scroll_y = clamp_scroll_y(col.scroll_y, col.rows.len(), rh, view_h);
                }
            });
            InvalidateRect(h, ptr::null(), 0);
            0
        }
        WM_SETCURSOR => {
            let (over_div, over_mark) = CS.with_borrow(|s| {
                let d = s.hover_divider.is_some()
                    || s.hover_preview_divider
                    || matches!(s.drag, Some(DragKind::Divider(_, _, _) | DragKind::PreviewDivider(_, _)));
                let m = s.hover_mark.is_some() && s.drag.is_none();
                (d, m)
            });
            if over_div {
                SetCursor(LoadCursorW(ptr::null_mut(), IDC_SIZEWE));
                return 1;
            }
            if over_mark {
                SetCursor(LoadCursorW(ptr::null_mut(), IDC_HAND));
                return 1;
            }
            DefWindowProcW(h, m, wp, lp)
        }
        WM_MOUSEMOVE => {
            let x = (lp & 0xFFFF) as i16 as i32;
            let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
            let mut tme = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: h,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut tme);

            let drag = CS.with_borrow(|s| s.drag);
            if let Some(dk) = drag {
                match dk {
                    DragKind::Divider(ci, start_x, start_w) => {
                        let scale = ui::sc(100).max(50) as f32 / 100.0;
                        let delta_dip = ((x - start_x) as f32 / scale).round() as i32;
                        let next_w = (start_w + delta_dip).clamp(COL_MIN_W_DIP, COL_MAX_W_DIP);
                        CS.with_borrow_mut(|s| {
                            if let Some(col) = s.cols.get_mut(ci) {
                                col.width_dip = next_w;
                                let key = norm_key(&col.dir);
                                s.saved_widths.insert(key, next_w);
                            }
                            let cw = client_width(h);
                            let total = total_content_w(s);
                            s.scroll_x = clamp_scroll_x(s.scroll_x, total, cw);
                        });
                        InvalidateRect(h, ptr::null(), 0);
                    }
                    DragKind::PreviewDivider(start_x, start_w) => {
                        let scale = ui::sc(100).max(50) as f32 / 100.0;
                        let delta_dip = ((x - start_x) as f32 / scale).round() as i32;
                        let next_w = (start_w + delta_dip).clamp(PREVIEW_MIN_W_DIP, PREVIEW_MAX_W_DIP);
                        CS.with_borrow_mut(|s| {
                            s.preview_w_dip = next_w;
                            let cw = client_width(h);
                            let total = total_content_w(s);
                            s.scroll_x = clamp_scroll_x(s.scroll_x, total, cw);
                        });
                        InvalidateRect(h, ptr::null(), 0);
                    }
                    DragKind::HScroll(start_x, start_scroll) => {
                        CS.with_borrow_mut(|s| {
                            let cw = client_width(h);
                            let total = total_content_w(s);
                            let max_scroll = (total - cw).max(1);
                            let pad = ui::sc(3);
                            let track_w = (cw - 2 * pad).max(1);
                            let thumb_w = ((cw as i64 * track_w as i64) / total.max(1) as i64)
                                .clamp(ui::sc(36) as i64, track_w as i64) as i32;
                            let denom = (track_w - thumb_w).max(1);
                            let delta = (((x - start_x) as i64 * max_scroll as i64) / denom as i64) as i32;
                            s.scroll_x = clamp_scroll_x(start_scroll + delta, total, cw);
                        });
                        InvalidateRect(h, ptr::null(), 0);
                    }
                    DragKind::VScroll(ci, start_y, start_scroll) => {
                        CS.with_borrow_mut(|s| {
                            let ch = rows_view_h(h);
                            let rh = row_h_px();
                            if let Some(col) = s.cols.get_mut(ci) {
                                let content_h = col.rows.len() as i32 * rh + ui::sc(8);
                                let max_scroll = (content_h - ch).max(1);
                                let pad = ui::sc(3);
                                let track_h = (ch - 2 * pad).max(1);
                                let thumb_h = ((ch as i64 * track_h as i64) / content_h.max(1) as i64)
                                    .clamp(ui::sc(26) as i64, track_h as i64) as i32;
                                let denom = (track_h - thumb_h).max(1);
                                let delta = (((y - start_y) as i64 * max_scroll as i64) / denom as i64) as i32;
                                col.scroll_y = clamp_scroll_y(start_scroll + delta, col.rows.len(), rh, ch);
                            }
                        });
                        InvalidateRect(h, ptr::null(), 0);
                    }
                    DragKind::RowDrag { ci, ri, start_x, start_y, .. } => {
                        if wp & 0x0001 /* MK_LBUTTON */ == 0 {
                            CS.with_borrow_mut(|s| s.drag = None);
                            if GetCapture() == h { ReleaseCapture(); }
                            return 0;
                        }
                        let (cx, cy) = ui::left_drag_threshold();
                        if ui::left_drag_exceeded(POINT { x: start_x, y: start_y }, POINT { x, y }, cx, cy) {
                            CS.with_borrow_mut(|s| s.drag = None);
                            ReleaseCapture();
                            let drag_info = CS.with_borrow(|s| {
                                let col = s.cols.get(ci)?;
                                let paths = if col.selected.contains(&ri) {
                                    col.selected_paths()
                                } else {
                                    col.rows.get(ri).map(|r| vec![crate::exact::row_path(&col.dir, &r.name)]).unwrap_or_default()
                                };
                                (!paths.is_empty()).then_some((s.main, paths))
                            });
                            if let Some((main, paths)) = drag_info {
                                let _ = sh::drag(main as *mut _, h as *mut _, &paths);
                            }
                        }
                    }
                }
                return 0;
            }

            let changed = CS.with_borrow_mut(|s| {
                let mut cr: RECT = std::mem::zeroed();
                GetClientRect(h, &mut cr);
                let (new_hover, new_mark, new_sort, new_div, new_pdiv) = match hit_test(s, x, y, cr.right, cr.bottom) {
                    Hit::Divider(ci) => (None, None, None, Some(ci), false),
                    Hit::PreviewDivider => (None, None, None, None, true),
                    Hit::ColSortChip(ci) => (None, None, Some(ci), None, false),
                    Hit::RowMark(ci, ri) => (Some((ci, ri)), Some((ci, ri)), None, None, false),
                    Hit::Row(ci, ri) => (Some((ci, ri)), None, None, None, false),
                    _ => (None, None, None, None, false),
                };
                let ch = s.hover != new_hover
                    || s.hover_mark != new_mark
                    || s.hover_sort != new_sort
                    || s.hover_divider != new_div
                    || s.hover_preview_divider != new_pdiv;
                s.hover = new_hover;
                s.hover_mark = new_mark;
                s.hover_sort = new_sort;
                s.hover_divider = new_div;
                s.hover_preview_divider = new_pdiv;
                ch
            });
            if changed {
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        WM_MOUSELEAVE => {
            let changed = CS.with_borrow_mut(|s| {
                let ch = s.hover.is_some()
                    || s.hover_mark.is_some()
                    || s.hover_sort.is_some()
                    || s.hover_divider.is_some()
                    || s.hover_preview_divider;
                s.hover = None;
                s.hover_mark = None;
                s.hover_sort = None;
                s.hover_divider = None;
                s.hover_preview_divider = false;
                ch
            });
            if changed {
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        WM_LBUTTONDOWN => {
            let x = (lp & 0xFFFF) as i16 as i32;
            let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
            let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
            let shift = GetKeyState(VK_SHIFT as i32) < 0;
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(h, &mut cr);
            let hit = CS.with_borrow(|s| hit_test(s, x, y, cr.right, cr.bottom));
            let inactive = ui::is_inactive_window(h);
            let defer_focus = inactive
                && matches!(hit, Hit::Row(ci, ri) if CS.with_borrow(|s| {
                    s.cols.get(ci).and_then(|c| c.rows.get(ri)).is_some_and(|r| !r.hdr && !is_special_row(&r.name))
                }));
            if !defer_focus {
                SetFocus(h);
            }
            match hit {
                Hit::Divider(ci) => {
                    let start_w = CS.with_borrow(|s| s.cols[ci].width_dip);
                    CS.with_borrow_mut(|s| s.drag = Some(DragKind::Divider(ci, x, start_w)));
                    SetCapture(h);
                }
                Hit::PreviewDivider => {
                    let start_w = CS.with_borrow(|s| s.preview_w_dip);
                    CS.with_borrow_mut(|s| s.drag = Some(DragKind::PreviewDivider(x, start_w)));
                    SetCapture(h);
                }
                Hit::HScrollThumb => {
                    let sx = CS.with_borrow(|s| s.scroll_x);
                    CS.with_borrow_mut(|s| s.drag = Some(DragKind::HScroll(x, sx)));
                    SetCapture(h);
                }
                Hit::HScrollTrack(tx) => {
                    CS.with_borrow_mut(|s| {
                        let total = total_content_w(s);
                        if let Some(thumb) = paint::hscroll_thumb_rect(s, cr.right, cr.bottom) {
                            let step = (cr.right * 3 / 4).max(ui::sc(120));
                            let next = if tx < thumb.left { s.scroll_x - step } else { s.scroll_x + step };
                            s.scroll_x = clamp_scroll_x(next, total, cr.right);
                        }
                    });
                    InvalidateRect(h, ptr::null(), 0);
                }
                Hit::VScrollThumb(ci) => {
                    let sy = CS.with_borrow(|s| s.cols[ci].scroll_y);
                    CS.with_borrow_mut(|s| s.drag = Some(DragKind::VScroll(ci, y, sy)));
                    SetCapture(h);
                }
                Hit::ColSortChip(ci) => {
                    let mut pt = CS.with_borrow(|s| {
                        let col_l = col_left_unscrolled(s, ci) - s.scroll_x;
                        let col_r = col_l + col_w_px(&s.cols[ci]);
                        let hdr_h = hdr_h_px();
                        let chip = paint::sort_chip_rect(col_l, col_r, hdr_h);
                        POINT { x: chip.left, y: hdr_h }
                    });
                    ClientToScreen(h, &mut pt);
                    open_column_sort_menu(ci, pt);
                }
                Hit::ColHeader(ci) => {
                    focus_column_keep(ci);
                }
                Hit::RowMark(ci, ri) => {
                    toggle_column_row_mark(h, ci, ri);
                }
                Hit::Row(ci, ri) => {
                    // Keep multi-selection intact while dragging out; also keep Ctrl+selected intact for Ctrl+drag copy.
                    let (already_multi, ctrl_already) = CS.with_borrow(|s| {
                        let same = s.active_col == ci && s.cols.get(ci).is_some_and(|c| c.selected.contains(&ri));
                        let multi = !ctrl && !shift && same && s.cols[ci].selected.len() > 1;
                        let ctrl_keep = ctrl && !shift && same;
                        (multi, ctrl_keep)
                    });
                    if !already_multi && !ctrl_already {
                        select_item(ci, ri, ctrl, shift);
                    }
                    CS.with_borrow_mut(|s| {
                        s.drag = Some(DragKind::RowDrag {
                            ci,
                            ri,
                            start_x: x,
                            start_y: y,
                            activate_on_up: defer_focus,
                            toggle_ctrl_on_up: ctrl_already,
                        });
                    });
                    SetCapture(h);
                }
                Hit::ColEmpty(ci) => {
                    // Never jump back or collapse child/preview columns when clicking blank space below items;
                    // only clear multi-selection inside the active column when no child column is open.
                    let cleared = CS.with_borrow_mut(|s| {
                        if s.active_col == ci && s.cols.get(ci).is_some_and(|c| c.selected.len() > 1) {
                            let col = &mut s.cols[ci];
                            col.selected.clear();
                            col.focus_row = None;
                            col.anchor = None;
                            true
                        } else {
                            false
                        }
                    });
                    if cleared {
                        sync_browser_to_active_col(false);
                        InvalidateRect(h, ptr::null(), 0);
                    }
                }
                _ => {}
            }
            0
        }
        WM_LBUTTONUP => {
            let drag = CS.with_borrow_mut(|s| s.drag.take());
            if drag.is_some() {
                if GetCapture() == h { ReleaseCapture(); }
                if let Some(DragKind::RowDrag { ci, ri, activate_on_up, toggle_ctrl_on_up, .. }) = drag {
                    let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
                    let shift = GetKeyState(VK_SHIFT as i32) < 0;
                    if toggle_ctrl_on_up {
                        select_item(ci, ri, true, false);
                    } else if !ctrl && !shift {
                        let still_multi = CS.with_borrow(|s| s.active_col == ci && s.cols.get(ci).is_some_and(|c| c.selected.len() > 1));
                        if still_multi {
                            select_item(ci, ri, false, false);
                        }
                    }
                    if activate_on_up {
                        ui::activate_and_focus(h);
                    }
                }
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        WM_LBUTTONDBLCLK => {
            SetFocus(h);
            let x = (lp & 0xFFFF) as i16 as i32;
            let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(h, &mut cr);
            let hit = CS.with_borrow(|s| hit_test(s, x, y, cr.right, cr.bottom));
            match hit {
                Hit::Divider(ci) => autofit_column(ci),
                Hit::RowMark(ci, ri) => toggle_column_row_mark(h, ci, ri),
                Hit::Row(ci, ri) => {
                    select_item(ci, ri, false, false);
                    activate_primary();
                }
                Hit::Preview => activate_primary(),
                _ => {}
            }
            0
        }
        WM_MBUTTONUP => {
            let x = (lp & 0xFFFF) as i16 as i32;
            let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(h, &mut cr);
            let hit = CS.with_borrow(|s| hit_test(s, x, y, cr.right, cr.bottom));
            if let Hit::Row(ci, ri) | Hit::RowMark(ci, ri) = hit {
                let candidate = CS.with_borrow(|s| {
                    let col = s.cols.get(ci)?;
                    let r = col.rows.get(ri)?;
                    let path = crate::exact::row_path(&col.dir, &r.name);
                    Some((s.main, path, r.dir))
                });
                if let Some((main, path, is_dir)) = candidate {
                    if is_dir {
                        tab_open(path);
                    } else if is_lnk(&path) && !main.is_null() {
                        let hw = main as isize;
                        let _ = std::thread::Builder::new().name("col-lnk-tab".into()).spawn(move || {
                            let _com = actions::ComGuard::init_sta();
                            if let Some(d) = link_target(&path).filter(|t| t.is_dir()) {
                                let _ = wm::ROWS.post(hw, listing::Answer::OpenBgTab(d));
                            }
                        });
                    }
                }
            }
            0
        }
        WM_RBUTTONUP => {
            SetFocus(h);
            let x = (lp & 0xFFFF) as i16 as i32;
            let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(h, &mut cr);
            let mut screen_pt = POINT { x, y };
            ClientToScreen(h, &mut screen_pt);
            let hit = CS.with_borrow(|s| hit_test(s, x, y, cr.right, cr.bottom));
            match hit {
                Hit::ColSortChip(ci) => {
                    let info = CS.with_borrow(|s| s.cols.get(ci).map(|c| (s.main, c.sort)));
                    if let Some((main, (col_idx, asc))) = info {
                        let next_asc = !asc;
                        folders::set_col_asc(col_idx, next_asc);
                        sort_column_at(main, ci, col_idx, next_asc);
                    }
                }
                Hit::ColHeader(ci) => {
                    open_column_sort_menu(ci, screen_pt);
                }
                Hit::Row(ci, ri) | Hit::RowMark(ci, ri) => {
                    let keep_sel = CS.with_borrow(|s| {
                        s.active_col == ci && s.cols.get(ci).is_some_and(|c| c.selected.contains(&ri))
                    });
                    if !keep_sel {
                        select_item(ci, ri, false, false);
                    }
                    let info = CS.with_borrow(|s| {
                        let col = s.cols.get(s.active_col)?;
                        Some((s.main, col.dir.clone(), col.selected_paths()))
                    });
                    if let Some((main, dir, paths)) = info {
                        if !paths.is_empty() {
                            item_menu(main, &dir, &paths, Some(screen_pt));
                        }
                    }
                }
                Hit::ColEmpty(ci) => {
                    focus_column_keep(ci);
                    let main = CS.with_borrow(|s| s.main);
                    if !main.is_null() {
                        bg_menu(main, Some(screen_pt));
                    }
                }
                _ => {}
            }
            0
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = ((wp >> 16) & 0xFFFF) as i16 as i32;
            let shift = GetKeyState(VK_SHIFT as i32) < 0;
            let mut cp = POINT { x: (lp & 0xFFFF) as i16 as i32, y: ((lp >> 16) & 0xFFFF) as i16 as i32 };
            ScreenToClient(h, &mut cp);
            let horiz = m == WM_MOUSEHWHEEL || shift;
            let eff = if m == WM_MOUSEHWHEEL { -delta } else { delta };
            scroll_at(h, cp.x, eff, horiz);
            0
        }
        WM_KEYDOWN => {
            let shift = GetKeyState(VK_SHIFT as i32) < 0;
            let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
            let alt = GetKeyState(VK_MENU as i32) < 0;
            if !ctrl && !alt {
                match wp as u32 {
                    0x26 /* VK_UP */ => { step_vertical(-1, shift, None); return 0; }
                    0x28 /* VK_DOWN */ => { step_vertical(1, shift, None); return 0; }
                    0x21 /* VK_PRIOR */ => {
                        let page = (rows_view_h(h) / row_h_px().max(1)).max(1);
                        step_vertical(-page, shift, None);
                        return 0;
                    }
                    0x22 /* VK_NEXT */ => {
                        let page = (rows_view_h(h) / row_h_px().max(1)).max(1);
                        step_vertical(page, shift, None);
                        return 0;
                    }
                    0x24 /* VK_HOME */ => { step_vertical(0, shift, Some(true)); return 0; }
                    0x23 /* VK_END */ => { step_vertical(0, shift, Some(false)); return 0; }
                    0x27 /* VK_RIGHT */ if !shift => { step_right(); return 0; }
                    0x25 /* VK_LEFT */ if !shift => { step_left(); return 0; }
                    0x0D /* VK_RETURN */ if !shift => { activate_primary(); return 0; }
                    _ => {}
                }
            }
            DefWindowProcW(h, m, wp, lp)
        }
        WM_CHAR => {
            let ch = char::from_u32(wp as u32);
            if let Some(c) = ch.filter(|c| !c.is_control() && (*c != ' ' || CS.with_borrow(|s| s.type_at.is_some_and(|t| t.elapsed().as_millis() < 1000)))) {
                let target = CS.with_borrow_mut(|s| {
                    let now = std::time::Instant::now();
                    if s.type_at.is_none_or(|t| now.duration_since(t).as_millis() >= 1000) {
                        s.type_buf.clear();
                    }
                    s.type_at = Some(now);
                    handlers::note_typed();
                    s.type_buf.push(c);
                    let q = s.type_buf.to_lowercase();
                    let ci = s.active_col;
                    let col = s.cols.get(ci)?;
                    let pos = col.rows.iter().position(|r| shown_name(&r.name, r.dir).to_lowercase().starts_with(&q))?;
                    Some((ci, pos))
                });
                if let Some((ci, pos)) = target {
                    select_item(ci, pos, false, false);
                }
                return 0;
            }
            0
        }
        WM_COL_DIR => {
            let answers: Vec<DirAnswer> = dir_inbox().lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default();
            let mut dirty = false;
            CS.with_borrow_mut(|s| {
                let view_h = rows_view_h(h);
                let rh = row_h_px();
                for ans in answers {
                    let key = norm_key(&ans.dir);
                    if let Ok(ref rows) = ans.rows {
                        if s.dir_cache.len() >= DIR_CACHE_MAX {
                            s.dir_cache.clear();
                        }
                        s.dir_cache.insert(key.clone(), (ans.sort, rows.clone()));
                    }
                    for col in &mut s.cols {
                        if norm_key(&col.dir) == key {
                            col.loading = false;
                            match &ans.rows {
                                Ok(rows) => {
                                    let mut rvec = rows.clone();
                                    if col.sort != ans.sort {
                                        listing::sort_rows_in(&mut rvec, Some(&col.dir), col.sort.0, col.sort.1, None);
                                        s.dir_cache.insert(key.clone(), (col.sort, rvec.clone()));
                                    }
                                    col.rows = rvec;
                                    col.error = None;
                                    if let Some(ref tn) = col.trail_name {
                                        if let Some(pos) = col.rows.iter().position(|r| r.name.eq_ignore_ascii_case(tn)) {
                                            col.selected = vec![pos];
                                            col.focus_row = Some(pos);
                                            col.anchor = Some(pos);
                                            col.scroll_y = ensure_row_visible(col.scroll_y, pos, col.rows.len(), rh, view_h);
                                        }
                                    }
                                }
                                Err(e) => {
                                    col.rows.clear();
                                    col.error = Some(e.clone());
                                }
                            }
                            dirty = true;
                        }
                    }
                }
            });
            if dirty {
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        WM_COL_PREVIEW => {
            let ans = preview_done().lock().ok().and_then(|mut s| s.take());
            if let Some(ans) = ans {
                let updated = CS.with_borrow_mut(|s| {
                    if let Some(ref mut p) = s.preview {
                        if p.path == ans.path && ans.epoch == PREVIEW_GEN.load(AOrd::Relaxed) {
                            if p.bmp != 0 {
                                DeleteObject(p.bmp as HGDIOBJ);
                            }
                            p.bmp = ans.bmp;
                            p.dims = ans.dims;
                            p.loading = false;
                            return true;
                        }
                    }
                    if ans.bmp != 0 {
                        DeleteObject(ans.bmp as HGDIOBJ);
                    }
                    false
                });
                if updated {
                    InvalidateRect(h, ptr::null(), 0);
                }
            }
            0
        }
        WM_COL_ICON => {
            let answers: Vec<IconAnswer> = icon_inbox().lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default();
            if !answers.is_empty() {
                PATH_ICONS.with_borrow_mut(|m| {
                    for a in answers {
                        m.insert(a.key, a.icon);
                    }
                });
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            let had = CS.with_borrow_mut(|s| s.drag.take().is_some());
            if had && m == WM_CANCELMODE && GetCapture() == h {
                ReleaseCapture();
            }
            0
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}
