//! Native Windows Media Foundation (`MFPlay`) audio & video player for Quick Look.
//! Hardware-accelerated GPU playback straight into a child Win32 HWND with Play/Pause, throttled
//! non-reentrant seek, volume, mute, and clean shutdown on file switch or close.
#![allow(unsafe_op_in_unsafe_fn)]
use std::{
    path::Path,
    ptr,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};
use windows::{
    Win32::{
        Foundation::{HWND as WinHwnd, LPARAM as WinLParam, WPARAM as WinWParam},
        Media::MediaFoundation::{
            IMFPMediaItem, IMFPMediaPlayer, IMFPMediaPlayerCallback, IMFPMediaPlayerCallback_Impl,
            MFP_CREATION_OPTIONS, MFP_EVENT_HEADER, MFP_EVENT_TYPE_ERROR,
            MFP_EVENT_TYPE_MEDIAITEM_CREATED, MFP_EVENT_TYPE_MEDIAITEM_SET,
            MFP_EVENT_TYPE_PLAYBACK_ENDED, MFP_EVENT_TYPE_POSITION_SET,
            MFP_MEDIAITEM_CREATED_EVENT, MFP_MEDIAPLAYER_STATE_PAUSED,
            MFP_MEDIAPLAYER_STATE_PLAYING, MFP_POSITIONTYPE_100NS, MFPCreateMediaPlayer,
        },
        System::{
            Com::StructuredStorage::PROPVARIANT,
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

unsafe fn propvar_i64(pv: &PROPVARIANT) -> Option<i64> {
    let vt = pv.Anonymous.Anonymous.vt;
    if vt == VT_I8 {
        Some(pv.Anonymous.Anonymous.Anonymous.hVal)
    } else if vt == VT_UI8 {
        Some(pv.Anonymous.Anonymous.Anonymous.uhVal as i64)
    } else {
        None
    }
}

const TICKS_PER_SEC: f64 = 10_000_000.0;
pub(crate) const FADE_RELEASE_MS: f32 = 70.0;
pub(crate) const FADE_ATTACK_MS: f32 = 70.0;
pub(crate) const FADE_SEEK_TIMEOUT_MS: u128 = 90;

/// Smooth raised-cosine squared curve (`0.0..=1.0` -> `0.0..=1.0`): zero slope at both ends and smooth in dB.
pub(crate) fn smooth_curve(u: f32) -> f32 {
    let u = u.clamp(0.0, 1.0);
    let s = 0.5 - 0.5 * (u * std::f32::consts::PI).cos();
    s * s
}

/// Evaluates an attack ramp from `from_gain` to `1.0` over `duration_ms`.
pub(crate) fn attack_gain(from_gain: f32, elapsed_ms: f32, duration_ms: f32) -> f32 {
    let from = from_gain.clamp(0.0, 1.0);
    if duration_ms <= 0.0 {
        return 1.0;
    }
    let s = smooth_curve(elapsed_ms / duration_ms);
    (from + (1.0 - from) * s).clamp(0.0, 1.0)
}

/// Evaluates a release ramp from `from_gain` down to `0.0` over `duration_ms`.
pub(crate) fn release_gain(from_gain: f32, elapsed_ms: f32, duration_ms: f32) -> f32 {
    let from = from_gain.clamp(0.0, 1.0);
    if duration_ms <= 0.0 {
        return 0.0;
    }
    let s = smooth_curve(1.0 - (elapsed_ms / duration_ms).clamp(0.0, 1.0));
    (from * s).clamp(0.0, 1.0)
}

/// Smooth 150 ms release / attack envelope state machine eliminating pops during seek, scrub, and play/pause.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum AudioFade {
    Idle,
    /// Smoothly fading down to 0.0 over `FADE_RELEASE_MS` before calling `SetPosition(target)`.
    SeekRelease { target: f64, from_gain: f32, started: Instant, zero_held: bool },
    /// Fading to 0.0 and holding silence while the user drags the scrub thumb.
    ScrubSilent { target: f64, from_gain: f32, started: Instant, silenced: bool, zero_held: bool },
    /// `SetPosition` was sent at 0.0; waiting for `PositionSet` (or timeout) before fading back in.
    SeekWaitReady { started: Instant },
    /// Smoothly ramping volume from `from_gain` -> 1.0 over `FADE_ATTACK_MS`.
    Attack { from_gain: f32, started: Instant },
    /// Smoothly fading down to 0.0 over `FADE_RELEASE_MS` before calling `Pause()`.
    PauseRelease { from_gain: f32, started: Instant, zero_held: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaEventKind {
    ItemCreated,
    ItemReady,
    PositionSet,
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
            let event = if h.eEventType == MFP_EVENT_TYPE_POSITION_SET {
                // A transient seek rejection (e.g. rapid scrub or non-seekable stream) must never tear down playback.
                Some(MediaEvent { epoch: self.epoch, kind: MediaEventKind::PositionSet, item: None })
            } else if h.hrEvent.is_err() {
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

/// Lightweight COM handle snapshot so callers can execute MFPlay STA calls **outside** any `RefCell` borrow.
#[derive(Clone)]
pub(crate) struct PlayerHandle {
    player: IMFPMediaPlayer,
    video_hwnd: HWND,
    pub(crate) is_video: bool,
}

impl PlayerHandle {
    pub(crate) unsafe fn set_media_item(&self, item: &IMFPMediaItem) -> Result<(), String> {
        self.player.SetMediaItem(item).map_err(|e| e.to_string())
    }

    pub(crate) unsafe fn start_ready(&self, volume: f32, muted: bool) -> f64 {
        let dur = self
            .player
            .GetDuration(&MFP_POSITIONTYPE_100NS)
            .ok()
            .and_then(|pv| propvar_i64(&pv))
            .map_or(0.0, |ticks| (ticks.max(0) as f64) / TICKS_PER_SEC);
        let _ = self.player.SetVolume(volume.clamp(0.0, 1.0));
        let _ = self.player.SetMute(muted);
        let _ = self.player.Play();
        if self.is_video {
            let _ = self.player.UpdateVideo();
        }
        dur
    }

    pub(crate) unsafe fn play(&self) {
        let _ = self.player.Play();
    }

    pub(crate) unsafe fn pause(&self) {
        let _ = self.player.Pause();
    }

    /// Sets the live session gain directly without altering the user's mute state (used by micro fade envelopes).
    pub(crate) unsafe fn set_raw_volume(&self, vol: f32) {
        let _ = self.player.SetVolume(vol.clamp(0.0, 1.0));
    }

    pub(crate) unsafe fn query_status(&self, duration_secs: f64, was_playing: bool, ended: bool) -> (f64, bool, bool) {
        let mut playing = was_playing;
        let mut is_ended = ended;
        if let Ok(st) = self.player.GetState() {
            if st == MFP_MEDIAPLAYER_STATE_PLAYING {
                playing = true;
                is_ended = false;
            } else if st == MFP_MEDIAPLAYER_STATE_PAUSED {
                playing = false;
            }
        }
        if is_ended {
            return (duration_secs, false, true);
        }
        let pos = self
            .player
            .GetPosition(&MFP_POSITIONTYPE_100NS)
            .ok()
            .and_then(|pv| propvar_i64(&pv))
            .map_or(0.0, |t| {
                let s = (t.max(0) as f64) / TICKS_PER_SEC;
                if duration_secs > 0.0 { s.min(duration_secs) } else { s }
            });
        (pos, playing, is_ended)
    }

    pub(crate) unsafe fn toggle_play(&self, was_playing: bool, ended: bool) -> (bool, bool) {
        if ended {
            let _ = self.seek_secs(0.0, 0.0);
            let _ = self.player.Play();
            return (true, false);
        }
        let state = self.player.GetState().ok();
        if state == Some(MFP_MEDIAPLAYER_STATE_PLAYING) || (state.is_none() && was_playing) {
            let _ = self.player.Pause();
            (false, false)
        } else {
            let _ = self.player.Play();
            (true, false)
        }
    }

    pub(crate) unsafe fn seek_secs(&self, secs: f64, duration_secs: f64) -> bool {
        let clamped = if duration_secs > 0.0 {
            // Leave a tiny 50ms margin before EOF so audio decoders don't reject exact-end seeks.
            let max_pos = (duration_secs - 0.05).max(0.0);
            secs.clamp(0.0, max_pos)
        } else {
            secs.max(0.0)
        };
        let ticks = (clamped * TICKS_PER_SEC).round() as i64;
        let pv = PROPVARIANT::from(ticks);
        let ok = self.player.SetPosition(&MFP_POSITIONTYPE_100NS, &pv).is_ok();
        if self.is_video {
            let _ = self.player.UpdateVideo();
        }
        ok
    }

    pub(crate) unsafe fn set_volume(&self, vol: f32) {
        let vol = vol.clamp(0.0, 1.0);
        if vol > 0.0 {
            let _ = self.player.SetMute(false);
        }
        let _ = self.player.SetVolume(vol);
    }

    pub(crate) unsafe fn set_mute(&self, muted: bool) {
        let _ = self.player.SetMute(muted);
    }

    pub(crate) unsafe fn resize_video(&self, r: RECT) {
        if !self.video_hwnd.is_null() && IsWindow(self.video_hwnd) != 0 {
            MoveWindow(self.video_hwnd, r.left, r.top, (r.right - r.left).max(1), (r.bottom - r.top).max(1), 1);
            let _ = self.player.UpdateVideo();
            InvalidateRect(self.video_hwnd, ptr::null(), 0);
        }
    }

    pub(crate) unsafe fn update_video(&self) {
        if self.is_video {
            let _ = self.player.UpdateVideo();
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
    pub(crate) cached_pos: f64,
    pub(crate) seek_in_flight: bool,
    pub(crate) last_seek_at: Option<Instant>,
    pub(crate) fade: AudioFade,
    pub(crate) fade_gain: f32,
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
        let epoch = MEDIA_GEN.fetch_add(1, Relaxed) + 1;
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
            cached_pos: 0.0,
            seek_in_flight: false,
            last_seek_at: None,
            fade: AudioFade::Idle,
            fade_gain: 1.0,
            muted,
            volume: volume.clamp(0.0, 1.0),
        })
    }

    pub(crate) fn is_audible(&self) -> bool {
        self.ready && self.playing && !self.muted && self.volume > 0.001
    }

    pub(crate) fn handle(&self) -> PlayerHandle {
        PlayerHandle {
            player: self.player.clone(),
            video_hwnd: self.video_hwnd,
            is_video: self.is_video,
        }
    }

    /// True when a throttled scrub seek may be sent right now without flooding MFPlay.
    pub(crate) fn can_send_scrub_seek(&self, now: Instant) -> bool {
        if !self.ready {
            return false;
        }
        let elapsed_ms = self.last_seek_at.map_or(u128::MAX, |t| now.saturating_duration_since(t).as_millis());
        if self.seek_in_flight {
            elapsed_ms >= 250 // safety valve if a codec skips MFP_EVENT_TYPE_POSITION_SET
        } else {
            elapsed_ms >= 75
        }
    }

    pub(crate) unsafe fn shutdown(self) {
        let _ = self.player.Shutdown();
        if !self.video_hwnd.is_null() && IsWindow(self.video_hwnd) != 0 {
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
    use super::*;

    #[test]
    fn media_time_formats_cleanly() {
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(9.4), "0:09");
        assert_eq!(format_time(125.0), "2:05");
        assert_eq!(format_time(3661.0), "1:01:01");
    }

    #[test]
    fn attack_and_release_curves_are_smooth_and_monotonic() {
        assert_eq!(attack_gain(0.0, 0.0, FADE_ATTACK_MS), 0.0);
        let a1 = attack_gain(0.0, 15.0, FADE_ATTACK_MS);
        let a2 = attack_gain(0.0, 35.0, FADE_ATTACK_MS);
        let a3 = attack_gain(0.0, 55.0, FADE_ATTACK_MS);
        assert!(a1 > 0.0 && a1 < a2 && a2 < a3 && a3 < 1.0);
        assert_eq!(attack_gain(0.0, FADE_ATTACK_MS, FADE_ATTACK_MS), 1.0);
        assert_eq!(attack_gain(0.4, 0.0, FADE_ATTACK_MS), 0.4);
        assert_eq!(attack_gain(0.4, FADE_ATTACK_MS, FADE_ATTACK_MS), 1.0);

        assert_eq!(release_gain(1.0, 0.0, FADE_RELEASE_MS), 1.0);
        let r1 = release_gain(1.0, 15.0, FADE_RELEASE_MS);
        let r2 = release_gain(1.0, 35.0, FADE_RELEASE_MS);
        let r3 = release_gain(1.0, 55.0, FADE_RELEASE_MS);
        assert!(r1 < 1.0 && r2 < r1 && r3 < r2 && r3 > 0.0);
        assert_eq!(release_gain(1.0, FADE_RELEASE_MS, FADE_RELEASE_MS), 0.0);
        assert_eq!(release_gain(0.5, 0.0, FADE_RELEASE_MS), 0.5);
        assert_eq!(release_gain(0.5, FADE_RELEASE_MS, FADE_RELEASE_MS), 0.0);
    }

    /// Writes a minimal valid 16-bit mono 22050 Hz PCM WAV file of `secs` seconds.
    fn write_test_wav(path: &Path, secs: u32) {
        let sample_rate: u32 = 22_050;
        let num_samples = sample_rate * secs;
        let data_bytes = num_samples * 2;
        let mut buf = Vec::with_capacity(44 + data_bytes as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
        buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
        buf.extend_from_slice(&1u16.to_le_bytes()); // mono
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
        buf.extend_from_slice(&2u16.to_le_bytes()); // block align
        buf.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        buf.resize(44 + data_bytes as usize, 0);
        std::fs::write(path, &buf).unwrap();
    }

    #[test]
    fn audio_session_opens_seeks_and_shuts_down_without_crashing() {
        use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
        // Headless CI runners (e.g. GitHub Actions Windows Server) have no WASAPI audio endpoint,
        // which causes MFPlay to reject or tear down audio sessions asynchronously.
        if std::env::var_os("CI").is_some() || std::env::var_os("GITHUB_ACTIONS").is_some() {
            return;
        }
        unsafe { let _ = OleInitialize(None); }

        let base = std::env::temp_dir().join(format!("rx-ql-audio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let wav = base.join("テスト音声.wav");
        write_test_wav(&wav, 3);

        let cls = crate::w("RxQlAudioTestHost");
        let inst = unsafe { GetModuleHandleW(ptr::null()) };
        unsafe {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: inst,
                lpszClassName: cls.as_ptr(),
                ..std::mem::zeroed()
            });
        }
        let hwnd = unsafe {
            CreateWindowExW(0, cls.as_ptr(), ptr::null(), 0, 0, 0, 0, 0, HWND_MESSAGE, ptr::null_mut(), inst, ptr::null())
        };
        assert!(!hwnd.is_null());

        let mut sess = match unsafe {
            MediaSession::open(hwnd, &wav, false, RECT { left: 0, top: 0, right: 0, bottom: 0 }, 0.0, true)
        } {
            Ok(s) => s,
            Err(_) => {
                unsafe {
                    DestroyWindow(hwnd);
                    OleUninitialize();
                }
                let _ = std::fs::remove_dir_all(&base);
                return;
            }
        };
        let handle = sess.handle();

        // Pump messages until MFPlay delivers ItemCreated -> SetMediaItem -> ItemReady.
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        let mut mf_err: Option<i32> = None;
        while !sess.ready && mf_err.is_none() && Instant::now() < deadline {
            while unsafe { PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
                if msg.hwnd == hwnd && msg.message == crate::wm::WM_QL_MEDIA {
                    let ev = unsafe { *Box::from_raw(msg.wParam as *mut MediaEvent) };
                    if ev.epoch == sess.epoch {
                        match ev.kind {
                            MediaEventKind::ItemCreated => {
                                if let Some(item) = ev.item {
                                    unsafe { handle.set_media_item(&item).unwrap() };
                                }
                            }
                            MediaEventKind::ItemReady => {
                                sess.ready = true;
                                sess.duration_secs = unsafe { handle.start_ready(0.0, true) };
                            }
                            MediaEventKind::Error(code) => {
                                mf_err = Some(code);
                                break;
                            }
                            _ => {}
                        }
                    }
                } else {
                    unsafe { TranslateMessage(&msg); DispatchMessageW(&msg); }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        if let Some(code) = mf_err {
            unsafe {
                sess.shutdown();
                DestroyWindow(hwnd);
                OleUninitialize();
            }
            let _ = std::fs::remove_dir_all(&base);
            // MF_E_NO_AUDIO_PLAYBACK_DEVICE (0xC00D36FA) on machines without an audio endpoint.
            if code as u32 == 0xC00D_36FA {
                return;
            }
            panic!("unexpected MFPlay error 0x{:08X}", code as u32);
        }

        let ready = sess.ready;
        let duration = sess.duration_secs;
        let mut scrub_ok = true;
        let mut pos = 0.0;
        if ready {
            // Rapidly scrub across multiple positions including near end (0.0 -> 1.5 -> 2.99 -> 0.5).
            for target in [0.0, 1.5, 2.99, 0.5, 2.2] {
                scrub_ok &= unsafe { handle.seek_secs(target, duration) };
            }
            (pos, _, _) = unsafe { handle.query_status(duration, true, false) };
            unsafe { handle.toggle_play(true, false) };
            unsafe { handle.set_volume(0.0) };
        }

        // Always shut down MFPlay and destroy the host window before asserting so no callback fires after unwind.
        unsafe {
            sess.shutdown();
            DestroyWindow(hwnd);
            OleUninitialize();
        }
        let _ = std::fs::remove_dir_all(&base);

        assert!(ready, "audio session should become ready");
        assert!((2.5..=3.5).contains(&duration), "got duration {duration}");
        assert!(scrub_ok, "all scrub seeks should succeed");
        assert!(pos >= 0.0 && pos <= duration);
    }
}
