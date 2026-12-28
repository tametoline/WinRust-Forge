//! Native Windows Media Foundation (`MFPlay`) audio & video player for Quick Look.
//! Hardware-accelerated GPU playback straight into a child Win32 HWND with Play/Pause, seek,
//! volume, mute, and clean shutdown on file switch or close.
#![allow(unsafe_op_in_unsafe_fn)]
use std::{
    path::Path,
    ptr,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};
use windows::{
    Win32::{
        Foundation::{HWND as WinHwnd, LPARAM as WinLParam, WPARAM as WinWParam},
        Media::MediaFoundation::{
            IMFPMediaItem, IMFPMediaPlayer, IMFPMediaPlayerCallback, IMFPMediaPlayerCallback_Impl,
            MFP_CREATION_OPTIONS, MFP_EVENT_HEADER, MFP_EVENT_TYPE_ERROR,
            MFP_EVENT_TYPE_MEDIAITEM_CREATED, MFP_EVENT_TYPE_MEDIAITEM_SET,
            MFP_EVENT_TYPE_PLAYBACK_ENDED, MFP_MEDIAITEM_CREATED_EVENT, MFP_MEDIAPLAYER_STATE_PAUSED,
            MFP_MEDIAPLAYER_STATE_PLAYING, MFP_POSITIONTYPE_100NS, MFPCreateMediaPlayer,
        },
        System::{
            Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0, PropVariantClear},
            Variant::{VT_I8, VT_UI8},
        },
        UI::WindowsAndMessaging::PostMessageW as WinPostMessageW,
    },
    core::{PCWSTR, implement},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::{CreateSolidBrush, FillRect, InvalidateRect},
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::*,
};

unsafe fn propvar_i64(pv: &mut PROPVARIANT) -> Option<i64> {
    let vt = pv.Anonymous.Anonymous.vt;
    let val = if vt == VT_I8 {
        Some(pv.Anonymous.Anonymous.Anonymous.hVal)
    } else if vt == VT_UI8 {
        Some(pv.Anonymous.Anonymous.Anonymous.uhVal as i64)
    } else {
        None
    };
    let _ = PropVariantClear(pv);
    val
}

fn propvar_from_i64(val: i64) -> PROPVARIANT {
    PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_I8,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 { hVal: val },
            }),
        },
    }
}

const TICKS_PER_SEC: f64 = 10_000_000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaEventKind {
    ItemCreated,
    ItemReady,
    Ended,
    Error(i32),
}

pub(crate) struct MediaEvent {
    pub(crate) epoch: u64,
    pub(crate) kind: MediaEventKind,
    pub(crate) item: Option<IMFPMediaItem>,
}

#[implement(IMFPMediaPlayerCallback)]
struct Callback {
    target_hwnd: isize,
    epoch: u64,
}

impl IMFPMediaPlayerCallback_Impl for Callback_Impl {
    fn OnMediaPlayerEvent(&self, header: *const MFP_EVENT_HEADER) {
        if header.is_null() || self.target_hwnd == 0 {
            return;
        }
        unsafe {
            let h = &*header;
            let event = if h.hrEvent.is_err() {
                Some(MediaEvent { epoch: self.epoch, kind: MediaEventKind::Error(h.hrEvent.0), item: None })
            } else if h.eEventType == MFP_EVENT_TYPE_MEDIAITEM_CREATED {
                let created = &*(header as *const MFP_MEDIAITEM_CREATED_EVENT);
                let item = created.pMediaItem.as_ref().cloned();
                Some(MediaEvent { epoch: self.epoch, kind: MediaEventKind::ItemCreated, item })
            } else if h.eEventType == MFP_EVENT_TYPE_MEDIAITEM_SET {
                Some(MediaEvent { epoch: self.epoch, kind: MediaEventKind::ItemReady, item: None })
            } else if h.eEventType == MFP_EVENT_TYPE_PLAYBACK_ENDED {
                Some(MediaEvent { epoch: self.epoch, kind: MediaEventKind::Ended, item: None })
            } else if h.eEventType == MFP_EVENT_TYPE_ERROR {
                Some(MediaEvent { epoch: self.epoch, kind: MediaEventKind::Error(h.hrEvent.0), item: None })
            } else {
                None
            };
            if let Some(ev) = event {
                let raw = Box::into_raw(Box::new(ev));
                if WinPostMessageW(Some(WinHwnd(self.target_hwnd as *mut _)), crate::wm::WM_QL_MEDIA, WinWParam(raw as usize), WinLParam(0)).is_err() {
                    drop(Box::from_raw(raw));
                }
            }
        }
    }
}

pub(crate) struct MediaSession {
    player: IMFPMediaPlayer,
    video_hwnd: HWND,
    pub(crate) epoch: u64,
    pub(crate) is_video: bool,
    pub(crate) ready: bool,
    pub(crate) playing: bool,
    pub(crate) ended: bool,
    pub(crate) duration_secs: f64,
    pub(crate) muted: bool,
    pub(crate) volume: f32,
}

static MEDIA_GEN: AtomicU64 = AtomicU64::new(1);

unsafe extern "system" fn video_host_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_ERASEBKGND => {
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(h, &mut rc);
            let br = CreateSolidBrush(0x0010_1012);
            FillRect(wp as _, &rc, br);
            windows_sys::Win32::Graphics::Gdi::DeleteObject(br as _);
            1
        }
        WM_LBUTTONUP => {
            // Clicking the video surface toggles Play/Pause just like macOS Quick Look.
            PostMessageW(GetParent(h), WM_COMMAND, 1001, 0);
            0
        }
        WM_PAINT => {
            let mut ps = std::mem::zeroed();
            let dc = windows_sys::Win32::Graphics::Gdi::BeginPaint(h, &mut ps);
            let _ = dc;
            windows_sys::Win32::Graphics::Gdi::EndPaint(h, &ps);
            PostMessageW(GetParent(h), WM_COMMAND, 1002, 0);
            0
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}

fn ensure_video_class() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let inst = GetModuleHandleW(ptr::null());
        let cls = crate::w("RxQuickLookVideo");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(video_host_proc),
            hInstance: inst,
            hCursor: LoadCursorW(ptr::null_mut(), IDC_HAND),
            lpszClassName: cls.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
    });
}

impl MediaSession {
    pub(crate) unsafe fn open(
        owner_hwnd: HWND,
        path: &Path,
        is_video: bool,
        video_rect: RECT,
        volume: f32,
        muted: bool,
    ) -> Result<Self, String> {
        let epoch = MEDIA_GEN.fetch_add(1, Relaxed);
        let video_hwnd = if is_video {
            ensure_video_class();
            let inst = GetModuleHandleW(ptr::null());
            let cls = crate::w("RxQuickLookVideo");
            CreateWindowExW(
                0,
                cls.as_ptr(),
                ptr::null(),
                WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS,
                video_rect.left,
                video_rect.top,
                (video_rect.right - video_rect.left).max(1),
                (video_rect.bottom - video_rect.top).max(1),
                owner_hwnd,
                ptr::null_mut(),
                inst,
                ptr::null(),
            )
        } else {
            ptr::null_mut()
        };

        let cb: IMFPMediaPlayerCallback = Callback { target_hwnd: owner_hwnd as isize, epoch }.into();
        let mut player: Option<IMFPMediaPlayer> = None;
        let hr = MFPCreateMediaPlayer(
            PCWSTR::null(),
            false,
            MFP_CREATION_OPTIONS(0),
            &cb,
            if video_hwnd.is_null() { None } else { Some(WinHwnd(video_hwnd.cast())) },
            Some(&mut player),
        );
        let player = match hr.and_then(|()| player.ok_or_else(|| windows::core::Error::from_hresult(windows::core::HRESULT(-1)))) {
            Ok(p) => p,
            Err(e) => {
                if !video_hwnd.is_null() {
                    DestroyWindow(video_hwnd);
                }
                return Err(e.to_string());
            }
        };

        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let wide = crate::jobs::long_path(&abs);
        // MFPlay does not like the \\?\ verbatim prefix for regular paths under MAX_PATH; long_path only adds it when needed.
        if let Err(e) = player.CreateMediaItemFromURL(PCWSTR(wide.as_ptr()), false, 0, None) {
            let _ = player.Shutdown();
            if !video_hwnd.is_null() {
                DestroyWindow(video_hwnd);
            }
            return Err(e.to_string());
        }

        Ok(Self {
            player,
            video_hwnd,
            epoch,
            is_video,
            ready: false,
            playing: false,
            ended: false,
            duration_secs: 0.0,
            muted,
            volume: volume.clamp(0.0, 1.0),
        })
    }

    pub(crate) unsafe fn on_event(&mut self, ev: MediaEvent) -> Result<(), String> {
        if ev.epoch != self.epoch {
            return Ok(());
        }
        match ev.kind {
            MediaEventKind::ItemCreated => {
                if let Some(item) = ev.item {
                    self.player.SetMediaItem(&item).map_err(|e| e.to_string())?;
                }
            }
            MediaEventKind::ItemReady => {
                self.ready = true;
                self.ended = false;
                if let Ok(mut pv) = self.player.GetDuration(&MFP_POSITIONTYPE_100NS) {
                    if let Some(ticks) = propvar_i64(&mut pv) {
                        self.duration_secs = (ticks.max(0) as f64) / TICKS_PER_SEC;
                    }
                }
                let _ = self.player.SetVolume(self.volume);
                let _ = self.player.SetMute(self.muted);
                let _ = self.player.Play();
                self.playing = true;
                if self.is_video {
                    let _ = self.player.UpdateVideo();
                }
            }
            MediaEventKind::Ended => {
                self.playing = false;
                self.ended = true;
            }
            MediaEventKind::Error(code) => {
                return Err(format!("Media Foundation error 0x{:08X}", code as u32));
            }
        }
        Ok(())
    }

    pub(crate) unsafe fn toggle_play(&mut self) {
        if !self.ready {
            return;
        }
        if self.ended {
            self.seek_secs(0.0);
            let _ = self.player.Play();
            self.playing = true;
            self.ended = false;
            return;
        }
        let state = self.player.GetState().ok();
        if state == Some(MFP_MEDIAPLAYER_STATE_PLAYING) || (state.is_none() && self.playing) {
            let _ = self.player.Pause();
            self.playing = false;
        } else {
            let _ = self.player.Play();
            self.playing = true;
        }
    }

    pub(crate) unsafe fn position_secs(&mut self) -> f64 {
        if !self.ready {
            return 0.0;
        }
        if let Ok(st) = self.player.GetState() {
            if st == MFP_MEDIAPLAYER_STATE_PLAYING {
                self.playing = true;
                self.ended = false;
            } else if st == MFP_MEDIAPLAYER_STATE_PAUSED {
                self.playing = false;
            }
        }
        if self.ended {
            return self.duration_secs;
        }
        self.player
            .GetPosition(&MFP_POSITIONTYPE_100NS)
            .ok()
            .and_then(|mut pv| propvar_i64(&mut pv))
            .map_or(0.0, |t| ((t.max(0) as f64) / TICKS_PER_SEC).min(self.duration_secs.max(0.0)))
    }

    pub(crate) unsafe fn seek_secs(&mut self, secs: f64) {
        if !self.ready {
            return;
        }
        let clamped = if self.duration_secs > 0.0 { secs.clamp(0.0, self.duration_secs) } else { secs.max(0.0) };
        let ticks = (clamped * TICKS_PER_SEC).round() as i64;
        let pv = propvar_from_i64(ticks);
        let _ = self.player.SetPosition(&MFP_POSITIONTYPE_100NS, &pv);
        self.ended = false;
        if self.is_video {
            let _ = self.player.UpdateVideo();
        }
    }

    pub(crate) unsafe fn seek_relative(&mut self, delta: f64) {
        let cur = self.position_secs();
        self.seek_secs(cur + delta);
    }

    pub(crate) unsafe fn set_volume(&mut self, vol: f32) {
        self.volume = vol.clamp(0.0, 1.0);
        if self.volume > 0.0 {
            self.muted = false;
            let _ = self.player.SetMute(false);
        }
        let _ = self.player.SetVolume(self.volume);
    }

    pub(crate) unsafe fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        let _ = self.player.SetMute(self.muted);
    }

    pub(crate) unsafe fn resize_video(&self, r: RECT) {
        if !self.video_hwnd.is_null() {
            MoveWindow(self.video_hwnd, r.left, r.top, (r.right - r.left).max(1), (r.bottom - r.top).max(1), 1);
            let _ = self.player.UpdateVideo();
            InvalidateRect(self.video_hwnd, ptr::null(), 0);
        }
    }

    pub(crate) unsafe fn update_video(&self) {
        if self.is_video && self.ready {
            let _ = self.player.UpdateVideo();
        }
    }

    pub(crate) unsafe fn shutdown(self) {
        let _ = self.player.Shutdown();
        if !self.video_hwnd.is_null() {
            DestroyWindow(self.video_hwnd);
        }
    }
}

/// Formats seconds as `m:ss` or `h:mm:ss` for the Quick Look media timeline.
pub(crate) fn format_time(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::format_time;

    #[test]
    fn media_time_formats_cleanly() {
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(9.4), "0:09");
        assert_eq!(format_time(125.0), "2:05");
        assert_eq!(format_time(3661.0), "1:01:01");
    }
}
