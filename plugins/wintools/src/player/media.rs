use super::playlist::{after_end, folder_of, is_media, is_video, m3u, neighbour, srt, tick_repaints};
use windows_sys::Win32::Graphics::Gdi::InvalidateRect;
use super::layout::layout;
use super::state::*;
use crate::gui::*;
use std::path::{Path, PathBuf};
use std::time::Instant;
use windows::{
    Win32::{
        Media::MediaFoundation::*,
        System::Com::StructuredStorage::PROPVARIANT,
    },
    core::{GUID, PCWSTR},
};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use winrust_common::{t, tf};
pub(super) type MFPCreateMediaPlayerFn = unsafe extern "system" fn(
    windows::core::PCWSTR,
    windows::core::BOOL,
    MFP_CREATION_OPTIONS,
    *mut std::ffi::c_void,
    windows::Win32::Foundation::HWND,
    *mut *mut std::ffi::c_void,
) -> windows::core::HRESULT;
/// Media Foundation's player is missing on WinPE and Server Core without the feature. The exe does not import mfplay.dll
/// at all: MFPCreateMediaPlayer is resolved on first use, so every other tool in wintools starts without it.
pub(super) fn mfplay_create() -> Option<MFPCreateMediaPlayerFn> {
    pub(super) static FN: std::sync::OnceLock<Option<MFPCreateMediaPlayerFn>> = std::sync::OnceLock::new();
    *FN.get_or_init(|| unsafe {
        let h = LoadLibraryExW(w("mfplay.dll").as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if h.is_null() {
            return None;
        }
        let p = GetProcAddress(h, c"MFPCreateMediaPlayer".as_ptr() as *const u8)?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, MFPCreateMediaPlayerFn>(p))
    })
}
pub(super) fn no_mfplay() -> &'static str {
    t!("Медиаплеер недоступен: в этой системе нет Media Foundation (mfplay.dll)", "The player is unavailable: this system has no Media Foundation (mfplay.dll)", ar: "المشغّل غير متوفر: لا يوجد في هذا النظام Media Foundation (mfplay.dll)", ja: "プレーヤーを使用できません: このシステムには Media Foundation (mfplay.dll) がありません", zh: "播放器不可用：此系统没有 Media Foundation (mfplay.dll)", es: "El reproductor no está disponible: este sistema no tiene Media Foundation (mfplay.dll)", tw: "播放器無法使用：此系統沒有 Media Foundation (mfplay.dll)", ko: "플레이어를 사용할 수 없습니다. 이 시스템에 Media Foundation(mfplay.dll)이 없습니다", uk: "Медіаплеєр недоступний: у цій системі немає Media Foundation (mfplay.dll)", fr: "Le lecteur n’est pas disponible : ce système n’a pas Media Foundation (mfplay.dll)", de: "Der Player ist nicht verfügbar: Media Foundation (mfplay.dll) fehlt auf diesem System", tr: "Oynatıcı kullanılamıyor: bu sistemde Media Foundation (mfplay.dll) yok", pl: "Odtwarzacz jest niedostępny: ten system nie ma Media Foundation (mfplay.dll)")
}
fn open(h: HWND, track: Track) {
    let Some(create) = mfplay_create() else {
        return info(h, no_mfplay());
    };
    let p = &track.path;
    if let Some(old) = PLAYER.take() {
        let _ = unsafe { old.Shutdown() };
    }
    let url = w(&p.display().to_string());
    let mut raw: *mut std::ffi::c_void = std::ptr::null_mut();
    let r = unsafe { create(PCWSTR(url.as_ptr()), true.into(), MFP_OPTION_NONE, std::ptr::null_mut(), windows::Win32::Foundation::HWND(SCREEN_HWND.get() as *mut std::ffi::c_void), &mut raw) };
    let new: Option<IMFPMediaPlayer> = (!raw.is_null()).then(|| unsafe { windows::core::Interface::from_raw(raw) });
    if let Err(e) = r.ok() {
        SCREEN.with_borrow_mut(|s| *s = ScreenKind::Empty);
        if SCREEN_HWND.get() != 0 {
            unsafe { InvalidateRect(SCREEN_HWND.get() as HWND, std::ptr::null(), 0) };
        }
        return info(h, &format!("{}: {e}", p.display()));
    }
    if let Some(n) = &new {
        if volume() > 0.001 {
            let _ = unsafe { n.SetVolume(0.0) };
            FADE_GAIN.set(0.0);
            FADE.set(FadeState::WaitStart);
            unsafe { SetTimer(h, FADE_TIMER_ID, FADE_TICK_MS, None) };
        } else {
            let _ = unsafe { n.SetVolume(volume()) };
            FADE_GAIN.set(1.0);
            FADE.set(FadeState::Idle);
        }
    }
    PLAYER.set(new);
    PLAYED.set(false);
    if RATE.get() != 1.0 {
        set_rate(RATE.get());
    }
    set_current(&track);
    if CURRENT.get().is_none() {
        set_list(folder_of(p));
    }
    let at = CURRENT.get();
    let kind = if is_video(p) {
        ScreenKind::Video
    } else {
        let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let total = LIST.with_borrow(Vec::len);
        let ext = p.extension().map(|e| e.to_string_lossy().to_uppercase()).unwrap_or_default();
        let sub = if total > 1 { format!("{} / {}", at.unwrap_or(0) + 1, total) } else { ext };
        ScreenKind::Audio(name, sub)
    };
    SCREEN.with_borrow_mut(|s| *s = kind);
    if SCREEN_HWND.get() != 0 {
        unsafe { InvalidateRect(SCREEN_HWND.get() as HWND, std::ptr::null(), 0) };
    }
    load_subs(h, &p.with_extension("srt"));
    set_text(h, &format!("{} — {}", p.file_name().unwrap_or_default().to_string_lossy(), t!("Плеер", "Player", ar: "المشغّل", tw: "媒體播放器", uk: "Плеєр", es: "Reproductor", fr: "Lecteur", de: "Player", tr: "Oynatıcı", pl: "Odtwarzacz")));
    WAIT.set(1);
}

pub(super) fn open_row(h: HWND, i: usize) {
    if let Some(track) = Track::row(i) {
        open(h, track);
    }
}

pub(super) fn step(h: HWND, by: isize) {
    let Some(cur) = CURRENT.get() else { return };
    if let Some(next) = neighbour(LIST.with_borrow(Vec::len), cur, by) {
        open_row(h, next);
    }
}

pub(super) fn read_text(p: &Path) -> Option<String> {
    let small = std::fs::metadata(p).is_ok_and(|m| m.len() < 4 << 20);
    small.then(|| std::fs::read(p).ok()).flatten().and_then(|b| crate::notepad::decode(&b)).map(|d| d.0)
}

pub(super) fn load_subs(h: HWND, p: &Path) {
    let cues = read_text(p).map(|t| srt(&t)).unwrap_or_default();
    SUBS.set(cues);
    SUB_LINE.with_borrow_mut(|s| s.clear());
    layout(h);
}

/// Several files make a playlist of their own; one .m3u is read as a list; one file brings its folder.
pub(super) fn open_all(h: HWND, mut files: Vec<PathBuf>) {
    // subtitles dropped on a film belong to it
    if files.len() == 1 && files[0].extension().is_some_and(|e| e.eq_ignore_ascii_case("srt")) && PLAYER.with_borrow(Option::is_some) {
        return load_subs(h, &files[0]);
    }
    if files.len() > 1 {
        files.retain(|f| is_media(f)); // a whole album comes with its cover and texts
        if files.is_empty() { return; }
    }
    if files.len() == 1 && files[0].extension().is_some_and(|e| e.eq_ignore_ascii_case("m3u") || e.eq_ignore_ascii_case("m3u8")) {
        let dir = files[0].parent().map(Path::to_path_buf).unwrap_or_default();
        files = read_text(&files[0]).map(|t| m3u(&t, &dir)).unwrap_or_default();
        files.retain(|f| is_media(f));
        if files.is_empty() {
            return info(h, t!("В списке нет файлов", "The list has no files", ar: "لا توجد ملفات في القائمة", tw: "播放清單中沒有檔案", uk: "У списку немає файлів", es: "La lista no tiene archivos", fr: "La liste ne contient aucun fichier", de: "Die Liste enthält keine Dateien", tr: "Listede dosya yok", pl: "Na liście nie ma plików"));
        }
    } else if files.len() < 2 {
        set_list(vec![]);
        if let Some(track) = files.pop().and_then(Track::file) {
            open(h, track);
        }
        return;
    }
    set_list(files);
    open_row(h, 0);
}

pub(super) fn save_list(h: HWND) {
    let Some(mut to) = save_file(h, "", "*.m3u8|*.m3u8|") else { return };
    if to.extension().is_none() {
        to.set_extension("m3u8");
    }
    let body: String = LIST.with_borrow(|l| l.iter().map(|f| format!("{}\r\n", f.display())).collect());
    if let Err(e) = crate::notepad::write_atomic(&to, body.as_bytes()) {
        info(h, &format!("{}: {e}", to.display()));
    }
}

pub(super) fn set_rate(rate: f32) {
    RATE.set(rate);
    if let Some(p) = player() {
        let _ = unsafe { p.SetRate(rate) };
    }
}

pub(super) fn state(p: &IMFPMediaPlayer) -> MFP_MEDIAPLAYER_STATE {
    unsafe { p.GetState() }.unwrap_or(MFP_MEDIAPLAYER_STATE_EMPTY)
}

pub(super) fn toggle(h: HWND) {
    let Some(p) = player() else { return };
    let now = Instant::now();
    // Clicking Play/Pause mid-PauseRelease smoothly reverses back up without pausing audio.
    if matches!(FADE.get(), FadeState::PauseRelease { .. }) {
        FADE.set(FadeState::Attack { from_gain: FADE_GAIN.get(), started: now });
        PLAYING.set(true);
        PENDING.set(6);
        unsafe { SetTimer(h, FADE_TIMER_ID, FADE_TICK_MS, None) };
        redraw(h);
        return;
    }
    let playing = PLAYING.get();
    if playing {
        PLAYING.set(false);
        PENDING.set(6);
        if volume() > 0.001 {
            FADE.set(FadeState::PauseRelease { from_gain: FADE_GAIN.get(), started: now, zero_held: false });
            unsafe { SetTimer(h, FADE_TIMER_ID, FADE_TICK_MS, None) };
        } else {
            unsafe { let _ = p.Pause(); }
        }
    } else {
        PLAYING.set(true);
        PENDING.set(6);
        if volume() > 0.001 {
            FADE_GAIN.set(0.0);
            FADE.set(FadeState::Attack { from_gain: 0.0, started: now });
            unsafe {
                let _ = p.SetVolume(0.0);
                let _ = p.Play();
                SetTimer(h, FADE_TIMER_ID, FADE_TICK_MS, None);
            }
        } else {
            unsafe { let _ = p.Play(); }
        }
    }
    redraw(h);
}

/// Smoothly fades down to silence while the user drags the seek bar.
pub(super) fn begin_scrub(h: HWND, f: f32) {
    let f = f.clamp(0.0, 1.0);
    PROG.set(f);
    let len = DUR.get();
    if len > 0 {
        POS.set((len as f64 * f as f64) as i64);
    }
    if !PLAYING.get() || volume() <= 0.001 || player().is_none() {
        return;
    }
    let now = Instant::now();
    let already_silent = matches!(FADE.get(), FadeState::SeekSettle { .. } | FadeState::ScrubSilent { silenced: true, .. });
    if already_silent {
        FADE_GAIN.set(0.0);
        FADE.set(FadeState::ScrubSilent { target: f, from_gain: 0.0, started: now, silenced: true, zero_held: true });
    } else {
        FADE.set(FadeState::ScrubSilent { target: f, from_gain: FADE_GAIN.get(), started: now, silenced: false, zero_held: false });
        unsafe { SetTimer(h, FADE_TIMER_ID, FADE_TICK_MS, None) };
    }
}

pub(super) fn update_scrub(f: f32) {
    let f = f.clamp(0.0, 1.0);
    PROG.set(f);
    let len = DUR.get();
    if len > 0 {
        POS.set((len as f64 * f as f64) as i64);
    }
    if let FadeState::ScrubSilent { from_gain, started, silenced, zero_held, .. } = FADE.get() {
        FADE.set(FadeState::ScrubSilent { target: f, from_gain, started, silenced, zero_held });
    }
}

pub(super) fn cancel_scrub(h: HWND) {
    if matches!(FADE.get(), FadeState::ScrubSilent { .. }) {
        FADE.set(FadeState::Attack { from_gain: FADE_GAIN.get(), started: Instant::now() });
        unsafe { SetTimer(h, FADE_TIMER_ID, FADE_TICK_MS, None) };
    }
}

fn apply_position_now(f: f32) {
    let f = f.clamp(0.0, 1.0);
    PROG.set(f);
    let len = DUR.get();
    // Leave a 50ms margin before exact EOF so decoders never choke on seeking to the final byte.
    let max_pos = (len - TICKS / 20).max(0);
    let to = ((len as f64 * f as f64) as i64).clamp(0, max_pos);
    POS.set(to);
    if let Some(p) = player() && len > 0 {
        let _ = unsafe { p.SetPosition(&MFP_POSITIONTYPE_100NS, &PROPVARIANT::from(to)) };
    }
}

/// Advances the 150 ms smooth audio release/attack envelope timer (`FADE_TIMER_ID`).
pub(super) fn fade_tick(h: HWND) {
    let Some(p) = player() else {
        FADE.set(FadeState::Idle);
        FADE_GAIN.set(1.0);
        unsafe { KillTimer(h, FADE_TIMER_ID) };
        return;
    };
    let now = Instant::now();
    let target_v = volume();
    match FADE.get() {
        FadeState::Idle => {
            unsafe { KillTimer(h, FADE_TIMER_ID) };
        }
        FadeState::WaitStart => {
            if state(&p) == MFP_MEDIAPLAYER_STATE_PLAYING {
                FADE_GAIN.set(0.0);
                FADE.set(FadeState::Attack { from_gain: 0.0, started: now });
            } else {
                unsafe { let _ = p.SetVolume(0.0); }
            }
        }
        FadeState::SeekRelease { target, from_gain, started, zero_held } => {
            let elapsed = now.saturating_duration_since(started).as_secs_f32() * 1000.0;
            if elapsed < FADE_RELEASE_MS {
                let g = release_gain(from_gain, elapsed, FADE_RELEASE_MS);
                FADE_GAIN.set(g);
                unsafe { let _ = p.SetVolume(target_v * g); }
            } else if !zero_held {
                FADE_GAIN.set(0.0);
                FADE.set(FadeState::SeekRelease { target, from_gain, started, zero_held: true });
                unsafe { let _ = p.SetVolume(0.0); }
            } else {
                FADE_GAIN.set(0.0);
                apply_position_now(target);
                FADE.set(FadeState::SeekSettle { started: now });
            }
        }
        FadeState::ScrubSilent { target, from_gain, started, silenced, zero_held } => {
            if silenced {
                unsafe { KillTimer(h, FADE_TIMER_ID) };
                return;
            }
            let elapsed = now.saturating_duration_since(started).as_secs_f32() * 1000.0;
            if elapsed < FADE_RELEASE_MS {
                let g = release_gain(from_gain, elapsed, FADE_RELEASE_MS);
                FADE_GAIN.set(g);
                unsafe { let _ = p.SetVolume(target_v * g); }
            } else if !zero_held {
                FADE_GAIN.set(0.0);
                FADE.set(FadeState::ScrubSilent { target, from_gain, started, silenced: false, zero_held: true });
                unsafe { let _ = p.SetVolume(0.0); }
            } else {
                FADE_GAIN.set(0.0);
                FADE.set(FadeState::ScrubSilent { target, from_gain, started, silenced: true, zero_held: true });
                unsafe { KillTimer(h, FADE_TIMER_ID) };
            }
        }
        FadeState::SeekSettle { started } => {
            FADE_GAIN.set(0.0);
            unsafe { let _ = p.SetVolume(0.0); }
            if now.saturating_duration_since(started).as_millis() >= FADE_SEEK_SETTLE_MS {
                FADE.set(FadeState::Attack { from_gain: 0.0, started: now });
            }
        }
        FadeState::Attack { from_gain, started } => {
            let elapsed = now.saturating_duration_since(started).as_secs_f32() * 1000.0;
            let g = attack_gain(from_gain, elapsed, FADE_ATTACK_MS);
            FADE_GAIN.set(g);
            unsafe { let _ = p.SetVolume(target_v * g); }
            if g >= 0.999 || target_v <= 0.001 {
                FADE_GAIN.set(1.0);
                FADE.set(FadeState::Idle);
                unsafe { KillTimer(h, FADE_TIMER_ID) };
            }
        }
        FadeState::PauseRelease { from_gain, started, zero_held } => {
            let elapsed = now.saturating_duration_since(started).as_secs_f32() * 1000.0;
            if elapsed < FADE_RELEASE_MS {
                let g = release_gain(from_gain, elapsed, FADE_RELEASE_MS);
                FADE_GAIN.set(g);
                unsafe { let _ = p.SetVolume(target_v * g); }
            } else if !zero_held {
                FADE_GAIN.set(0.0);
                FADE.set(FadeState::PauseRelease { from_gain, started, zero_held: true });
                unsafe { let _ = p.SetVolume(0.0); }
            } else {
                FADE_GAIN.set(0.0);
                FADE.set(FadeState::Idle);
                unsafe {
                    KillTimer(h, FADE_TIMER_ID);
                    let _ = p.Pause();
                    let _ = p.SetVolume(target_v);
                }
            }
        }
    }
}

pub(super) fn time(get: windows::core::Result<PROPVARIANT>) -> i64 {
    get.ok().and_then(|v| i64::try_from(&v).ok()).unwrap_or(0)
}

pub(super) fn position_and_duration(p: &IMFPMediaPlayer) -> (i64, i64) {
    let t100ns: *const GUID = &MFP_POSITIONTYPE_100NS;
    unsafe { (time(p.GetPosition(t100ns)), time(p.GetDuration(t100ns))) }
}

/// While a film plays, Windows neither turns the screen off nor goes to sleep. It holds for this thread until it is taken back.
fn keep_awake(on: bool) {
    use windows_sys::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
    if AWAKE.replace(on) != on {
        unsafe { SetThreadExecutionState(ES_CONTINUOUS | if on { ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED } else { 0 }) };
    }
}

/// The pointer at `now`: how many ticks it has rested there.
pub(super) fn rested((at, ticks): ((i32, i32), u32), now: (i32, i32)) -> ((i32, i32), u32) {
    (now, if at == now { ticks.saturating_add(1) } else { 0 })
}

/// In full screen a pointer that rests for 3 s goes away; the next move brings it back (`WM_SETCURSOR`).
fn hide_resting_pointer(h: HWND) {
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut pt);
        let rest = rested(REST.get(), (pt.x, pt.y));
        REST.set(rest);
        if FULL.get().is_some() && rest.1 >= 12 && [h, SCREEN_HWND.get() as HWND].contains(&WindowFromPoint(pt)) {
            SetCursor(std::ptr::null_mut());
        }
    }
}

pub(super) fn tick(h: HWND) {
    hide_resting_pointer(h);
    let Some(p) = player() else { return keep_awake(false) };
    let (pos, len) = position_and_duration(&p);
    let seek_drag = UI.with_borrow(|u| u.drag == Some(Part::Seek));
    let line = SUBS.with_borrow(|s| s.iter().find(|c| c.0 <= pos && pos < c.1).map(|c| c.2.clone()).unwrap_or_default());
    let sub_changed = SUB_LINE.with_borrow_mut(|cur| {
        if *cur != line {
            *cur = line;
            true
        } else {
            false
        }
    });
    POS.set(pos);
    DUR.set(len);
    if len > 0 && !seek_drag && !matches!(FADE.get(), FadeState::SeekRelease { .. } | FadeState::ScrubSilent { .. } | FadeState::SeekSettle { .. }) {
        PROG.set((pos as f64 / len as f64).clamp(0.0, 1.0) as f32);
    }
    let st = state(&p);
    PLAYED.set(PLAYED.get() || st == MFP_MEDIAPLAYER_STATE_PLAYING);
    if PENDING.get() > 0 {
        PENDING.set(PENDING.get() - 1);
    } else if !matches!(FADE.get(), FadeState::PauseRelease { .. }) {
        PLAYING.set(st == MFP_MEDIAPLAYER_STATE_PLAYING);
    }
    keep_awake(PLAYING.get() && SCREEN.with_borrow(|s| *s == ScreenKind::Video));
    // MFPlay reports a bad file only through a callback; nothing loaded after 5 s means the same
    if WAIT.get() > 0 {
        if state(&p) != MFP_MEDIAPLAYER_STATE_EMPTY || len > 0 {
            WAIT.set(0);
        } else {
            WAIT.set(WAIT.get() + 1);
            if WAIT.get() > 20 {
                WAIT.set(0);
                info(h, &tf!("Не получается воспроизвести этот файл (нет кодека?)", "This file cannot be played (missing codec?)", ar: "لا يمكن تشغيل هذا الملف (برنامج ترميز مفقود؟)", tw: "無法播放此檔案 (是否缺少轉碼器？)", uk: "Не вдається відтворити цей файл (бракує кодека?)", es: "Este archivo no se puede reproducir (¿falta un códec?)", fr: "Impossible de lire ce fichier (codec manquant ?)", de: "Diese Datei kann nicht wiedergegeben werden (fehlt der Codec?)", tr: "Bu dosya oynatılamıyor (codec eksik olabilir)", pl: "Nie można odtworzyć tego pliku (brak kodeka?)"));
            }
        }
    } else if st == MFP_MEDIAPLAYER_STATE_STOPPED && PLAYED.take() {
        // the end: nothing else stops it. MFPlay is back at the beginning by now, so the position says nothing
        let by = after_end(REPEAT.get(), CURRENT.get(), LIST.with_borrow(Vec::len));
        if by == Some(0) {
            if volume() > 0.001 {
                FADE_GAIN.set(0.0);
                FADE.set(FadeState::Attack { from_gain: 0.0, started: Instant::now() });
                unsafe {
                    let _ = p.SetVolume(0.0);
                    let _ = p.Play();
                    SetTimer(h, FADE_TIMER_ID, FADE_TICK_MS, None);
                }
            } else {
                let _ = unsafe { p.Play() };
            }
        } else if let Some(by) = by { step(h, by) }
    }
    if tick_repaints(SHOWN.get(), shown(), len, sub_changed, WAIT.get() > 0) {
        redraw(h);
    }
}

pub(super) fn frac(r: &RECT, x: i32) -> f32 {
    let w = (r.right - r.left).max(1);
    ((x - r.left) as f32 / w as f32).clamp(0.0, 1.0)
}

/// The part of the track, 0..1, that is `seconds` after `pos`, not past the ends; None = nothing to seek in.
pub(super) fn moved(pos: i64, len: i64, seconds: i64) -> Option<f32> {
    (len > 0).then(|| ((pos + seconds * TICKS) as f32 / len as f32).clamp(0.0, 1.0))
}

pub(super) fn seek_by(h: HWND, seconds: i64) {
    if let Some(f) = moved(POS.get(), DUR.get(), seconds) {
        seek_to(h, f);
        redraw(h);
    }
}

pub(super) fn seek_to(h: HWND, f: f32) {
    let f = f.clamp(0.0, 1.0);
    PROG.set(f);
    let len = DUR.get();
    if len > 0 {
        POS.set((len as f64 * f as f64) as i64);
    }
    if len <= 0 || player().is_none() {
        return;
    }
    if !PLAYING.get() || volume() <= 0.001 {
        apply_position_now(f);
        return;
    }
    let now = Instant::now();
    match FADE.get() {
        FadeState::SeekSettle { .. } | FadeState::ScrubSilent { silenced: true, .. } => {
            apply_position_now(f);
            FADE_GAIN.set(0.0);
            FADE.set(FadeState::SeekSettle { started: now });
            unsafe { SetTimer(h, FADE_TIMER_ID, FADE_TICK_MS, None) };
        }
        FadeState::SeekRelease { from_gain, started, zero_held, .. }
        | FadeState::ScrubSilent { from_gain, started, silenced: false, zero_held, .. } => {
            FADE.set(FadeState::SeekRelease { target: f, from_gain, started, zero_held });
            unsafe { SetTimer(h, FADE_TIMER_ID, FADE_TICK_MS, None) };
        }
        _ => {
            FADE.set(FadeState::SeekRelease { target: f, from_gain: FADE_GAIN.get(), started: now, zero_held: false });
            unsafe { SetTimer(h, FADE_TIMER_ID, FADE_TICK_MS, None) };
        }
    }
}

