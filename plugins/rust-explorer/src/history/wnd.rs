//! Window procedure for the floating History Timeline popup (`RxHistory`).
//! Auto-dismisses cleanly on `WM_ACTIVATE(WA_INACTIVE)` when the user clicks anywhere outside,
//! and supports bottom-edge-only vertical resizing (top, left, and right edges stay locked).
use super::*;
use super::paint::paint;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE};

fn inside(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn hit_at(x: i32, y: i32) -> Option<Hit> {
    HITS.with_borrow(|list| list.iter().rev().find(|(r, _)| inside(r, x, y)).map(|(_, h)| *h))
}

unsafe fn finish_resize(h: HWND) {
    let mut wr: RECT = std::mem::zeroed();
    if GetWindowRect(h, &mut wr) != 0 {
        let px_h = (wr.bottom - wr.top).max(sc(POPUP_MIN_H_DIP));
        let scale = (sc(100) as f32 / 100.0).max(0.5);
        let dip_h = ((px_h as f32) / scale).round() as i32;
        H_CUR.set(dip_h.clamp(POPUP_MIN_H_DIP, POPUP_MAX_H_DIP));
        save_h();
    }
    InvalidateRect(h, ptr::null(), 0);
}

pub(crate) unsafe extern "system" fn proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (x, y) = ((lp & 0xFFFF) as i16 as i32, ((lp >> 16) & 0xFFFF) as i16 as i32);
    match m {
        WM_PAINT => {
            paint(h);
            0
        }
        WM_ERASEBKGND => 1,
        WM_SIZE => {
            InvalidateRect(h, ptr::null(), 0);
            0
        }
        WM_ACTIVATE => {
            if (wp & 0xFFFF) as u32 == WA_INACTIVE {
                dismiss_on_deactivate();
            }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp >> 16) & 0xFFFF) as i16 as i32;
            let max = MAX_SCROLL.get();
            if max > 0 && delta != 0 {
                let cur = SCROLL.get();
                let next = (cur - delta * sc(48) / 120).clamp(0, max);
                if next != cur {
                    SCROLL.set(next);
                    InvalidateRect(h, ptr::null(), 0);
                }
            }
            0
        }
        WM_MOUSEMOVE => {
            if let Some((start_y, start_h, max_h)) = RESIZE_DRAG.get() {
                let mut pt: POINT = std::mem::zeroed();
                let mut wr: RECT = std::mem::zeroed();
                if GetCursorPos(&mut pt) != 0 && GetWindowRect(h, &mut wr) != 0 {
                    let new_h = clamp_popup_height(start_h, start_y, pt.y, sc(POPUP_MIN_H_DIP), max_h);
                    if new_h != wr.bottom - wr.top {
                        SetWindowPos(
                            h,
                            ptr::null_mut(),
                            0,
                            0,
                            wr.right - wr.left,
                            new_h,
                            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
                return 0;
            }
            if let Some((start_y, start_scroll)) = SCROLL_DRAG.get() {
                let track = SB_TRACK.get();
                let thumb = SB_THUMB.get();
                let avail = ((track.bottom - track.top) - (thumb.bottom - thumb.top)).max(1);
                let max = MAX_SCROLL.get();
                if max > 0 {
                    let delta_s = ((y - start_y) as f32 / avail as f32 * max as f32).round() as i32;
                    let next = (start_scroll + delta_s).clamp(0, max);
                    if SCROLL.replace(next) != next {
                        InvalidateRect(h, ptr::null(), 0);
                    }
                }
                return 0;
            }
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(h, &mut cr);
            let on_grip = on_bottom_grip(&cr, y);
            let next_hot = if on_grip { None } else { hit_at(x, y) };
            let mut tme = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: h,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut tme);
            if HOT.replace(next_hot) != next_hot || RESIZE_HOT.replace(on_grip) != on_grip {
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        WM_MOUSELEAVE => {
            if HOT.replace(None).is_some() | RESIZE_HOT.replace(false) {
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        WM_SETCURSOR => {
            if (lp & 0xFFFF) as u32 == HTCLIENT {
                let cur = if RESIZE_DRAG.get().is_some() || RESIZE_HOT.get() {
                    IDC_SIZENS
                } else if HOT.get().is_some() {
                    IDC_HAND
                } else {
                    IDC_ARROW
                };
                SetCursor(LoadCursorW(ptr::null_mut(), cur));
                return 1;
            }
            DefWindowProcW(h, m, wp, lp)
        }
        WM_LBUTTONDOWN => {
            let mut cr: RECT = std::mem::zeroed();
            GetClientRect(h, &mut cr);
            if on_bottom_grip(&cr, y) {
                let mut pt: POINT = std::mem::zeroed();
                let mut wr: RECT = std::mem::zeroed();
                if GetCursorPos(&mut pt) != 0 && GetWindowRect(h, &mut wr) != 0 {
                    let mut mi: MONITORINFO = std::mem::zeroed();
                    mi.cbSize = size_of::<MONITORINFO>() as u32;
                    let mon = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
                    let work_bottom = if !mon.is_null() && GetMonitorInfoW(mon, &mut mi) != 0 {
                        mi.rcWork.bottom
                    } else {
                        GetSystemMetrics(SM_CYSCREEN)
                    };
                    let max_h = (work_bottom - wr.top - sc(8))
                        .min(sc(POPUP_MAX_H_DIP))
                        .max(sc(POPUP_MIN_H_DIP));
                    RESIZE_DRAG.set(Some((pt.y, wr.bottom - wr.top, max_h)));
                    SetCapture(h);
                    InvalidateRect(h, ptr::null(), 0);
                }
                return 0;
            }
            let thumb = SB_THUMB.get();
            if thumb.bottom > thumb.top && x >= thumb.left - sc(4) && x <= thumb.right + sc(4) && y >= thumb.top && y <= thumb.bottom {
                SCROLL_DRAG.set(Some((y, SCROLL.get())));
                SetCapture(h);
                InvalidateRect(h, ptr::null(), 0);
                return 0;
            }
            let owner = owner_window();
            if let Some(hit) = hit_at(x, y) {
                match hit {
                    Hit::Close => {
                        hide_popup(true);
                    }
                    Hit::Clear => {
                        if !owner.is_null() {
                            clear_all(owner);
                        }
                    }
                    Hit::DismissBanner => {
                        BANNER.set(None);
                        InvalidateRect(h, ptr::null(), 0);
                    }
                    Hit::Filter(f) => {
                        if FILTER.replace(f) != f {
                            SCROLL.set(0);
                            InvalidateRect(h, ptr::null(), 0);
                        }
                    }
                    Hit::Revert(id) => {
                        if !owner.is_null() {
                            start_op(owner, id, false);
                        }
                    }
                    Hit::Redo(id) => {
                        if !owner.is_null() {
                            start_op(owner, id, true);
                        }
                    }
                    Hit::OpenFolder(id) => {
                        if !owner.is_null() {
                            open_entry_folder(owner, id);
                        }
                    }
                }
            }
            0
        }
        WM_LBUTTONUP => {
            if RESIZE_DRAG.take().is_some() {
                if GetCapture() == h {
                    ReleaseCapture();
                }
                finish_resize(h);
            } else if SCROLL_DRAG.take().is_some() {
                if GetCapture() == h {
                    ReleaseCapture();
                }
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        WM_CAPTURECHANGED => {
            if RESIZE_DRAG.take().is_some() {
                finish_resize(h);
            }
            if SCROLL_DRAG.take().is_some() {
                InvalidateRect(h, ptr::null(), 0);
            }
            0
        }
        WM_KEYDOWN if wp == VK_ESCAPE as usize => {
            hide_popup(true);
            0
        }
        WM_DESTROY => {
            RESIZE_DRAG.set(None);
            RESIZE_HOT.set(false);
            SCROLL_DRAG.set(None);
            WND.set(0);
            ENABLED.set(false);
            0
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}
