//! rust-explorer: reading folders away from the UI thread. A folder of 20,000 files takes 0.1 to 0.8 s, and a disk that has
//! to spin up takes seconds: the window must not freeze for it.

use super::{folder_path, locked, refresh};
use super::poll::View;
use super::load::{load_read, show_folder, show_loading};
use super::rows::rows_sorted_res;
use crate::*;
use std::cell::Cell;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::{Duration, Instant};

/// How long the UI thread waits for a folder: most are read by then and open in one step.
const WAIT: Duration = Duration::from_millis(60);
/// Delay before showing the slow-load progress bar and status message so fast SSD reads never flicker.
const SLOW_UI_DELAY: Duration = Duration::from_millis(120);
/// Elapsed time after which status text switches from "Loading..." to "Waiting for drive response...".
const SLOW_DISK_HINT_AFTER: Duration = Duration::from_secs(2);
/// Main-window timer ID that reveals the slow-load UI after `SLOW_UI_DELAY` and ticks elapsed seconds.
pub(crate) const LOAD_UI_TIMER: usize = 33;

/// What the reader sends back in `WM_ROWS`.
pub(crate) enum Answer {
    Opened(Opened),
    Again(Again),
    Changed(refresh::Changed),
    Gone(View),
    Recent(finding::Recent),
    Found(finding::Found),
    OpenBgTab(PathBuf),
}

/// Where the rows of a folder go: the tab on screen (`trail`: by Back or Forward), a closed tab that comes back, or tab `Tab`,
/// which is shown once they are there. `Start`: the window's first folder, with the row to select; `Front`: the tab in front, whose
/// own rows are not on screen yet.
enum To { Here { trail: bool }, Reopen(Closed), Tab(usize), Start(Option<String>), Front }

/// A folder that was read; `sort`: the order the rows are in. `gone`: there is no such folder any more.
/// `is_file`: user typed/opened an existing regular file path (`go_or_open`), verified off the UI thread.
struct Read {
    dir: PathBuf,
    seen: Option<std::time::SystemTime>,
    sort: (usize, bool),
    rows: Result<Vec<Row>, Option<i32>>,
    gone: bool,
    is_file: bool,
    desktop_ini: Option<auto_view::FolderTemplate>,
}

/// The rows of a folder the user goes to.
pub(crate) struct Opened { request: u32, to: To, read: Read }

/// The rows of the folder on screen, asked for by `reload`. `search`: hits were on screen then, the folder takes their place.
pub(crate) struct Again { request: u32, search: bool, read: Read }

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadKind {
    Nav(u32),
    Reload(u32),
    Net(u32),
}

struct PendingLoad {
    kind: LoadKind,
    dir: PathBuf,
    started: Instant,
    visible: bool,
    blanked: bool,
    prev_dir: Option<PathBuf>,
}

type Then = (u32, Box<dyn FnOnce()>);
thread_local! {
    static OPENED: RefCell<Option<Then>> = const { RefCell::new(None) }; // what follows once the folder with this request is shown
    static RELOADED: RefCell<Vec<Then>> = const { RefCell::new(Vec::new()) }; // the same for the reloads still being read
    static RELOADS: Cell<u32> = const { Cell::new(0) };
    static LOADING: Cell<Option<u32>> = const { Cell::new(None) }; // the request whose folder the empty list is waiting for
    static PENDING_LOAD: RefCell<Option<PendingLoad>> = const { RefCell::new(None) };
}

/// The list is empty because its folder is still being read.
pub(crate) fn loading() -> bool { LOADING.get().is_some() }
/// The list shows a folder's rows now.
pub(super) fn loaded() { LOADING.set(None); }

/// True whenever a background navigation, reload, or network connect is currently in flight.
pub(crate) fn loading_active() -> bool {
    PENDING_LOAD.with_borrow(|p| p.is_some())
}

/// Returns `(target_dir, elapsed)` once the slow-load indicator should be displayed (`>= 120ms`, or immediately on a blanked list).
pub(crate) fn loading_visual() -> Option<(PathBuf, Duration)> {
    PENDING_LOAD.with_borrow(|p| {
        let p = p.as_ref()?;
        p.visible.then(|| (p.dir.clone(), p.started.elapsed()))
    })
}

/// Short readable label for a loading path (`K:\`, `K:\Video`, `K:\…\Deep`, `\\nas\share`, `ネットワーク`).
pub(crate) fn short_loading_target(dir: &Path) -> String {
    if is_network(dir) {
        return ui::network_label().to_string();
    }
    if this_pc(dir) {
        return pc_label().to_string();
    }
    if is_home(dir) {
        return home_label().to_string();
    }
    let s = dir.to_string_lossy();
    let s = s.strip_prefix(r"\\?\UNC\").map(|r| format!(r"\\{r}")).unwrap_or_else(|| {
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
    });
    if s.len() <= 28 {
        return s;
    }
    if let Some(rest) = s.strip_prefix(r"\\") {
        let parts: Vec<&str> = rest.split('\\').filter(|c| !c.is_empty()).collect();
        if parts.len() >= 3 {
            return format!(r"\\{}\{}\…\{}", parts[0], parts[1], parts[parts.len() - 1]);
        }
    }
    let parts: Vec<&str> = s.split('\\').filter(|c| !c.is_empty()).collect();
    if parts.len() >= 3 && parts[0].ends_with(':') {
        return format!(r"{}\…\{}", parts[0], parts[parts.len() - 1]);
    }
    s
}

/// Status-bar message shown while a slow folder/drive load is in progress (None when idle or `< 120ms`).
pub(crate) fn loading_status_text() -> Option<String> {
    let (dir, elapsed) = loading_visual()?;
    let target = short_loading_target(&dir);
    Some(format_loading_status(&target, elapsed))
}

fn format_loading_status(target: &str, elapsed: Duration) -> String {
    use winrust_common::tf;
    if elapsed >= SLOW_DISK_HINT_AFTER {
        let secs = elapsed.as_secs().max(2);
        tf!(
            "Ожидание отклика диска… ({}, {} с)  ·  Esc — отмена",
            "Waiting for drive response… ({}, {}s)  ·  Esc to cancel",
            ja: "ドライブの応答を待っています… ({}、{}秒)  ·  Esc でキャンセル",
            zh: "正在等待驱动器响应… ({}, {}秒)  ·  按 Esc 取消",
            tw: "正在等待磁碟回應… ({}, {}秒)  ·  按 Esc 取消",
            ko: "드라이브 응답 대기 중… ({}, {}초)  ·  Esc로 취소",
            de: "Warten auf Laufwerksantwort… ({}, {}s)  ·  Esc zum Abbrechen",
            fr: "En attente du lecteur… ({}, {}s)  ·  Échap pour annuler",
            es: "Esperando respuesta de la unidad… ({}, {}s)  ·  Esc para cancelar",
            pt: "Aguardando resposta da unidade… ({}, {}s)  ·  Esc para cancelar",
            uk: "Очікування відгуку диска… ({}, {} с)  ·  Esc — скасування",
            pl: "Oczekiwanie na odpowiedź dysku… ({}, {}s)  ·  Esc, aby anulować",
            tr: "Sürücü yanıtı bekleniyor… ({}, {} sn)  ·  İptal için Esc",
            ar: "في انتظار استجابة محرك الأقراص… ({}، {} ث)  ·  Esc للإلغاء",
            target, secs
        )
    } else {
        tf!(
            "Загрузка… ({})  ·  Esc — отмена",
            "Loading… ({})  ·  Esc to cancel",
            ja: "読み込み中… ({})  ·  Esc でキャンセル",
            zh: "正在加载… ({})  ·  按 Esc 取消",
            tw: "正在載入… ({})  ·  按 Esc 取消",
            ko: "불러오는 중… ({})  ·  Esc로 취소",
            de: "Wird geladen… ({})  ·  Esc zum Abbrechen",
            fr: "Chargement… ({})  ·  Échap pour annuler",
            es: "Cargando… ({})  ·  Esc para cancelar",
            pt: "Carregando… ({})  ·  Esc para cancelar",
            uk: "Завантаження… ({})  ·  Esc — скасування",
            pl: "Ładowanie… ({})  ·  Esc, aby anulować",
            tr: "Yükleniyor… ({})  ·  İptal için Esc",
            ar: "جارٍ التحميل… ({})  ·  Esc للإلغاء",
            target
        )
    }
}

/// Primary and secondary lines for the centered empty-list loading state.
pub(crate) fn loading_center_lines() -> (String, Option<String>) {
    use winrust_common::tf;
    let Some((dir, elapsed)) = loading_visual() else {
        let primary = t!(
            "Загрузка…", "Loading…", ja: "読み込み中…", pt: "Carregando…", zh: "正在加载…",
            cs: "Načítání…", es: "Cargando…", de: "Wird geladen…", fr: "Chargement…",
            tr: "Yükleniyor…", tw: "載入中…", ko: "불러오는 중…", uk: "Завантаження…",
            ar: "جارٍ التحميل…", pl: "Ładowanie…"
        ).to_string();
        return (primary, None);
    };
    let primary = if elapsed >= SLOW_DISK_HINT_AFTER {
        let secs = elapsed.as_secs().max(2);
        tf!(
            "Ожидание отклика диска… ({} с)",
            "Waiting for drive response… ({}s)",
            ja: "ドライブの応答を待っています… ({}秒)",
            zh: "正在等待驱动器响应… ({}秒)",
            tw: "正在等待磁碟回應… ({}秒)",
            ko: "드라이브 응답 대기 중… ({}초)",
            de: "Warten auf Laufwerksantwort… ({}s)",
            fr: "En attente du lecteur… ({}s)",
            es: "Esperando respuesta de la unidad… ({}s)",
            pt: "Aguardando resposta da unidade… ({}s)",
            uk: "Очікування відгуку диска… ({} с)",
            pl: "Oczekiwanie na odpowiedź dysku… ({}s)",
            tr: "Sürücü yanıtı bekleniyor… ({} sn)",
            ar: "في انتظار استجابة محرك الأقراص… ({} ث)",
            secs
        )
    } else {
        t!(
            "Загрузка…", "Loading…", ja: "読み込み中…", pt: "Carregando…", zh: "正在加载…",
            cs: "Načítání…", es: "Cargando…", de: "Wird geladen…", fr: "Chargement…",
            tr: "Yükleniyor…", tw: "載入中…", ko: "불러오는 중…", uk: "Завантаження…",
            ar: "جارٍ التحميل…", pl: "Ładowanie…"
        ).to_string()
    };
    let target = short_loading_target(&dir);
    let hint = tf!(
        "{}  ·  Esc — отмена",
        "{}  ·  Esc to cancel",
        ja: "{}  ·  Esc でキャンセル",
        zh: "{}  ·  按 Esc 取消",
        tw: "{}  ·  按 Esc 取消",
        ko: "{}  ·  Esc로 취소",
        de: "{}  ·  Esc zum Abbrechen",
        fr: "{}  ·  Échap pour annuler",
        es: "{}  ·  Esc para cancelar",
        pt: "{}  ·  Esc para cancelar",
        uk: "{}  ·  Esc — скасування",
        pl: "{}  ·  Esc, aby anulować",
        tr: "{}  ·  İptal için Esc",
        ar: "{}  ·  Esc للإلغاء",
        target
    );
    (primary, Some(hint))
}

fn repaint_loading_ui(h: HWND, include_list: bool) {
    if h.is_null() || desk() { return; }
    unsafe {
        ui::status_dirty(h);
        let (tab, list) = ST.with(|c| c.try_borrow().map_or((ptr::null_mut(), ptr::null_mut()), |s| (s.tab, s.list)));
        if !tab.is_null() { InvalidateRect(tab, ptr::null(), 0); }
        if include_list && !list.is_null() { InvalidateRect(list, ptr::null(), 0); }
    }
}

fn begin_pending(
    h: HWND,
    kind: LoadKind,
    dir: PathBuf,
    elapsed_already: Duration,
    immediate_visible: bool,
    blanked: bool,
    prev_dir: Option<PathBuf>,
) {
    if desk() { return; }
    let started = Instant::now().checked_sub(elapsed_already).unwrap_or_else(Instant::now);
    PENDING_LOAD.set(Some(PendingLoad {
        kind,
        dir,
        started,
        visible: immediate_visible,
        blanked,
        prev_dir,
    }));
    if !h.is_null() {
        let first_ms = if immediate_visible {
            500
        } else {
            SLOW_UI_DELAY.saturating_sub(elapsed_already).as_millis().clamp(20, 120) as u32
        };
        unsafe { SetTimer(h, LOAD_UI_TIMER, first_ms, None) };
        if immediate_visible {
            repaint_loading_ui(h, true);
        }
    }
}

fn clear_pending_if(h: HWND, matches: impl FnOnce(LoadKind) -> bool) {
    let was_vis = PENDING_LOAD.with_borrow_mut(|slot| {
        if slot.as_ref().is_some_and(|p| matches(p.kind)) {
            let p = slot.take().unwrap();
            Some(p.visible)
        } else {
            None
        }
    });
    if let Some(vis) = was_vis {
        if !h.is_null() {
            unsafe { KillTimer(h, LOAD_UI_TIMER) };
            if vis {
                repaint_loading_ui(h, false);
            }
        }
    }
}

/// Clears any pending slow-load indicator once a folder finishes rendering.
pub(super) fn clear_pending_on_show(h: HWND) {
    clear_pending_if(h, |_| true);
}

/// Tracks an asynchronous UNC/network connection started by `open_path`.
pub(crate) fn begin_net_loading(h: HWND, request: u32, dir: PathBuf) {
    begin_pending(h, LoadKind::Net(request), dir, Duration::ZERO, false, false, None);
}

/// Clears the slow-load indicator for a finished UNC/network connection.
pub(crate) fn finish_net_loading(h: HWND, request: u32) {
    clear_pending_if(h, |k| k == LoadKind::Net(request));
}

/// Timer tick (`LOAD_UI_TIMER`) that reveals the slow-load bar after `SLOW_UI_DELAY` and updates elapsed seconds.
pub(crate) fn on_load_timer(h: HWND) {
    let action = PENDING_LOAD.with_borrow_mut(|slot| {
        let Some(p) = slot.as_mut() else { return 0u8 };
        let live = match p.kind {
            LoadKind::Nav(req) => wm::NETWORK_NAV.is_live(req) || LOADING.get() == Some(req),
            LoadKind::Net(req) => wm::NETWORK_NAV.is_live(req),
            LoadKind::Reload(req) => RELOADS.get() == req,
        };
        if !live {
            let vis = p.visible;
            *slot = None;
            return if vis { 1 } else { 2 };
        }
        if !p.visible {
            if p.started.elapsed() >= SLOW_UI_DELAY {
                p.visible = true;
                return 3;
            }
            return 4;
        }
        5
    });
    match action {
        0 => if !h.is_null() { unsafe { KillTimer(h, LOAD_UI_TIMER) }; },
        1 => {
            if !h.is_null() { unsafe { KillTimer(h, LOAD_UI_TIMER) }; }
            repaint_loading_ui(h, false);
        }
        2 => if !h.is_null() { unsafe { KillTimer(h, LOAD_UI_TIMER) }; },
        3 => {
            if !h.is_null() { unsafe { SetTimer(h, LOAD_UI_TIMER, 500, None) }; }
            repaint_loading_ui(h, loading());
        }
        4 => {}
        5 => repaint_loading_ui(h, loading()),
        _ => {}
    }
}

/// Cancels an in-flight slow folder/drive load (triggered by `Esc` or clicking the Cancel toolbar button).
/// Returns `true` when an active load was cancelled.
pub(crate) fn cancel_loading(h: HWND) -> bool {
    let Some(p) = PENDING_LOAD.take() else { return false };
    if !h.is_null() {
        unsafe { KillTimer(h, LOAD_UI_TIMER) };
    }
    match p.kind {
        LoadKind::Nav(_) | LoadKind::Net(_) => {
            wm::NETWORK_NAV.bump();
            OPENED.set(None);
            let was_blank = LOADING.take().is_some() || p.blanked;
            repaint_loading_ui(h, was_blank);
            if was_blank && !h.is_null() {
                let fallback = p
                    .prev_dir
                    .filter(|d| !d.as_os_str().is_empty() && *d != p.dir)
                    .unwrap_or_else(|| PathBuf::from(THIS_PC));
                if this_pc(&fallback) || is_home(&fallback) {
                    load(h, fallback);
                } else {
                    go(h, fallback);
                }
            }
        }
        LoadKind::Reload(_) => {
            RELOADS.set(RELOADS.get().wrapping_add(1));
            RELOADED.take();
            repaint_loading_ui(h, false);
        }
    }
    true
}

/// Reads `dir` in its own order; on a worker.
fn read(dir: PathBuf) -> Read {
    read_with(dir, false)
}

/// Reads `dir` on a worker, optionally detecting a regular file target off the UI thread (`allow_file`).
fn read_with(dir: PathBuf, allow_file: bool) -> Read {
    if allow_file
        && dir.is_absolute()
        && !remote(&dir)
        && zipx::split_zip(&dir).is_none()
        && exact::metadata(&dir).is_ok_and(|m| m.is_file())
    {
        return Read { dir, seen: None, sort: (0, true), rows: Err(None), gone: false, is_file: true, desktop_ini: None };
    }
    let (seen, sort) = (changed_at(&dir), folders::for_dir(&dir).0); // the time before the rows: a change in between is not missed
    let rows = rows_sorted_res(&dir, sort);
    let gone = rows.is_err() && refresh::gone(&dir);
    let desktop_ini = if rows.is_ok() { auto_view::precompute_desktop_ini(&dir) } else { None };
    Read { dir, seen, sort, rows, gone, is_file: false, desktop_ini }
}

/// These are read on the UI thread only.
fn ui_only(dir: &PathBuf) -> bool { desk() || this_pc(dir) || unc_server(dir).is_some() || sh::is_portable(dir) }

/// Hands `v` to the waiting `rx`, or to `late` when nobody waits any more. A channel without room: a value is never left in it.
fn hand_over<T>(tx: SyncSender<T>, v: T, late: impl FnOnce(T)) {
    if let Err(e) = tx.send(v) { late(e.0); }
}

/// The value if it comes within `wait`; after that `hand_over` calls its `late`. Err: the worker ended without one.
fn soon<T>(rx: Receiver<T>, wait: std::time::Duration) -> Result<Option<T>, ()> {
    match rx.recv_timeout(wait) {
        Ok(v) => Ok(Some(v)),
        Err(RecvTimeoutError::Timeout) => Ok(None),
        Err(RecvTimeoutError::Disconnected) => Err(()),
    }
}

/// Runs `work` on a worker: its answer if it comes at once, None if it will be posted as WM_ROWS. Err: no worker.
pub(crate) fn on_worker<T: Send + 'static>(h: HWND, work: impl FnOnce() -> T + Send + 'static, answer: fn(T) -> Answer) -> Result<Option<T>, ()> {
    let (hw, (tx, rx)) = (h as isize, sync_channel(0));
    std::thread::Builder::new().spawn(move || hand_over(tx, work(), |v| _ = wm::ROWS.post(hw, answer(v)))).map_err(|_| ())?;
    soon(rx, WAIT)
}

/// Goes to `dir` as the user browses. A plain folder is read on a worker; one that takes long leaves the old folder on screen,
/// usable, until its rows are there. Going elsewhere meanwhile drops it.
pub(crate) fn go(h: HWND, dir: PathBuf) { go_then(h, dir, || ()); }

/// Goes to `dir` or launches it if `dir` turns out to be a regular file (checked on the worker thread, never blocking UI).
pub(crate) fn go_or_open(h: HWND, dir: PathBuf) {
    let dir = folder_path::normalize(dir);
    if is_network(&dir) { return front(h, dir, Box::new(|| ())); }
    let here = || load(h, dir.clone());
    if ui_only(&dir) || dir == cur_dir() { return here(); }
    if open_inner(h, To::Here { trail: NAV.load(Relaxed) }, dir.clone(), true, Box::new(|| ())).is_err() { here(); }
}

/// `go`, and `then` once the folder is on screen.
pub(crate) fn go_then(h: HWND, dir: PathBuf, then: impl FnOnce() + 'static) {
    let dir = folder_path::normalize(dir);
    if is_network(&dir) { return front(h, dir, Box::new(then)); } // Windows looks for computers for seconds: the page says so meanwhile
    let here = |then: Box<dyn FnOnce()>| { load(h, dir.clone()); if cur_dir() == dir { then(); } };
    if ui_only(&dir) || dir == cur_dir() { return here(Box::new(then)); }
    if open(h, To::Here { trail: NAV.load(Relaxed) }, dir.clone(), Box::new(then)).is_err() { here(Box::new(|| ())); } // no thread to be had
}

/// Shows tab `i`, then runs `then`. The tab on screen stays until the other one's folder is read, and if it cannot be read. A folder
/// that is gone gives its nearest parent.
pub(crate) fn go_tab(h: HWND, i: usize, then: impl FnOnce() + 'static) {
    let Some(dir) = ST.with_borrow(|st| st.tabs.get(i).map(|t| t.dir.clone())) else { return };
    let dir = folder_path::normalize(dir);
    if ui_only(&dir) {
        wm::NETWORK_NAV.bump();
        clear_pending_on_show(h);
        if navigate::tab_show(i, || { load(h, dir.clone()); cur_dir() == dir }) { then(); }
        return;
    }
    let _ = open(h, To::Tab(i), dir, Box::new(then));
}

/// Shows the folder the window was started with. Even telling a file from a folder asks the disk, so all of it is done on a
/// worker: the window is up at once.
pub(crate) fn start(h: HWND) {
    let request = wm::NETWORK_NAV.bump();
    let work = move || {
        let (dir, pick) = window_target();
        let dir = folder_path::normalize(dir);
        let read = if ui_only(&dir) {
            Read { dir, seen: None, sort: (0, true), rows: Err(None), gone: false, is_file: false, desktop_ini: None }
        } else {
            read(dir)
        };
        Opened { request, to: To::Start(pick), read }
    };
    match on_worker(h, work, Answer::Opened) {
        Ok(Some(o)) => opened(h, o),
        Ok(None) => {
            let dir = folder_path::normalize(start_path());
            show_loading(h, dir.clone());
            LOADING.set(Some(request));
            begin_pending(h, LoadKind::Nav(request), dir, WAIT, true, true, None);
        }
        Err(()) => load(h, window_target().0),
    }
}

/// Shows `dir` in the tab in front, whose own folder went; then runs `then`. If it takes long, the list is empty until its rows
/// are there. A folder that is gone gives its nearest parent, at worst This PC.
pub(crate) fn front(h: HWND, dir: PathBuf, then: Box<dyn FnOnce()>) {
    let dir = folder_path::normalize(dir);
    if !ui_only(&dir) {
        let prev = cur_dir();
        match open(h, To::Front, dir.clone(), then) {
            Ok(true) => {}
            Ok(false) => {
                let req = wm::NETWORK_NAV.current();
                show_loading(h, dir.clone());
                LOADING.set(Some(req));
                begin_pending(
                    h,
                    LoadKind::Nav(req),
                    dir,
                    WAIT,
                    true,
                    true,
                    (!prev.as_os_str().is_empty()).then_some(prev),
                );
            }
            Err(()) => load(h, dir), // no thread to be had
        }
        return;
    }
    wm::NETWORK_NAV.bump();
    clear_pending_on_show(h);
    load(h, dir.clone());
    if cur_dir() == dir { then(); } else if !this_pc(&dir) { front(h, above(&dir), then); }
}

/// Brings a closed tab back once its folder is read, in the same way.
pub(crate) fn reopen(h: HWND, closed: Closed) {
    let dir = folder_path::normalize(closed.tab.dir.clone());
    if ui_only(&dir) { return opened(h, Opened { request: wm::NETWORK_NAV.bump(), to: To::Reopen(closed), read: read(dir) }); }
    let _ = open(h, To::Reopen(closed), dir, Box::new(|| ()));
}

/// Reads `dir` on a worker for `opened`: now (true) or as WM_ROWS. Err: no worker.
fn open(h: HWND, to: To, dir: PathBuf, then: Box<dyn FnOnce()>) -> Result<bool, ()> {
    open_inner(h, to, dir, false, then)
}

fn open_inner(h: HWND, to: To, dir: PathBuf, allow_file: bool, then: Box<dyn FnOnce()>) -> Result<bool, ()> {
    let request = wm::NETWORK_NAV.bump();
    OPENED.set(Some((request, then)));
    let target = dir.clone();
    if let Some(o) = on_worker(h, move || Opened { request, to, read: read_with(dir, allow_file) }, Answer::Opened)? {
        opened(h, o);
        return Ok(true);
    }
    begin_pending(h, LoadKind::Nav(request), target, WAIT, false, false, None);
    Ok(false)
}

/// Reads the folder on screen again. One that takes long stays on screen as it was until its new rows are there.
pub(crate) fn reload(h: HWND) { reload_then(h, || ()); }

/// `reload` with the chosen items still chosen and in view: a refresh, or the same folder shown in another way.
pub(crate) fn reload_kept(h: HWND) {
    let keep = if desk() { Vec::new() } else { chosen() };
    reload_then(h, move || if !keep.is_empty() { unsafe { select_paths(&keep) } });
}

/// `reload`, and `then` once the new rows are on screen; not at all if the window went to another folder first.
pub(crate) fn reload_then(h: HWND, then: impl FnOnce() + 'static) {
    let dir = cur_dir();
    if ui_only(&dir) { load(h, dir); return then(); }
    let (request, search) = (RELOADS.get().wrapping_add(1), ui::searching());
    RELOADS.set(request);
    RELOADED.with_borrow_mut(|v| v.push((request, Box::new(then))));
    match on_worker(h, { let dir = dir.clone(); move || Again { request, search, read: read(dir) } }, Answer::Again) {
        Ok(Some(a)) => again(h, a),
        Ok(None) => begin_pending(h, LoadKind::Reload(request), dir, WAIT, false, false, None),
        Err(()) => { load(h, dir); reloaded(); } // no thread to be had
    }
}

/// What the reloads up to now were waited for.
fn reloaded() { for (_, then) in RELOADED.take() { then(); } }

fn again(h: HWND, a: Again) {
    if a.request != RELOADS.get() { return; } // a newer one is on its way, it runs what follows this one too
    clear_pending_if(h, |k| k == LoadKind::Reload(a.request));
    if a.read.dir != folder_path::normalize(cur_dir()) || a.search != ui::searching() { RELOADED.take(); return; }
    let Read { dir, seen, sort, rows, desktop_ini, .. } = a.read;
    if let Ok(rows) = rows {
        load_read(h, dir, seen, sort, rows, desktop_ini);
    } else {
        super::pictures::reset_pending();
        rowicons::forget_asked();
        let list = ST.with_borrow(|st| st.list);
        if !list.is_null() { unsafe { InvalidateRect(list, ptr::null(), 0); } }
    }
    reloaded();
}

pub(crate) fn answered(h: HWND, a: Answer) {
    match a {
        Answer::Opened(o) => opened(h, o),
        Answer::Again(a) => again(h, a),
        Answer::Changed(c) => unsafe { refresh::changed(h, c) },
        Answer::Gone(view) => unsafe { refresh::leave(h, view) },
        Answer::Recent(r) => finding::recent_answered(h, r),
        Answer::Found(f) => finding::drives_searched(h, f),
        Answer::OpenBgTab(dir) => tab_open(dir),
    }
}

/// What was to follow once the folder of `request` is shown.
fn then_of(request: u32) -> Box<dyn FnOnce()> {
    OPENED.with_borrow_mut(|t| t.take_if(|t| t.0 == request)).map_or_else(|| Box::new(|| ()) as _, |t| t.1)
}

fn opened(h: HWND, o: Opened) {
    let live = wm::NETWORK_NAV.is_live(o.request) || LOADING.get() == Some(o.request); // an empty list takes its rows in any case
    clear_pending_if(h, |k| k == LoadKind::Nav(o.request));
    let Read { dir, seen, sort, rows, gone, is_file, desktop_ini } = o.read;
    if is_file {
        if live {
            unsafe { activate(h, dir, false) };
        }
        return;
    }
    match (o.to, rows) {
        (To::Reopen(closed), Ok(rows)) if live => navigate::tab_put_back(closed, || show_folder(h, dir, seen, rows, sort, desktop_ini)),
        (To::Reopen(closed), Ok(_)) => tab_insert(h, closed.at, dir, false), // the user went on meanwhile: the tab comes back behind
        (To::Reopen(_), Err(_)) if live => tab_reopen(h), // gone: the tab closed before it
        _ if !live => return,
        (To::Tab(i), Ok(rows)) => {
            // tabs can be moved and closed while the folder is read
            if ST.with_borrow(|st| st.tabs.get(i).is_none_or(|t| folder_path::normalize(t.dir.clone()) != dir)) { return; }
            navigate::tab_show(i, || { show_folder(h, dir, seen, rows, sort, desktop_ini); true });
        }
        (To::Tab(i), Err(_)) if gone => {
            let there = ST.with_borrow_mut(|st| match st.tabs.get_mut(i).filter(|t| folder_path::normalize(t.dir.clone()) == dir) {
                Some(tab) => { tab.set_dir(above(&dir)); true }
                None => false,
            });
            if there { go_tab(h, i, then_of(o.request)); }
            return;
        }
        (To::Tab(_) | To::Reopen(_), Err(_)) => return,
        (To::Front, Ok(rows)) => show_folder(h, dir, seen, rows, sort, desktop_ini),
        (To::Start(pick), Ok(rows)) => {
            show_folder(h, dir, seen, rows, sort, desktop_ini);
            // the list can still be 0x0 here, so scrolling to the row now is lost: select it once the window is shown and sized
            if let Some(name) = pick { let _ = wm::SELECT.post(h as isize, name); }
        }
        (To::Start(_), Err(_)) if ui_only(&dir) => return front(h, dir, Box::new(|| ())),
        (To::Start(_) | To::Front, Err(err)) => {
            front(h, above(&dir), then_of(o.request));
            if locked::is_locked(err) { locked::ask(h, dir, wm::NETWORK_NAV.current()); }
            return;
        }
        (To::Here { trail }, Ok(rows)) => {
            let was = NAV.swap(trail, Relaxed);
            show_folder(h, dir.clone(), seen, rows, sort, desktop_ini);
            NAV.store(was, Relaxed);
            if trail { navigate::restore_scroll(&dir); } // back / forward: where the folder was left
        }
        (To::Here { trail }, Err(err)) => { // unreadable: the view stays as it is
            if locked::is_locked(err) {
                locked::ask(h, dir, o.request);
            } else if trail {
                ST.with_borrow_mut(|st| st.hist.skip(&dir, &st.dir));
            } else { // the user asked for this folder: a click that does nothing says less than the reason
                warn(h, &not_opened_text(&dir, &err.map_or_else(String::new, |e| std::io::Error::from_raw_os_error(e).to_string())));
            }
            return;
        }
    }
    then_of(o.request)();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_reaches_the_waiting_window_or_is_posted_late_never_both_or_none() {
        use std::{sync::mpsc::channel, thread, time::Duration};
        let run = |takes: u64, waits: u64| {
            let ((tx, rx), (post, posted)) = (sync_channel(0), channel());
            let t = thread::spawn(move || {
                thread::sleep(Duration::from_millis(takes));
                hand_over(tx, 7, |v| post.send(v).unwrap());
            });
            let got = soon(rx, Duration::from_millis(waits)).unwrap();
            t.join().unwrap();
            (got, posted.try_recv().ok())
        };
        assert_eq!(run(0, 5000), (Some(7), None));
        assert_eq!(run(200, 1), (None, Some(7)));
        let (tx, rx) = sync_channel::<i32>(0);
        drop(tx);
        assert!(soon(rx, Duration::from_millis(1)).is_err());
    }

    #[test]
    fn an_empty_list_takes_its_own_late_folder_only_and_a_gone_one_leads_up() {
        // show_loading changes the directory, bumps LISTING, and cancels in-flight size walks.
        let _list_lock = wm::LISTING_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _nav_lock = wm::NAV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _exclusive = finding::SIZE_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let root = env::temp_dir().join(format!("rx-front-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let h = ptr::null_mut();
        let answer = |request, dir: &Path, rows| Opened {
            request,
            to: To::Front,
            read: Read { dir: dir.into(), seen: None, sort: (0, true), rows, gone: false, is_file: false, desktop_ini: None },
        };
        ST.with_borrow_mut(|st| { st.tabs = vec![Tab::new(root.clone())]; st.active = 0; });
        let asked = wm::NETWORK_NAV.bump();
        show_loading(h, root.clone());
        LOADING.set(Some(asked));
        assert!(loading() && cur_dir() == root);
        wm::NETWORK_NAV.bump(); // the user already asked for another folder, which is not there yet either
        opened(h, answer(asked.wrapping_sub(1), Path::new(r"C:\"), Ok(vec![])));
        assert!(loading() && cur_dir() == root, "an answer to something else");
        opened(h, answer(asked, &root, Ok(vec![])));
        assert!(!loading() && cur_dir() == root);
        assert_eq!(above(&root.join("gone")), root);
        assert_eq!(above(Path::new(r"\\server")), PathBuf::from(NETWORK));
        assert_eq!(above(Path::new(r"C:\")), PathBuf::from(THIS_PC));
        ST.with_borrow_mut(|st| { st.tabs.clear(); st.dir = PathBuf::new(); });
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn failed_refresh_after_cache_clear_unstrands_pending_thumbnails_and_icons() {
        let _list_lock = wm::LISTING_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = PathBuf::from(r"C:\FailedRefresh");
        let row = |name: &str, thumb: i32, icon: i32| Row { display_date: None, name: name.into(), dir: false, size: 1, time: 1, icon, thumb, hdr: false, grp: -1 };
        let prev = ST.with_borrow_mut(|st| {
            let old = (st.dir.clone(), std::mem::take(&mut st.rows), st.list);
            st.dir = dir.clone();
            st.list = ptr::null_mut();
            st.rows = vec![
                row("pending.png", -1, rowicons::ICON_ASKED),
                row("nothumb.txt", super::pictures::NO_THUMB, -1),
                row("ready.png", 3, 5),
            ];
            old
        });
        rowicons::refresh_types();
        super::pictures::clear_caches();
        let req = RELOADS.get().wrapping_add(1);
        RELOADS.set(req);
        again(ptr::null_mut(), Again {
            request: req,
            search: false,
            read: Read { dir: folder_path::normalize(dir), seen: None, sort: (0, true), rows: Err(Some(5)), gone: false, is_file: false, desktop_ini: None },
        });
        ST.with_borrow(|st| {
            assert_eq!(st.rows[0].thumb, -2, "pending row must not remain stranded at -1");
            assert_eq!(st.rows[0].icon, -1, "in-flight icon must not remain stranded at ICON_ASKED");
            assert_eq!(st.rows[1].thumb, -2, "cleared negative row resets to -2 for re-evaluation");
            assert_eq!(st.rows[2].thumb, 3, "already-installed thumbnail stays intact");
        });
        ST.with_borrow_mut(|st| { st.dir = prev.0; st.rows = prev.1; st.list = prev.2; });
    }

    #[test]
    fn short_loading_target_compacts_deep_paths_cleanly() {
        assert_eq!(short_loading_target(Path::new(r"K:\")), r"K:\");
        assert_eq!(short_loading_target(Path::new(r"K:\Video")), r"K:\Video");
        assert_eq!(
            short_loading_target(Path::new(r"K:\Archive\2026\Project\RawFootage\Clips")),
            r"K:\…\Clips"
        );
        assert_eq!(
            short_loading_target(Path::new(r"\\fileserver\media\2026\RawFootage\Clips")),
            r"\\fileserver\media\…\Clips"
        );
    }

    #[test]
    fn cancel_loading_invalidates_pending_nav_and_clears_state() {
        let _nav_lock = wm::NAV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let req = wm::NETWORK_NAV.bump();
        begin_pending(ptr::null_mut(), LoadKind::Nav(req), PathBuf::from(r"K:\"), Duration::from_millis(200), true, false, None);
        assert!(loading_active());
        assert!(loading_visual().is_some());
        assert!(cancel_loading(ptr::null_mut()));
        assert!(!loading_active());
        assert!(loading_visual().is_none());
        assert!(!wm::NETWORK_NAV.is_live(req), "cancelled request must be invalidated");
        assert!(!cancel_loading(ptr::null_mut()), "second cancel is a no-op");
    }
}
