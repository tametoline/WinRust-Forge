use crate::{
    APP, App, GEN, SCALE_GEN, TIMER_HQ, TIMER_PLACE, TIMER_TOAST, WM_IMG, WM_SCALED,
    anim, apply_loaded, cache, canvas_rect,
    chrome::{self, ChromeState, QUICK_ASPECTS, UiId},
    decode, drag,
    edit::{self, EditTab, MarkupTool},
    frame, full, go, menu, open, prefetch, set_zoom_centered, title, view, wide, zoom_by,
};
use crate::render::{cancel_hq, paint, spawn_hq_scale, wanted_scale, wheel_zoom_factor};
use std::{path::{Path, PathBuf}, ptr::{null, null_mut}, sync::{Arc, atomic::Ordering::Relaxed}};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{
        HiDpi::GetDpiForSystem,
        Input::KeyboardAndMouse::*,
        Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP},
        WindowsAndMessaging::*,
    },
};

const WM_MOUSELEAVE: u32 = 0x02A3;

/// Syncs `a.img` with `ed.working` after any geometric transform or Undo/Redo in Edit mode.
fn sync_edit_working(hwnd: HWND) {
    cancel_hq(hwnd);
    APP.with_borrow_mut(|a| {
        if let Some(ed) = a.edit.as_ref() {
            a.img = Some(Arc::clone(&ed.working));
            a.img_gen = a.img_gen.wrapping_add(1);
            a.small.clear();
            a.immediate_hq = true;
            a.zoom = None;
            a.off = (0.0, 0.0);
        }
    });
    unsafe { InvalidateRect(hwnd, null(), 0) };
    title(hwnd);
}

/// Does what a key, menu item, or toolbar button asks for.
pub(crate) fn run(hwnd: HWND, act: KeyAction) {
    match act {
        KeyAction::Close => {
            if APP.with_borrow(|a| a.edit.is_some()) {
                menu::exit_edit(hwnd, true);
            } else if full::on() {
                run(hwnd, KeyAction::FullScreen);
            } else {
                unsafe { DestroyWindow(hwnd); }
            }
        }
        KeyAction::FullScreen => {
            full::toggle(hwnd);
            run(hwnd, KeyAction::Fit);
        }
        KeyAction::Next => {
            if APP.with_borrow(|a| a.edit.is_none()) {
                go(hwnd, |i, n| (i + 1).min(n.saturating_sub(1)));
            }
        }
        KeyAction::Prev => {
            if APP.with_borrow(|a| a.edit.is_none()) {
                go(hwnd, |i, _| i.saturating_sub(1));
            }
        }
        KeyAction::First => {
            if APP.with_borrow(|a| a.edit.is_none()) {
                go(hwnd, |_, _| 0);
            }
        }
        KeyAction::Last => {
            if APP.with_borrow(|a| a.edit.is_none()) {
                go(hwnd, |_, n| n.saturating_sub(1));
            }
        }
        KeyAction::Delete => {
            if APP.with_borrow(|a| a.edit.is_none()) {
                menu::delete_current(hwnd);
            }
        }
        KeyAction::Copy => menu::copy(hwnd),
        KeyAction::CopyPath => menu::copy_path(hwnd),
        KeyAction::SaveAs => { menu::save_as_copy(hwnd); }
        KeyAction::SaveOverwrite => menu::save_overwrite(hwnd),
        KeyAction::Resize => menu::resize_current(hwnd),
        KeyAction::ToggleEdit => menu::toggle_edit(hwnd),
        KeyAction::ToggleInfo => {
            APP.with_borrow_mut(|a| {
                a.info_open = !a.info_open;
                a.small.clear();
                a.immediate_hq = true;
            });
            cancel_hq(hwnd);
            unsafe { InvalidateRect(hwnd, null(), 0) };
        }
        KeyAction::EditUndo => {
            let changed = APP.with_borrow_mut(|a| a.edit.as_mut().is_some_and(|e| e.undo()));
            if changed {
                sync_edit_working(hwnd);
            }
        }
        KeyAction::EditRedo => {
            let changed = APP.with_borrow_mut(|a| a.edit.as_mut().is_some_and(|e| e.redo()));
            if changed {
                sync_edit_working(hwnd);
            }
        }
        KeyAction::EditReset => {
            let had = APP.with_borrow_mut(|a| {
                if let Some(e) = a.edit.as_mut() && e.is_dirty() {
                    e.reset_all();
                    true
                } else {
                    false
                }
            });
            if had {
                sync_edit_working(hwnd);
            }
        }
        KeyAction::Print => crate::print::print(hwnd),
        KeyAction::Reveal | KeyAction::Background => menu::file(hwnd, act),
        KeyAction::Zoom(closer) => {
            let vp = canvas_rect(hwnd);
            let center = ((vp.left + vp.right) as f64 * 0.5, (vp.top + vp.bottom) as f64 * 0.5);
            zoom_by(hwnd, center, wheel_zoom_factor(if closer { 120 } else { -120 }));
        }
        KeyAction::ActualSize | KeyAction::Fit => {
            let one = act == KeyAction::ActualSize;
            cancel_hq(hwnd);
            APP.with_borrow_mut(|a| {
                a.immediate_hq = !one;
                (a.zoom, a.off) = (if one { Some(1.0) } else { None }, (0.0, 0.0));
            });
            unsafe { InvalidateRect(hwnd, null(), 0) };
            title(hwnd);
        }
        KeyAction::Rotate(cw) => {
            if APP.with_borrow(|a| a.edit.is_some()) {
                APP.with_borrow_mut(|a| if let Some(ed) = a.edit.as_mut() { ed.rotate90(cw); });
                sync_edit_working(hwnd);
                return;
            }
            cancel_hq(hwnd);
            APP.with_borrow_mut(|a| {
                if let Some(i) = a.img.as_ref() {
                    a.img = Some(Arc::new(decode::turned(i, cw)));
                    a.turns = (a.turns + if cw { 1 } else { 3 }) % 4;
                    a.img_gen = a.img_gen.wrapping_add(1);
                    (a.zoom, a.off) = (None, (0.0, 0.0));
                    a.small.clear();
                    a.immediate_hq = true;
                }
            });
            unsafe { InvalidateRect(hwnd, null(), 0) };
            title(hwnd);
        }
    }
}

/// Converts client point `(x, y)` to normalized `(0..=1, 0..=1)` coordinates on the currently shown image.
fn client_to_image_norm(hwnd: HWND, pt: (i32, i32)) -> Option<(f64, f64)> {
    let vp = canvas_rect(hwnd);
    let (vw, vh) = ((vp.right - vp.left).max(1) as f64, (vp.bottom - vp.top).max(1) as f64);
    APP.with_borrow(|a| {
        let i = a.img.as_ref()?;
        let (z, lx, ly) = view(a, vw, vh)?;
        let img_x = vp.left as f64 + lx;
        let img_y = vp.top as f64 + ly;
        let u = (pt.0 as f64 - img_x) / (i.w as f64 * z);
        let v = (pt.1 as f64 - img_y) / (i.h as f64 * z);
        Some((u, v))
    })
}

/// True when the currently shown image overflows the canvas viewport and can be panned by dragging.
pub(crate) fn can_pan(a: &App, vp: RECT) -> bool {
    let Some(i) = a.img.as_ref() else { return false };
    let (vw, vh) = ((vp.right - vp.left).max(1) as f64, (vp.bottom - vp.top).max(1) as f64);
    let Some((z, _, _)) = view(a, vw, vh) else { return false };
    i.w as f64 * z > vw + 0.5 || i.h as f64 * z > vh + 0.5
}

/// Displayed image bounds in client coordinates, clipped to `vp`.
pub(crate) fn image_screen_rect(a: &App, vp: RECT) -> Option<RECT> {
    let i = a.img.as_ref()?;
    let (vw, vh) = ((vp.right - vp.left).max(1) as f64, (vp.bottom - vp.top).max(1) as f64);
    let (z, lx, ly) = view(a, vw, vh)?;
    let l = (vp.left as f64 + lx).floor() as i32;
    let t = (vp.top as f64 + ly).floor() as i32;
    let r = (vp.left as f64 + lx + i.w as f64 * z).ceil() as i32;
    let b = (vp.top as f64 + ly + i.h as f64 * z).ceil() as i32;
    let rect = RECT {
        left: l.max(vp.left),
        top: t.max(vp.top),
        right: r.min(vp.right),
        bottom: b.min(vp.bottom),
    };
    (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
}

fn point_in_rect(r: RECT, pt: (i32, i32)) -> bool {
    pt.0 >= r.left && pt.0 < r.right && pt.1 >= r.top && pt.1 < r.bottom
}

/// Returns the current Crop box in client screen coordinates when in Edit Crop tab.
fn crop_screen_rect(hwnd: HWND) -> Option<RECT> {
    let vp = canvas_rect(hwnd);
    let (vw, vh) = ((vp.right - vp.left).max(1) as f64, (vp.bottom - vp.top).max(1) as f64);
    APP.with_borrow(|a| {
        let ed = a.edit.as_ref().filter(|e| e.tab == EditTab::Crop)?;
        let (z, lx, ly) = view(a, vw, vh)?;
        let img_x = vp.left as f64 + lx;
        let img_y = vp.top as f64 + ly;
        let dw = ed.working.w as f64 * z;
        let dh = ed.working.h as f64 * z;
        Some(RECT {
            left: (img_x + ed.crop.l * dw).round() as i32,
            top: (img_y + ed.crop.t * dh).round() as i32,
            right: (img_x + ed.crop.r * dw).round() as i32,
            bottom: (img_y + ed.crop.b * dh).round() as i32,
        })
    })
}

/// Computes slider fraction `0.0..=1.0` from client X coordinate inside slider rect `r`.
fn slider_frac(r: RECT, x: i32, dpi: i32) -> f64 {
    let pad = chrome::sc(8, dpi);
    let x0 = (r.left + pad) as f64;
    let x1 = (r.right - pad).max(r.left + pad + 1) as f64;
    ((x as f64 - x0) / (x1 - x0)).clamp(0.0, 1.0)
}

/// Applies continuous slider movement for Zoom, Straighten, or Markup Size.
fn apply_slider_move(hwnd: HWND, id: UiId, x: i32) {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(hwnd, &mut rc) };
    let (rect_opt, dpi) = APP.with_borrow(|a| (chrome::item_rect(a, rc.right, rc.bottom, full::on(), id), a.dpi.max(96)));
    let Some(r) = rect_opt else { return };
    let frac = slider_frac(r, x, dpi);
    match id {
        UiId::ZoomSlider => {
            let vp = canvas_rect(hwnd);
            let fit = APP.with_borrow(|a| {
                a.img.as_ref().map_or(1.0, |i| {
                    ((vp.right - vp.left).max(1) as f64 / i.w as f64)
                        .min((vp.bottom - vp.top).max(1) as f64 / i.h as f64)
                        .min(1.0)
                })
            });
            set_zoom_centered(hwnd, chrome::slider_to_zoom(frac, fit));
        }
        UiId::CropStraighten => {
            let deg = (frac * 90.0 - 45.0) as f32;
            APP.with_borrow_mut(|a| {
                if let Some(ed) = a.edit.as_mut() {
                    if !ed.straighten_dragging {
                        ed.push_undo();
                        ed.straighten_dragging = true;
                    }
                    ed.set_straighten(deg);
                    a.img = Some(Arc::clone(&ed.working));
                    a.img_gen = a.img_gen.wrapping_add(1);
                    a.small.clear();
                    a.immediate_hq = false;
                }
            });
            cancel_hq(hwnd);
            unsafe { InvalidateRect(hwnd, null(), 0) };
        }
        UiId::MarkupSizeSlider => {
            let sz = 2.0 + (frac as f32) * 46.0;
            APP.with_borrow_mut(|a| {
                if let Some(ed) = a.edit.as_mut() {
                    ed.set_current_size(sz);
                }
            });
            unsafe { InvalidateRect(hwnd, null(), 0) };
        }
        _ => {}
    }
}

/// Executes a click on any chrome `UiId`.
fn exec_ui(hwnd: HWND, id: UiId) {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(hwnd, &mut rc) };
    let anchor = APP.with_borrow(|a| chrome::item_rect(a, rc.right, rc.bottom, full::on(), id)).unwrap_or(RECT { left: 0, top: 0, right: 0, bottom: 0 });
    match id {
        UiId::WinMin => unsafe { ShowWindow(hwnd, SW_MINIMIZE); },
        UiId::WinMax => unsafe { ShowWindow(hwnd, if IsZoomed(hwnd) != 0 { SW_RESTORE } else { SW_MAXIMIZE }); },
        UiId::WinClose => run(hwnd, KeyAction::Close),
        UiId::Edit => run(hwnd, KeyAction::ToggleEdit),
        UiId::RotateCw => run(hwnd, KeyAction::Rotate(true)),
        UiId::Delete => run(hwnd, KeyAction::Delete),
        UiId::Print => run(hwnd, KeyAction::Print),
        UiId::Copy => run(hwnd, KeyAction::Copy),
        UiId::MoreMenu => menu::open_more_menu(hwnd, anchor),
        UiId::OpenWith => menu::open_with_menu(hwnd, anchor),
        UiId::InfoToggle | UiId::InfoClose => run(hwnd, KeyAction::ToggleInfo),
        UiId::InfoCopyPath => run(hwnd, KeyAction::CopyPath),
        UiId::InfoReveal => run(hwnd, KeyAction::Reveal),
        UiId::FitToggle => {
            let zoomed = APP.with_borrow(|a| a.zoom.is_some());
            run(hwnd, if zoomed { KeyAction::Fit } else { KeyAction::ActualSize });
        }
        UiId::ZoomDrop => menu::open_zoom_menu(hwnd, anchor),
        UiId::ZoomOut => run(hwnd, KeyAction::Zoom(false)),
        UiId::ZoomIn => run(hwnd, KeyAction::Zoom(true)),
        UiId::Fullscreen => run(hwnd, KeyAction::FullScreen),
        UiId::EdgePrev => run(hwnd, KeyAction::Prev),
        UiId::EdgeNext => run(hwnd, KeyAction::Next),
        // Edit top bar
        UiId::EditUndo => run(hwnd, KeyAction::EditUndo),
        UiId::EditRedo => run(hwnd, KeyAction::EditRedo),
        UiId::EditReset => run(hwnd, KeyAction::EditReset),
        UiId::EditTabCrop => {
            APP.with_borrow_mut(|a| if let Some(ed) = a.edit.as_mut() { ed.tab = EditTab::Crop; });
            unsafe { InvalidateRect(hwnd, null(), 0) };
        }
        UiId::EditTabMarkup => {
            APP.with_borrow_mut(|a| if let Some(ed) = a.edit.as_mut() { ed.tab = EditTab::Markup; });
            unsafe { InvalidateRect(hwnd, null(), 0) };
        }
        UiId::EditCopy => menu::copy(hwnd),
        UiId::EditSaveOpts => menu::open_save_options_menu(hwnd, anchor),
        UiId::EditCancel => { menu::exit_edit(hwnd, true); }
        // Edit crop bottom bar
        UiId::CropRotCcw => run(hwnd, KeyAction::Rotate(false)),
        UiId::CropRotCw => run(hwnd, KeyAction::Rotate(true)),
        UiId::CropFlipH => {
            APP.with_borrow_mut(|a| if let Some(ed) = a.edit.as_mut() { ed.flip_horizontal(); });
            sync_edit_working(hwnd);
        }
        UiId::CropFlipV => {
            APP.with_borrow_mut(|a| if let Some(ed) = a.edit.as_mut() { ed.flip_vertical(); });
            sync_edit_working(hwnd);
        }
        UiId::CropAspectDrop => menu::open_aspect_menu(hwnd, anchor),
        UiId::CropAspectQuick(i) => {
            if let Some(&asp) = QUICK_ASPECTS.get(i) {
                APP.with_borrow_mut(|a| if let Some(ed) = a.edit.as_mut() { ed.set_aspect(asp); });
                unsafe { InvalidateRect(hwnd, null(), 0) };
            }
        }
        UiId::CropOrientation => {
            APP.with_borrow_mut(|a| if let Some(ed) = a.edit.as_mut() { ed.toggle_orientation(); });
            unsafe { InvalidateRect(hwnd, null(), 0) };
        }
        // Edit markup bottom bar
        UiId::MarkupPen => {
            APP.with_borrow_mut(|a| if let Some(ed) = a.edit.as_mut() { ed.tool = MarkupTool::Pen; });
            unsafe { InvalidateRect(hwnd, null(), 0) };
        }
        UiId::MarkupHighlighter => {
            APP.with_borrow_mut(|a| if let Some(ed) = a.edit.as_mut() { ed.tool = MarkupTool::Highlighter; });
            unsafe { InvalidateRect(hwnd, null(), 0) };
        }
        UiId::MarkupEraser => {
            APP.with_borrow_mut(|a| if let Some(ed) = a.edit.as_mut() { ed.tool = MarkupTool::Eraser; });
            unsafe { InvalidateRect(hwnd, null(), 0) };
        }
        UiId::MarkupColor(i) => {
            APP.with_borrow_mut(|a| {
                if let Some(ed) = a.edit.as_mut() {
                    ed.color_idx = i.min(edit::PALETTE.len() - 1);
                    if ed.tool == MarkupTool::Eraser {
                        ed.tool = MarkupTool::Pen;
                    }
                }
            });
            unsafe { InvalidateRect(hwnd, null(), 0) };
        }
        UiId::MarkupClear => {
            APP.with_borrow_mut(|a| if let Some(ed) = a.edit.as_mut() { ed.clear_markup(); });
            unsafe { InvalidateRect(hwnd, null(), 0) };
        }
        UiId::ZoomSlider | UiId::CropStraighten | UiId::MarkupSizeSlider => {}
    }
}

pub(crate) unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == winrust_common::style::msg() {
            frame::refresh(hwnd);
            winrust_common::icons::apply(hwnd, 1);
            return 0;
        }
        if let Some(r) = anim::message(hwnd, msg, lp) {
            return r;
        }
        match msg {
            WM_CREATE => {
                let dpi = GetDpiForSystem() as i32;
                let f = CreateFontW(-(18 * dpi / 96), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide(winrust_common::style::sans_face()).as_ptr());
                APP.with_borrow_mut(|a| (a.dpi, a.font) = (dpi, f as isize));
                DragAcceptFiles(hwnd, 1);
                0
            }
            WM_NCCALCSIZE if !full::on() => {
                let rc = if wp != 0 {
                    &mut (*(lp as *mut NCCALCSIZE_PARAMS)).rgrc[0]
                } else {
                    &mut *(lp as *mut RECT)
                };
                let (orig_top, orig_bottom) = (rc.top, rc.bottom);
                let res = DefWindowProcW(hwnd, msg, wp, lp);
                rc.top = if IsZoomed(hwnd) != 0 {
                    orig_top + (orig_bottom - rc.bottom).max(0)
                } else {
                    orig_top
                };
                res
            }
            WM_NCHITTEST if !full::on() => {
                let hit = DefWindowProcW(hwnd, msg, wp, lp);
                let (sx, sy) = ((lp & 0xFFFF) as i16 as i32, ((lp >> 16) & 0xFFFF) as i16 as i32);
                let mut wr: RECT = std::mem::zeroed();
                GetWindowRect(hwnd, &mut wr);
                let zoomed = IsZoomed(hwnd) != 0;
                let dpi = APP.with_borrow(|a| a.dpi.max(96));
                let edge = chrome::sc(5, dpi);
                let corner = chrome::sc(14, dpi);
                if hit != HTCLIENT as LRESULT {
                    if !zoomed && sy < wr.top + corner {
                        if hit == HTLEFT as LRESULT { return HTTOPLEFT as LRESULT; }
                        if hit == HTRIGHT as LRESULT { return HTTOPRIGHT as LRESULT; }
                    }
                    return hit;
                }
                let mut pt = POINT { x: sx, y: sy };
                ScreenToClient(hwnd, &mut pt);
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rc);
                if !zoomed {
                    let on_l = pt.x >= 0 && pt.x < edge;
                    let on_r = pt.x >= rc.right - edge && pt.x < rc.right;
                    let on_t = pt.y >= 0 && pt.y < edge;
                    let on_b = pt.y >= rc.bottom - edge && pt.y < rc.bottom;
                    if on_t {
                        return if pt.x < corner { HTTOPLEFT } else if pt.x >= rc.right - corner { HTTOPRIGHT } else { HTTOP } as LRESULT;
                    }
                    if on_b {
                        return if pt.x < corner { HTBOTTOMLEFT } else if pt.x >= rc.right - corner { HTBOTTOMRIGHT } else { HTBOTTOM } as LRESULT;
                    }
                    if on_l {
                        return if pt.y < corner { HTTOPLEFT } else if pt.y >= rc.bottom - corner { HTBOTTOMLEFT } else { HTLEFT } as LRESULT;
                    }
                    if on_r {
                        return if pt.y < corner { HTTOPRIGHT } else if pt.y >= rc.bottom - corner { HTBOTTOMRIGHT } else { HTRIGHT } as LRESULT;
                    }
                }
                if APP.with_borrow(|a| chrome::is_caption_point(a, rc.right, rc.bottom, false, (pt.x, pt.y))) {
                    return HTCAPTION as LRESULT;
                }
                HTCLIENT as LRESULT
            }
            WM_SETCURSOR if (lp & 0xFFFF) as u32 == HTCLIENT => {
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                ScreenToClient(hwnd, &mut pt);
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rc);
                let cur = if let Some(id) = APP.with_borrow(|a| chrome::hit_test(a, rc.right, rc.bottom, full::on(), (pt.x, pt.y))) {
                    match id {
                        UiId::ZoomSlider | UiId::CropStraighten | UiId::MarkupSizeSlider => IDC_HAND,
                        _ => IDC_HAND,
                    }
                } else {
                    let vp = canvas_rect(hwnd);
                    let in_vp = pt.x >= vp.left && pt.x < vp.right && pt.y >= vp.top && pt.y < vp.bottom;
                    if in_vp {
                        let edit_tab = APP.with_borrow(|a| a.edit.as_ref().map(|e| (e.tab, a.dpi.max(96))));
                        match edit_tab {
                            Some((EditTab::Crop, dpi)) => crop_screen_rect(hwnd)
                                .and_then(|cr| edit::hit_crop_handle(cr, (pt.x, pt.y), dpi))
                                .map_or(IDC_ARROW, edit::crop_cursor),
                            Some((EditTab::Markup, _)) => IDC_CROSS,
                            None => IDC_ARROW,
                        }
                    } else {
                        IDC_ARROW
                    }
                };
                SetCursor(LoadCursorW(null_mut(), cur));
                1
            }
            WM_THEMECHANGED | WM_SETTINGCHANGE => {
                let result = DefWindowProcW(hwnd, msg, wp, lp);
                frame::refresh(hwnd);
                result
            }
            WM_DPICHANGED => {
                let dpi = ((wp & 0xFFFF) as i32).max(96);
                let f = CreateFontW(-(18 * dpi / 96), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide(winrust_common::style::sans_face()).as_ptr());
                APP.with_borrow_mut(|a| {
                    if a.font != 0 {
                        DeleteObject(a.font as _);
                    }
                    (a.dpi, a.font) = (dpi, f as isize);
                });
                let suggested = &*(lp as *const RECT);
                SetWindowPos(hwnd, null_mut(), suggested.left, suggested.top, suggested.right - suggested.left, suggested.bottom - suggested.top, SWP_NOZORDER | SWP_NOACTIVATE);
                InvalidateRect(hwnd, null(), 0);
                0
            }
            WM_PAINT => {
                paint(hwnd);
                0
            }
            WM_CONTEXTMENU => {
                let mut pt = POINT { x: (lp & 0xFFFF) as i16 as i32, y: (lp >> 16) as i16 as i32 };
                if lp as i32 != -1 {
                    let mut cp = pt;
                    ScreenToClient(hwnd, &mut cp);
                    let vp = canvas_rect(hwnd);
                    // Only show image context menu when clicking inside the canvas viewport.
                    if cp.x < vp.left || cp.x >= vp.right || cp.y < vp.top || cp.y >= vp.bottom {
                        return DefWindowProcW(hwnd, msg, wp, lp);
                    }
                }
                let _ = &mut pt;
                menu::open(hwnd, lp);
                0
            }
            WM_ERASEBKGND => 1,
            WM_SIZE => {
                let vp = canvas_rect(hwnd);
                prefetch::set_viewport(((vp.right - vp.left).max(0), (vp.bottom - vp.top).max(0)));
                if wp != SIZE_MINIMIZED as usize && APP.with_borrow(|a| a.place_ready) {
                    SetTimer(hwnd, TIMER_PLACE, 250, None);
                }
                InvalidateRect(hwnd, null(), 0);
                title(hwnd);
                0
            }
            WM_MOVE => {
                if APP.with_borrow(|a| a.place_ready) {
                    SetTimer(hwnd, TIMER_PLACE, 250, None);
                }
                0
            }
            WM_EXITSIZEMOVE => {
                KillTimer(hwnd, TIMER_PLACE);
                if APP.with_borrow(|a| a.place_ready) {
                    winrust_common::window_memory::save(hwnd, "photoview");
                }
                0
            }
            WM_ENDSESSION if wp != 0 => {
                KillTimer(hwnd, TIMER_PLACE);
                if APP.with_borrow(|a| a.place_ready) {
                    winrust_common::window_memory::save(hwnd, "photoview");
                }
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_DROPFILES => {
                if APP.with_borrow(|a| a.edit.is_some()) && !menu::exit_edit(hwnd, true) {
                    DragFinish(wp as HDROP);
                    return 0;
                }
                let d = wp as HDROP;
                let mut buf = [0u16; 1024];
                let n = DragQueryFileW(d, 0, buf.as_mut_ptr(), buf.len() as u32) as usize;
                DragFinish(d);
                open(hwnd, Path::new(&String::from_utf16_lossy(&buf[..n])));
                0
            }
            WM_IMG => {
                let (g, path, r) = *Box::from_raw(lp as *mut (u32, PathBuf, Result<prefetch::CachedPic, String>));
                if g == GEN.load(Relaxed) {
                    match r {
                        Ok(pic) => apply_loaded(hwnd, pic, &path, g, false),
                        Err(e) => {
                            anim::reset();
                            cancel_hq(hwnd);
                            APP.with_borrow_mut(|a| {
                                (a.img, a.has_alpha, a.note) = (
                                    None,
                                    false,
                                    winrust_common::tf!(
                                        "Не удалось открыть это изображение: {}",
                                        "Cannot open this picture: {}",
                                        ja: "この画像を開けません: {}",
                                        e
                                    ),
                                );
                            });
                            InvalidateRect(hwnd, null(), 0);
                            title(hwnd);
                        }
                    }
                }
                0
            }
            WM_SCALED => {
                let (g, key, px) = *Box::from_raw(lp as *mut (u32, cache::ScaleKey, Vec<u8>));
                if g == SCALE_GEN.load(Relaxed) {
                    let px = Arc::new(px);
                    let cache_attach = APP.with_borrow_mut(|a| {
                        if a.img_gen == key.shot {
                            a.small.set(key, Arc::clone(&px));
                            a.pending_scale = None;
                            let attach = (a.edit.is_none() && a.turns == 0).then(|| {
                                a.img.as_ref().and_then(|img| {
                                    (key.src_x == 0 && key.src_y == 0 && key.src_w == img.w && key.src_h == img.h)
                                        .then(|| a.files.get(a.idx).cloned().map(|p| (p, Arc::as_ptr(img))))
                                        .flatten()
                                })
                            }).flatten();
                            Some(attach)
                        } else {
                            None
                        }
                    });
                    if let Some(attach) = cache_attach {
                        if let Some((path, img_ptr)) = attach {
                            prefetch::attach_scaled(&path, img_ptr, (key.dst_w, key.dst_h), px);
                        }
                        InvalidateRect(hwnd, null(), 0);
                    }
                }
                0
            }
            WM_TIMER => {
                if wp == TIMER_HQ {
                    KillTimer(hwnd, TIMER_HQ);
                    let vp = canvas_rect(hwnd);
                    let (vw, vh) = ((vp.right - vp.left).max(0), (vp.bottom - vp.top).max(0));
                    let job = APP.with_borrow_mut(|a| {
                        let (key, _, _) = wanted_scale(a, vw, vh)?;
                        if a.small.get(key).is_some() || a.pending_scale == Some(key) {
                            return None;
                        }
                        let img = a.img.clone()?;
                        a.pending_scale = Some(key);
                        Some((img, key))
                    });
                    if let Some((img, key)) = job {
                        spawn_hq_scale(hwnd, img, key);
                    }
                } else if wp == TIMER_PLACE {
                    KillTimer(hwnd, TIMER_PLACE);
                    if APP.with_borrow(|a| a.place_ready) {
                        winrust_common::window_memory::save(hwnd, "photoview");
                    }
                } else if wp == TIMER_TOAST {
                    KillTimer(hwnd, TIMER_TOAST);
                    APP.with_borrow_mut(|a| a.toast = None);
                    InvalidateRect(hwnd, null(), 0);
                }
                0
            }
            WM_MOUSEWHEEL => {
                let mut p = POINT { x: (lp & 0xFFFF) as i16 as i32, y: (lp >> 16) as i16 as i32 };
                ScreenToClient(hwnd, &mut p);
                zoom_by(hwnd, (p.x as f64, p.y as f64), wheel_zoom_factor((wp >> 16) as i16));
                0
            }
            WM_MBUTTONDOWN => {
                // Middle-drag pans in both View and Edit Markup mode!
                let pt = ((lp & 0xFFFF) as i16 as i32, (lp >> 16) as i16 as i32);
                SetCapture(hwnd);
                APP.with_borrow_mut(|a| a.drag = Some(pt));
                0
            }
            WM_MBUTTONUP => {
                if APP.with_borrow(|a| a.drag.is_some()) {
                    ReleaseCapture();
                    APP.with_borrow_mut(|a| a.drag = None);
                }
                0
            }
            WM_LBUTTONDOWN => {
                let pt = ((lp & 0xFFFF) as i16 as i32, (lp >> 16) as i16 as i32);
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rc);
                if let Some(id) = APP.with_borrow(|a| chrome::hit_test(a, rc.right, rc.bottom, full::on(), pt)) {
                    SetCapture(hwnd);
                    let is_slider = matches!(id, UiId::ZoomSlider | UiId::CropStraighten | UiId::MarkupSizeSlider);
                    chrome::set_state(hwnd, ChromeState {
                        hot: Some(id),
                        pressed: Some(id),
                        slider_drag: is_slider.then_some(id),
                        last_pt: pt,
                    });
                    if is_slider {
                        apply_slider_move(hwnd, id, pt.0);
                    } else if matches!(id, UiId::EdgePrev | UiId::EdgeNext) {
                        // Zero-lag page switching on press (matching previous Edge navigation feel).
                        exec_ui(hwnd, id);
                        let new_hot = APP.with_borrow(|a| chrome::hit_test(a, rc.right, rc.bottom, full::on(), pt));
                        chrome::set_state(hwnd, ChromeState { hot: new_hot, pressed: Some(id), slider_drag: None, last_pt: pt });
                    }
                    return 0;
                }

                // Canvas interaction (Edit Crop / Edit Markup / View Pan)
                let vp = canvas_rect(hwnd);
                if pt.0 < vp.left || pt.0 >= vp.right || pt.1 < vp.top || pt.1 >= vp.bottom {
                    return 0;
                }
                let edit_tab = APP.with_borrow(|a| a.edit.as_ref().map(|e| (e.tab, a.dpi.max(96))));
                match edit_tab {
                    Some((EditTab::Crop, dpi)) => {
                        if let (Some(cr), Some(norm)) = (crop_screen_rect(hwnd), client_to_image_norm(hwnd, pt))
                            && let Some(handle) = edit::hit_crop_handle(cr, pt, dpi)
                        {
                            SetCapture(hwnd);
                            APP.with_borrow_mut(|a| {
                                if let Some(ed) = a.edit.as_mut() {
                                    ed.push_undo();
                                    ed.crop_drag = Some((handle, norm, ed.crop));
                                }
                            });
                            InvalidateRect(hwnd, null(), 0);
                            return 0;
                        }
                        // Outside crop box: allow pan when zoomed in.
                        SetCapture(hwnd);
                        APP.with_borrow_mut(|a| a.drag = Some(pt));
                    }
                    Some((EditTab::Markup, _)) => {
                        if let Some((u, v)) = client_to_image_norm(hwnd, pt) {
                            SetCapture(hwnd);
                            APP.with_borrow_mut(|a| {
                                if let Some(ed) = a.edit.as_mut() {
                                    ed.begin_markup(u, v);
                                }
                            });
                            InvalidateRect(hwnd, null(), 0);
                        }
                    }
                    None => {
                        let start_file_drag = APP.with_borrow(|a| {
                            !can_pan(a, vp)
                                && a.note != "..."
                                && a.files.get(a.idx).is_some()
                                && image_screen_rect(a, vp).is_some_and(|r| point_in_rect(r, pt))
                        });
                        if start_file_drag {
                            SetCapture(hwnd);
                            APP.with_borrow_mut(|a| {
                                a.drag = None;
                                a.file_drag = Some(pt);
                            });
                        } else if APP.with_borrow(|a| can_pan(a, vp)) {
                            SetCapture(hwnd);
                            APP.with_borrow_mut(|a| {
                                a.file_drag = None;
                                a.drag = Some(pt);
                            });
                        }
                    }
                }
                0
            }
            WM_MOUSEMOVE => {
                let pt = ((lp & 0xFFFF) as i16 as i32, (lp >> 16) as i16 as i32);
                let cs = chrome::state();
                if let Some(sid) = cs.slider_drag {
                    apply_slider_move(hwnd, sid, pt.0);
                    return 0;
                }
                // Active Edit Crop drag or Markup stroke
                let edit_busy = APP.with_borrow(|a| {
                    a.edit.as_ref().is_some_and(|e| e.crop_drag.is_some() || e.drawing || e.erasing)
                });
                if edit_busy {
                    if let Some((u, v)) = client_to_image_norm(hwnd, pt) {
                        APP.with_borrow_mut(|a| {
                            if let Some(ed) = a.edit.as_mut() {
                                if ed.crop_drag.is_some() {
                                    ed.update_crop_drag(u, v);
                                } else {
                                    ed.move_markup(u, v);
                                }
                            }
                        });
                        InvalidateRect(hwnd, null(), 0);
                    }
                    return 0;
                }
                // Pending outbound OLE file drag (fitted image -> copy to Explorer / other apps)
                let pending_file = APP.with_borrow(|a| a.file_drag.map(|start| (start, a.dpi.max(96))));
                if let Some((start, dpi)) = pending_file {
                    if wp & 0x0001 /* MK_LBUTTON */ == 0 {
                        APP.with_borrow_mut(|a| a.file_drag = None);
                        if GetCapture() == hwnd {
                            ReleaseCapture();
                        }
                        return 0;
                    }
                    if drag::drag_exceeded(start, pt, drag::drag_threshold(dpi)) {
                        let drag_info = APP.with_borrow_mut(|a| {
                            a.file_drag = None;
                            let path = a.files.get(a.idx).filter(|_| a.note != "...").cloned()?;
                            Some((path, a.img.clone(), a.dpi.max(96)))
                        });
                        if GetCapture() == hwnd {
                            ReleaseCapture();
                        }
                        if let Some((path, img, dpi)) = drag_info {
                            drag::start_file_drag(hwnd, &path, img.as_deref(), dpi);
                        }
                    }
                    return 0;
                }
                // Active pan drag
                let vp = canvas_rect(hwnd);
                let (vw, vh) = ((vp.right - vp.left).max(1) as f64, (vp.bottom - vp.top).max(1) as f64);
                let moved = APP.with_borrow_mut(|a| {
                    let Some((px, py)) = a.drag else { return false };
                    a.immediate_hq = false;
                    if let (Some(i), Some((z, vx, vy))) = (&a.img, view(a, vw, vh)) {
                        let (w, h) = (i.w as f64 * z, i.h as f64 * z);
                        a.off = (
                            crate::kept(vx - (vw - w) / 2.0 + (pt.0 - px) as f64, w, vw),
                            crate::kept(vy - (vh - h) / 2.0 + (pt.1 - py) as f64, h, vh),
                        );
                    }
                    a.drag = Some(pt);
                    true
                });
                if moved {
                    InvalidateRect(hwnd, null(), 0);
                    return 0;
                }
                // Update chrome hover state
                if pt != cs.last_pt {
                    let mut rc: RECT = std::mem::zeroed();
                    GetClientRect(hwnd, &mut rc);
                    let hot = APP.with_borrow(|a| chrome::hit_test(a, rc.right, rc.bottom, full::on(), pt));
                    chrome::set_state(hwnd, ChromeState { hot, last_pt: pt, ..cs });
                    let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    TrackMouseEvent(&mut t);
                }
                0
            }
            WM_MOUSELEAVE => {
                let cs = chrome::state();
                chrome::set_state(hwnd, ChromeState { hot: None, last_pt: (-1, -1), ..cs });
                0
            }
            WM_LBUTTONUP | WM_CAPTURECHANGED => {
                let is_up = msg == WM_LBUTTONUP;
                let pt = ((lp & 0xFFFF) as i16 as i32, (lp >> 16) as i16 as i32);
                // Read & clear chrome capture state BEFORE calling ReleaseCapture(), because ReleaseCapture()
                // synchronously dispatches WM_CAPTURECHANGED which would otherwise wipe `pressed`/`slider_drag`.
                let cs = chrome::state();
                if let Some(sid) = cs.slider_drag {
                    chrome::set_state(hwnd, ChromeState { pressed: None, slider_drag: None, ..cs });
                    if is_up {
                        ReleaseCapture();
                    }
                    if sid == UiId::CropStraighten {
                        APP.with_borrow_mut(|a| {
                            if let Some(ed) = a.edit.as_mut() {
                                ed.straighten_dragging = false;
                            }
                            a.immediate_hq = true;
                        });
                        InvalidateRect(hwnd, null(), 0);
                    }
                    return 0;
                }
                if let Some(pid) = cs.pressed {
                    let mut rc: RECT = std::mem::zeroed();
                    GetClientRect(hwnd, &mut rc);
                    let cur_hot = if is_up { APP.with_borrow(|a| chrome::hit_test(a, rc.right, rc.bottom, full::on(), pt)) } else { None };
                    chrome::set_state(hwnd, ChromeState { hot: cur_hot, pressed: None, slider_drag: None, last_pt: pt });
                    if is_up {
                        ReleaseCapture();
                    }
                    if is_up && cur_hot == Some(pid) && !matches!(pid, UiId::EdgePrev | UiId::EdgeNext) {
                        exec_ui(hwnd, pid);
                    }
                    return 0;
                }
                if is_up {
                    ReleaseCapture();
                }
                let mut need_paint = false;
                APP.with_borrow_mut(|a| {
                    a.drag = None;
                    a.file_drag = None;
                    if let Some(ed) = a.edit.as_mut() {
                        if ed.crop_drag.take().is_some() {
                            need_paint = true;
                        }
                        if ed.drawing || ed.erasing {
                            ed.end_markup();
                            need_paint = true;
                        }
                    }
                });
                if need_paint {
                    InvalidateRect(hwnd, null(), 0);
                }
                0
            }
            WM_LBUTTONDBLCLK => {
                let pt = ((lp & 0xFFFF) as i16 as i32, (lp >> 16) as i16 as i32);
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rc);
                if let Some(id) = APP.with_borrow(|a| chrome::hit_test(a, rc.right, rc.bottom, full::on(), pt)) {
                    if id == UiId::CropStraighten {
                        APP.with_borrow_mut(|a| {
                            if let Some(ed) = a.edit.as_mut() && ed.straighten_deg.abs() > 0.05 {
                                ed.push_undo();
                                ed.set_straighten(0.0);
                            }
                        });
                        sync_edit_working(hwnd);
                    } else if matches!(id, UiId::EdgePrev | UiId::EdgeNext) {
                        exec_ui(hwnd, id);
                    } else {
                        // Treat rapid second click on toolbar buttons (e.g. ZoomIn/Rotate/Undo) as a normal press.
                        SetCapture(hwnd);
                        let is_slider = matches!(id, UiId::ZoomSlider | UiId::MarkupSizeSlider);
                        chrome::set_state(hwnd, ChromeState {
                            hot: Some(id),
                            pressed: Some(id),
                            slider_drag: is_slider.then_some(id),
                            last_pt: pt,
                        });
                        if is_slider {
                            apply_slider_move(hwnd, id, pt.0);
                        }
                    }
                    return 0;
                }
                // In Edit Markup mode, double-click does not zoom unexpectedly while drawing quickly.
                if APP.with_borrow(|a| a.edit.as_ref().is_some_and(|e| e.tab == EditTab::Markup)) {
                    return 0;
                }
                let vp = canvas_rect(hwnd);
                if pt.0 < vp.left || pt.0 >= vp.right || pt.1 < vp.top || pt.1 >= vp.bottom {
                    return 0;
                }
                cancel_hq(hwnd);
                let (vw, vh) = ((vp.right - vp.left).max(1) as f64, (vp.bottom - vp.top).max(1) as f64);
                let lp_local = ((pt.0 - vp.left) as f64, (pt.1 - vp.top) as f64);
                APP.with_borrow_mut(|a| {
                    a.drag = None;
                    a.file_drag = None;
                    a.immediate_hq = a.zoom.is_some();
                    if a.zoom.is_none() {
                        crate::zoom_at(a, lp_local, 1.0, vw, vh);
                    } else {
                        (a.zoom, a.off) = (None, (0.0, 0.0));
                    }
                });
                InvalidateRect(hwnd, null(), 0);
                title(hwnd);
                0
            }
            m if m == winrust_common::shortcuts::msg() => {
                winrust_common::shortcuts::reload();
                0
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                use winrust_common::shortcuts::{MOD_CONTROL, MOD_SHIFT, current_mods, snapshot};
                let vk = wp as u32;
                let mods = current_mods();
                let editing = APP.with_borrow(|a| a.edit.is_some());
                if editing {
                    if let Some(act) = edit_key_action(vk, mods) {
                        if allow_key_event(act, lp) {
                            run(hwnd, act);
                        }
                        return 0;
                    }
                    // Brush size quick keys `[` / `]` in Markup tab
                    if mods == 0 && (vk == VK_OEM_4 as u32 || vk == VK_OEM_6 as u32) {
                        let delta = if vk == VK_OEM_6 as u32 { 2.0 } else { -2.0 };
                        APP.with_borrow_mut(|a| {
                            if let Some(ed) = a.edit.as_mut() && ed.tab == EditTab::Markup {
                                ed.set_current_size(ed.current_size() + delta);
                            }
                        });
                        InvalidateRect(hwnd, null(), 0);
                        return 0;
                    }
                }
                if let Some(act) = photo_key_action(&snapshot(), vk, mods) {
                    if allow_key_event(act, lp) {
                        run(hwnd, act);
                    }
                } else if !editing && mods == (MOD_CONTROL | MOD_SHIFT) && vk == b'C' as u32 {
                    run(hwnd, KeyAction::CopyPath);
                } else if !editing && mods == MOD_CONTROL && vk == b'S' as u32 {
                    run(hwnd, KeyAction::SaveAs);
                } else if !editing && mods == MOD_CONTROL && vk == b'E' as u32 {
                    run(hwnd, KeyAction::ToggleEdit);
                } else if !editing && mods == 0 && vk == b'I' as u32 {
                    run(hwnd, KeyAction::ToggleInfo);
                } else if msg == WM_SYSKEYDOWN {
                    return DefWindowProcW(hwnd, msg, wp, lp);
                }
                0
            }
            WM_CLOSE => {
                if APP.with_borrow(|a| a.edit.is_some()) && !menu::exit_edit(hwnd, true) {
                    return 0;
                }
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                KillTimer(hwnd, TIMER_PLACE);
                KillTimer(hwnd, TIMER_TOAST);
                cancel_hq(hwnd);
                winrust_common::window_memory::save(hwnd, "photoview");
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum KeyAction {
    Close,
    Next,
    Prev,
    First,
    Last,
    Delete,
    Copy,
    CopyPath,
    SaveAs,
    SaveOverwrite,
    Resize,
    ToggleEdit,
    ToggleInfo,
    EditUndo,
    EditRedo,
    EditReset,
    Print,
    Reveal,
    Background,
    ActualSize,
    Fit,
    Rotate(bool),
    Zoom(bool),
    FullScreen,
}

/// Key bindings active inside Edit mode (Undo/Redo/Copy/Save/Esc).
pub(crate) fn edit_key_action(vk: u32, mods: u32) -> Option<KeyAction> {
    use winrust_common::shortcuts::{MOD_CONTROL, MOD_SHIFT};
    if vk == VK_ESCAPE as u32 && mods == 0 {
        return Some(KeyAction::Close);
    }
    if mods == MOD_CONTROL {
        return match vk {
            k if k == b'C' as u32 => Some(KeyAction::Copy),
            k if k == b'S' as u32 => Some(KeyAction::SaveAs),
            k if k == b'Z' as u32 => Some(KeyAction::EditUndo),
            k if k == b'Y' as u32 => Some(KeyAction::EditRedo),
            _ => None,
        };
    }
    if mods == (MOD_CONTROL | MOD_SHIFT) {
        return match vk {
            k if k == b'S' as u32 => Some(KeyAction::SaveOverwrite),
            k if k == b'Z' as u32 => Some(KeyAction::EditRedo),
            _ => None,
        };
    }
    None
}

/// Maps a key press in PhotoView to its action, keeping navigation alternatives free from other tools' shortcuts.
pub(crate) fn photo_key_action(table: &winrust_common::shortcuts::Table, vk: u32, mods: u32) -> Option<KeyAction> {
    use winrust_common::shortcuts::{ALL, Action, MOD_CONTROL, MOD_SHIFT, Tool};
    let is = |a: Action| table[a as usize].matches(mods, vk);
    if vk == VK_ESCAPE as u32 && mods == 0 { return Some(KeyAction::Close); }
    const BINDINGS: [(Action, KeyAction); 10] = [
        (Action::PhotoNext, KeyAction::Next), (Action::PhotoPrev, KeyAction::Prev), (Action::PhotoFirst, KeyAction::First),
        (Action::PhotoLast, KeyAction::Last), (Action::PhotoDelete, KeyAction::Delete), (Action::PhotoPrint, KeyAction::Print),
        (Action::PhotoActualSize, KeyAction::ActualSize), (Action::PhotoFit, KeyAction::Fit),
        (Action::PhotoRotateCw, KeyAction::Rotate(true)), (Action::PhotoRotateCcw, KeyAction::Rotate(false)),
    ];
    if let Some((_, act)) = BINDINGS.into_iter().find(|&(a, _)| is(a)) { return Some(act); }
    let taken = |m: u32, k: u32| ALL.iter().any(|&a| a.tool() == Tool::PhotoView && table[a as usize].matches(m, k));
    if [0, MOD_SHIFT, MOD_CONTROL, MOD_CONTROL | MOD_SHIFT].contains(&mods) && !taken(mods, vk) {
        match vk as u16 {
            VK_OEM_PLUS | VK_ADD => return Some(KeyAction::Zoom(true)),
            VK_OEM_MINUS | VK_SUBTRACT => return Some(KeyAction::Zoom(false)),
            _ => {}
        }
    }
    if mods == 0 {
        return match vk as u16 {
            VK_F11 if !taken(0, vk) => Some(KeyAction::FullScreen),
            VK_SPACE | VK_NEXT if !taken(0, vk) => Some(KeyAction::Next),
            VK_BACK | VK_PRIOR if !taken(0, vk) => Some(KeyAction::Prev),
            k if k == b'0' as u16 && !taken(0, vk) => Some(KeyAction::Fit),
            _ => None,
        };
    }
    (mods == MOD_CONTROL && vk == b'C' as u32 && !taken(mods, vk)).then_some(KeyAction::Copy)
}

/// Skips Windows key auto-repeat (bit 30 of `lParam`) for full-bitmap rotations and print dialogs.
pub(crate) const fn allow_key_event(act: KeyAction, lp: LPARAM) -> bool {
    !((lp & (1 << 30)) != 0 && matches!(act, KeyAction::Rotate(_) | KeyAction::Print | KeyAction::SaveAs | KeyAction::SaveOverwrite))
}

#[cfg(test)]
mod tests {
    use super::{APP, KeyAction, PathBuf, Relaxed, WM_IMG, allow_key_event, anim, edit_key_action, prefetch, proc};

    #[test]
    fn stale_decode_leaves_the_current_animation_rotated() {
        APP.with_borrow_mut(|a| a.turns = 1);
        anim::MOVING.store(true, Relaxed);
        let stale: (u32, PathBuf, Result<prefetch::CachedPic, String>) = (u32::MAX, PathBuf::new(), Err(String::new()));
        unsafe { proc(std::ptr::null_mut(), WM_IMG, 0, Box::into_raw(Box::new(stale)) as isize) };
        let moving = anim::MOVING.swap(false, Relaxed);
        assert_eq!(APP.with_borrow(|a| a.turns), 1);
        assert!(moving);
    }

    #[test]
    fn nchittest_supports_all_four_corners_and_edges_for_resizing() {
        use windows_sys::Win32::{
            Foundation::{POINT, RECT},
            Graphics::Gdi::ClientToScreen,
            System::LibraryLoader::GetModuleHandleW,
            UI::WindowsAndMessaging::*,
        };
        unsafe {
            let inst = GetModuleHandleW(std::ptr::null());
            let cls = crate::wide("WinRustPhotoResizeHitTest");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: inst,
                lpszClassName: cls.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(0, cls.as_ptr(), std::ptr::null(), WS_OVERLAPPEDWINDOW, 100, 100, 900, 600, std::ptr::null_mut(), std::ptr::null_mut(), inst, std::ptr::null());
            assert!(!hwnd.is_null());
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut cr);
            let hit_client = |cx: i32, cy: i32| -> u32 {
                let mut pt = POINT { x: cx, y: cy };
                ClientToScreen(hwnd, &mut pt);
                let lp = ((pt.y as u32 & 0xFFFF) << 16 | (pt.x as u32 & 0xFFFF)) as isize;
                SendMessageW(hwnd, WM_NCHITTEST, 0, lp) as u32
            };
            assert_eq!(hit_client(2, 2), HTTOPLEFT);
            assert_eq!(hit_client(cr.right - 2, 2), HTTOPRIGHT);
            assert_eq!(hit_client(2, cr.bottom - 2), HTBOTTOMLEFT);
            assert_eq!(hit_client(cr.right - 2, cr.bottom - 2), HTBOTTOMRIGHT);
            assert_eq!(hit_client(cr.right / 2, 2), HTTOP);
            assert_eq!(hit_client(cr.right / 2, cr.bottom - 2), HTBOTTOM);
            assert_eq!(hit_client(2, cr.bottom / 2), HTLEFT);
            assert_eq!(hit_client(cr.right - 2, cr.bottom / 2), HTRIGHT);
            assert_eq!(hit_client(cr.right / 2, 20), HTCAPTION);
            assert_eq!(hit_client(cr.right / 2, cr.bottom / 2), HTCLIENT);
            DestroyWindow(hwnd);
        }
    }

    #[test]
    fn chrome_button_click_survives_release_capture_reentrancy() {
        use windows_sys::Win32::{
            Foundation::RECT,
            System::LibraryLoader::GetModuleHandleW,
            UI::WindowsAndMessaging::*,
        };
        unsafe {
            let inst = GetModuleHandleW(std::ptr::null());
            let cls = crate::wide("WinRustPhotoClickTest");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: inst,
                lpszClassName: cls.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(0, cls.as_ptr(), std::ptr::null(), WS_POPUP, 0, 0, 1000, 700, std::ptr::null_mut(), std::ptr::null_mut(), inst, std::ptr::null());
            assert!(!hwnd.is_null());
            APP.with_borrow_mut(|a| {
                a.files = vec![PathBuf::from("sample.png")];
                a.idx = 0;
                a.info_open = false;
            });
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let info_r = APP.with_borrow(|a| crate::chrome::item_rect(a, rc.right, rc.bottom, false, crate::chrome::UiId::InfoToggle)).expect("info button");
            let cx = (info_r.left + info_r.right) / 2;
            let cy = (info_r.top + info_r.bottom) / 2;
            let lp = ((cy as u32 & 0xFFFF) << 16 | (cx as u32 & 0xFFFF)) as isize;
            SendMessageW(hwnd, WM_LBUTTONDOWN, 0, lp);
            SendMessageW(hwnd, WM_LBUTTONUP, 0, lp);
            assert!(APP.with_borrow(|a| a.info_open), "clicking Info button must toggle info_open");
            DestroyWindow(hwnd);
        }
    }

    #[test]
    fn edit_mode_shortcuts_cover_copy_save_undo_redo() {
        use winrust_common::shortcuts::{MOD_CONTROL, MOD_SHIFT};
        assert_eq!(edit_key_action(b'C' as u32, MOD_CONTROL), Some(KeyAction::Copy));
        assert_eq!(edit_key_action(b'S' as u32, MOD_CONTROL), Some(KeyAction::SaveAs));
        assert_eq!(edit_key_action(b'S' as u32, MOD_CONTROL | MOD_SHIFT), Some(KeyAction::SaveOverwrite));
        assert_eq!(edit_key_action(b'Z' as u32, MOD_CONTROL), Some(KeyAction::EditUndo));
        assert_eq!(edit_key_action(b'Y' as u32, MOD_CONTROL), Some(KeyAction::EditRedo));
        assert_eq!(edit_key_action(b'Z' as u32, MOD_CONTROL | MOD_SHIFT), Some(KeyAction::EditRedo));
    }

    #[test]
    fn rotate_skips_key_auto_repeat_while_other_actions_keep_repeating() {
        const FIRST: isize = 0x0013_0001;
        const REPEAT: isize = (1 << 30) | 0x0013_0001;

        assert!(allow_key_event(KeyAction::Rotate(true), 0));
        assert!(allow_key_event(KeyAction::Rotate(false), 0));
        assert!(allow_key_event(KeyAction::Print, 0));
        assert!(allow_key_event(KeyAction::Rotate(true), FIRST));
        assert!(allow_key_event(KeyAction::Rotate(false), FIRST));
        assert!(allow_key_event(KeyAction::Print, FIRST));
        assert!(!allow_key_event(KeyAction::Rotate(true), 1 << 30));
        assert!(!allow_key_event(KeyAction::Rotate(false), 1 << 30));
        assert!(!allow_key_event(KeyAction::Print, 1 << 30));
        assert!(!allow_key_event(KeyAction::Rotate(true), REPEAT));
        assert!(!allow_key_event(KeyAction::Rotate(false), REPEAT));
        assert!(!allow_key_event(KeyAction::Print, REPEAT));

        for act in [
            KeyAction::Close,
            KeyAction::Next,
            KeyAction::Prev,
            KeyAction::First,
            KeyAction::Last,
            KeyAction::Delete,
            KeyAction::Copy,
            KeyAction::Reveal,
            KeyAction::Background,
            KeyAction::ActualSize,
            KeyAction::Fit,
            KeyAction::Zoom(true),
            KeyAction::Zoom(false),
            KeyAction::FullScreen,
        ] {
            assert!(allow_key_event(act, FIRST), "{act:?} should fire on initial press");
            assert!(allow_key_event(act, REPEAT), "{act:?} should keep working on key auto-repeat");
        }
    }

    #[test]
    fn fitted_image_cannot_pan_and_maps_screen_rect_while_zoomed_image_pans() {
        use std::sync::Arc;
        use windows_sys::Win32::Foundation::RECT;
        let vp = RECT { left: 0, top: 44, right: 1000, bottom: 744 }; // 1000x700 viewport
        let mut app = crate::App {
            img: Some(Arc::new(crate::decode::Img { w: 2000, h: 1000, bgra: vec![] })),
            ..Default::default()
        };
        // Fit mode: 2000x1000 fits into 1000x700 at 0.5x -> 1000x500 centered vertically (top = 144, bottom = 644).
        assert!(!super::can_pan(&app, vp));
        let r = super::image_screen_rect(&app, vp).expect("image rect");
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 144, 1000, 644));
        assert!(super::point_in_rect(r, (500, 394)));
        assert!(!super::point_in_rect(r, (500, 100)));

        // Zoomed to 100% (2000x1000 > 1000x700): panning takes over instead of file drag.
        app.zoom = Some(1.0);
        assert!(super::can_pan(&app, vp));
    }
}
