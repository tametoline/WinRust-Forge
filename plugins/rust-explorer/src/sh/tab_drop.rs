use std::{cell::RefCell, ffi::c_void, path::{Path, PathBuf}};
use windows::{core::*, Win32::{Foundation::*, System::{Com::*, Ole::*, SystemServices::{MK_RBUTTON, MODIFIERKEYS_FLAGS}}, UI::{Shell::*, WindowsAndMessaging::*}}};
use super::{fileop::{has_shell_drop_files, paste_data_object}, drop_util::{ask, hdrop_paths, create_shortcut, virtual_drop_effect}, drop::{from_bin, restore_dropped, to_do, transfer}};
use crate::ui::TabDropZone;
use crate::wm::TabFolderDrop;

const TAB_HOVER_SWITCH_MS: u128 = 400;
const MK_SHIFT_BIT: u32 = 0x0004;
const MK_CONTROL_BIT: u32 = 0x0008;
const MK_ALT_BIT: u32 = 0x0020;

/// Resolves a dragged path to a folder (real directory or `.lnk` shortcut pointing to a directory).
fn folder_of(p: &Path) -> Option<PathBuf> {
    if p.is_dir() {
        Some(p.to_path_buf())
    } else if crate::is_lnk(p) {
        crate::link_target(p).filter(|t| t.is_dir())
    } else {
        None
    }
}

/// Returns `Some(dirs)` when every dragged item resolves to a folder (used for opening folders in tabs).
pub(super) fn dragged_folders(paths: &[PathBuf]) -> Option<Vec<PathBuf>> {
    if paths.is_empty() { return None; }
    let dirs: Option<Vec<PathBuf>> = paths.iter().map(|p| folder_of(p)).collect();
    dirs.filter(|v| !v.is_empty())
}

/// Plain left-drag of folder(s) onto an existing tab opens the folder in that tab; right-drag or Ctrl/Shift/Alt
/// falls back to copying/moving/linking into that tab's folder.
fn wants_folder_open_on_tab(right: bool, k: MODIFIERKEYS_FLAGS) -> bool {
    !right && (k.0 & (MK_SHIFT_BIT | MK_CONTROL_BIT | MK_ALT_BIT)) == 0
}

fn open_tab_hover_effect(allowed: DROPEFFECT) -> DROPEFFECT {
    if allowed.0 & DROPEFFECT_LINK.0 != 0 {
        DROPEFFECT_LINK
    } else if allowed.0 & DROPEFFECT_COPY.0 != 0 {
        DROPEFFECT_COPY
    } else {
        DROPEFFECT(DROPEFFECT_MOVE.0 & allowed.0)
    }
}

/// Never report `DROPEFFECT_MOVE` after opening a folder in a tab so external drag sources never delete the folder.
fn open_tab_drop_effect(allowed: DROPEFFECT) -> DROPEFFECT {
    if allowed.0 & DROPEFFECT_LINK.0 != 0 { DROPEFFECT_LINK } else { DROPEFFECT_NONE }
}

/// Drag target for the top tab bar:
/// - Dragging folder(s) onto an existing tab opens the folder in that tab; onto a gap, `+`, or empty tab-strip space
///   opens new tab(s) at that exact position.
/// - Dragging files onto an existing tab moves/copies them into that tab's folder; hovering briefly switches to that tab.
#[implement(IDropTarget)]
struct TabDrop {
    main: isize,
    chrome: isize,
    dragged: RefCell<Vec<PathBuf>>,
    right: std::cell::Cell<bool>,
    virtual_files: std::cell::Cell<bool>,
    helper: Option<IDropTargetHelper>,
}

thread_local! { static OVER: std::cell::Cell<Option<(usize, std::time::Instant)>> = const { std::cell::Cell::new(None) }; }

fn tab_dir(i: usize) -> Option<PathBuf> {
    crate::ST.with(|c| c.try_borrow().ok().and_then(|s| s.tabs.get(i).map(|t| t.dir.clone())))
}

fn maybe_hover_switch(main: isize, i: usize) {
    let active = crate::ST.with(|c| c.try_borrow().map_or(i, |s| s.active));
    match OVER.get() {
        Some((j, since)) if j == i => {
            if i != active && since.elapsed().as_millis() >= TAB_HOVER_SWITCH_MS {
                // The tab opens under the pointer so items can also be dragged down into its file list.
                unsafe { let _ = PostMessageW(Some(HWND(main as *mut c_void)), crate::wm::WM_UI, WPARAM(1), LPARAM(i as isize)); }
                OVER.set(None);
            }
        }
        _ => OVER.set(Some((i, std::time::Instant::now()))),
    }
}

pub(super) fn tab_strip_leave() {
    OVER.set(None);
    crate::ui::set_tab_drop_visual(None);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn tab_strip_over(
    main: isize,
    chrome: isize,
    dragged: &[PathBuf],
    right: bool,
    virtual_files: bool,
    k: MODIFIERKEYS_FLAGS,
    pt: &POINTL,
    allowed: DROPEFFECT,
) -> DROPEFFECT {
    let folders = (!virtual_files).then(|| dragged_folders(dragged)).flatten();
    if folders.is_some() {
        let Some(zone) = (unsafe { crate::ui::tab_strip_drop_hit(chrome as _, pt.x, pt.y) }) else {
            tab_strip_leave();
            return DROPEFFECT_NONE;
        };
        match zone {
            TabDropZone::Gap(_) | TabDropZone::NewTab => {
                OVER.set(None);
                crate::ui::set_tab_drop_visual(Some(zone));
                return open_tab_hover_effect(allowed);
            }
            TabDropZone::Tab(i) => {
                crate::ui::set_tab_drop_visual(Some(TabDropZone::Tab(i)));
                maybe_hover_switch(main, i);
                if wants_folder_open_on_tab(right, k) {
                    return open_tab_hover_effect(allowed);
                }
                let Some(dir) = tab_dir(i) else { return DROPEFFECT_NONE; };
                if crate::no_folder(&dir) || crate::zipx::split_zip(&dir).is_some() || !dir.is_dir() {
                    return DROPEFFECT_NONE;
                }
                let link = DROPEFFECT(crate::drop_effect::shortcut(k.0, allowed.0));
                return if link != DROPEFFECT_NONE { link } else { transfer(k, allowed, dragged, &dir) };
            }
        }
    }
    // Non-folder (files / virtual files): only existing tabs accept file drops.
    let mut p = windows_sys::Win32::Foundation::POINT { x: pt.x, y: pt.y };
    let i = unsafe {
        windows_sys::Win32::Graphics::Gdi::ScreenToClient(chrome as _, &mut p);
        crate::ui::tab_at(chrome as _, p.x, p.y)
    };
    let Some((i, dir)) = i.and_then(|idx| tab_dir(idx).map(|d| (idx, d))) else {
        tab_strip_leave();
        return DROPEFFECT_NONE;
    };
    crate::ui::set_tab_drop_visual(Some(TabDropZone::Tab(i)));
    maybe_hover_switch(main, i);
    if crate::no_folder(&dir) || crate::zipx::split_zip(&dir).is_some() || !dir.is_dir() {
        return DROPEFFECT_NONE;
    }
    if virtual_files {
        return virtual_drop_effect(allowed);
    }
    let link = DROPEFFECT(crate::drop_effect::shortcut(k.0, allowed.0));
    if link != DROPEFFECT_NONE { link } else { transfer(k, allowed, dragged, &dir) }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn tab_strip_drop(
    main: isize,
    chrome: isize,
    o: &Ref<'_, IDataObject>,
    dragged: &[PathBuf],
    right: bool,
    virtual_files: bool,
    k: MODIFIERKEYS_FLAGS,
    pt: &POINTL,
    allowed: DROPEFFECT,
    e: *mut DROPEFFECT,
    notify: impl FnOnce(DROPEFFECT),
) -> Result<()> {
    tab_strip_leave();
    unsafe { *e = DROPEFFECT_NONE };
    let paths = if virtual_files {
        Vec::new()
    } else if let Ok(obj) = o.ok() {
        hdrop_paths(obj).unwrap_or_else(|_| dragged.to_vec())
    } else {
        dragged.to_vec()
    };
    if !virtual_files && let Some(dirs) = dragged_folders(&paths) {
        let Some(zone) = (unsafe { crate::ui::tab_strip_drop_hit(chrome as _, pt.x, pt.y) }) else {
            notify(DROPEFFECT_NONE);
            return Ok(());
        };
        match zone {
            TabDropZone::Gap(slot) => {
                let eff = open_tab_drop_effect(allowed);
                unsafe { *e = eff };
                notify(eff);
                let _ = crate::wm::TAB_FOLDER_DROP.post(main, TabFolderDrop::Insert(slot, dirs));
                return Ok(());
            }
            TabDropZone::NewTab => {
                let eff = open_tab_drop_effect(allowed);
                unsafe { *e = eff };
                notify(eff);
                let _ = crate::wm::TAB_FOLDER_DROP.post(main, TabFolderDrop::Insert(usize::MAX, dirs));
                return Ok(());
            }
            TabDropZone::Tab(i) if wants_folder_open_on_tab(right, k) => {
                let eff = open_tab_drop_effect(allowed);
                unsafe { *e = eff };
                notify(eff);
                let _ = crate::wm::TAB_FOLDER_DROP.post(main, TabFolderDrop::Replace(i, dirs));
                return Ok(());
            }
            TabDropZone::Tab(_) => {
                // Modifier key or right-drag on existing tab: fall through to transfer into that tab's folder.
            }
        }
    }
    let mut p = windows_sys::Win32::Foundation::POINT { x: pt.x, y: pt.y };
    let target = unsafe {
        windows_sys::Win32::Graphics::Gdi::ScreenToClient(chrome as _, &mut p);
        crate::ui::tab_at(chrome as _, p.x, p.y)
    }
    .and_then(tab_dir)
    .filter(|dir| !crate::no_folder(dir) && crate::zipx::split_zip(dir).is_none() && dir.is_dir());
    let Some(to) = target else {
        notify(DROPEFFECT_NONE);
        return Ok(());
    };
    if virtual_files {
        let eff = virtual_drop_effect(allowed);
        notify(eff);
        let done = paste_data_object(HWND(main as *mut c_void), o.ok()?, &to)?;
        let final_eff = if done { eff } else { DROPEFFECT_NONE };
        unsafe { *e = final_eff };
        if done { crate::undo::record_unsupported(); }
        unsafe { let _ = PostMessageW(Some(HWND(main as *mut c_void)), crate::WM_APP, WPARAM(0), LPARAM(0)); }
        return Ok(());
    }
    if from_bin(&paths) {
        notify(DROPEFFECT_NONE);
        return restore_dropped(main, &paths, &to);
    }
    if right {
        notify(DROPEFFECT_COPY);
        unsafe { *e = ask(main, o.ok()?, &paths, pt, allowed, &to)? };
        return Ok(());
    }
    if crate::drop_effect::shortcut(k.0, allowed.0) == DROPEFFECT_LINK.0 {
        let mut made = false;
        for p in &paths {
            match create_shortcut(p, &to) {
                Ok(_) => made = true,
                Err(e) => crate::warn(main as *mut c_void, &e),
            }
        }
        if made {
            unsafe { *e = DROPEFFECT_LINK };
            notify(DROPEFFECT_LINK);
            unsafe { let _ = PostMessageW(Some(HWND(main as *mut c_void)), crate::WM_APP, WPARAM(0), LPARAM(0)); }
        } else {
            notify(DROPEFFECT_NONE);
        }
        return Ok(());
    }
    // a folder never goes into itself
    let eff = transfer(k, allowed, &paths, &to);
    let copy = eff == DROPEFFECT_COPY;
    let paths: Vec<PathBuf> = to_do(paths, &to, copy).into_iter().filter(|p| !to.starts_with(p)).collect();
    if paths.is_empty() || eff == DROPEFFECT_NONE {
        notify(DROPEFFECT_NONE);
        return Ok(());
    }
    notify(eff);
    unsafe { *e = super::drop_async::dispatch_drop(main, o.ok().ok(), paths, to, !copy, eff, crate::actions::AfterTransfer::Refresh) };
    Ok(())
}

impl TabDrop {
    fn notify_drop(&self, o: &Ref<'_, IDataObject>, pt: &POINTL, eff: DROPEFFECT) {
        if let (Some(h), Ok(obj)) = (&self.helper, o.ok()) {
            let p = POINT { x: pt.x, y: pt.y };
            unsafe { let _ = h.Drop(obj, &p, eff); }
        }
    }
}

impl IDropTarget_Impl for TabDrop_Impl {
    fn DragEnter(&self, o: Ref<'_, IDataObject>, k: MODIFIERKEYS_FLAGS, pt: &POINTL, e: *mut DROPEFFECT) -> Result<()> {
        let paths = o.ok().and_then(hdrop_paths).unwrap_or_default();
        self.virtual_files.set(paths.is_empty() && o.ok().is_ok_and(has_shell_drop_files));
        *self.dragged.borrow_mut() = paths;
        self.right.set(k.contains(MK_RBUTTON));
        unsafe {
            *e = tab_strip_over(self.main, self.chrome, &self.dragged.borrow(), self.right.get(), self.virtual_files.get(), k, pt, *e);
            if let (Some(h), Ok(obj)) = (&self.helper, o.ok()) {
                let p = POINT { x: pt.x, y: pt.y };
                let _ = h.DragEnter(HWND(self.chrome as *mut c_void), obj, &p, *e);
            }
        }
        Ok(())
    }
    fn DragOver(&self, k: MODIFIERKEYS_FLAGS, pt: &POINTL, e: *mut DROPEFFECT) -> Result<()> {
        unsafe {
            *e = tab_strip_over(self.main, self.chrome, &self.dragged.borrow(), self.right.get(), self.virtual_files.get(), k, pt, *e);
            if let Some(h) = &self.helper {
                let p = POINT { x: pt.x, y: pt.y };
                let _ = h.DragOver(&p, *e);
            }
        }
        Ok(())
    }
    fn DragLeave(&self) -> Result<()> {
        tab_strip_leave();
        if let Some(h) = &self.helper {
            unsafe { let _ = h.DragLeave(); }
        }
        Ok(())
    }
    fn Drop(&self, o: Ref<'_, IDataObject>, k: MODIFIERKEYS_FLAGS, pt: &POINTL, e: *mut DROPEFFECT) -> Result<()> {
        let allowed = unsafe { *e };
        tab_strip_drop(
            self.main,
            self.chrome,
            &o,
            &self.dragged.borrow(),
            self.right.get(),
            self.virtual_files.get(),
            k,
            pt,
            allowed,
            e,
            |eff| self.notify_drop(&o, pt, eff),
        )
    }
}

pub fn register_tab_drop(chrome: *mut c_void, main: isize) -> Result<()> {
    let helper = unsafe { CoCreateInstance::<_, IDropTargetHelper>(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER).ok() };
    let t: IDropTarget = TabDrop {
        main,
        chrome: chrome as isize,
        dragged: Default::default(),
        right: Default::default(),
        virtual_files: Default::default(),
        helper,
    }.into();
    unsafe { RegisterDragDrop(HWND(chrome), &t) }
}

#[cfg(test)]
mod drop_tests {
    use std::path::PathBuf;

    #[test]
    fn only_programs_take_dropped_files() {
        assert!(super::super::drop_util::takes_files(&PathBuf::from(r"C:\a\tool.EXE")));
        for name in ["notes.txt", "page.hta", "run.vbs", "setup.msi", "noext"] {
            assert!(!super::super::drop_util::takes_files(&PathBuf::from(name)), "{name}");
        }
    }

    #[test]
    fn dropped_files_become_quoted_arguments() {
        let paths = [PathBuf::from(r"C:\a b\one.txt"), PathBuf::from(r"D:\two.txt")];
        assert_eq!(super::super::drop_util::drop_args(&paths), r#""C:\a b\one.txt" "D:\two.txt""#);
    }

    #[test]
    fn alt_drop_creates_a_shortcut_with_a_free_name() {
        use windows::{core::{PCWSTR, Interface}, Win32::{System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoInitializeEx, IPersistFile, COINIT_APARTMENTTHREADED, STGM_READ}, UI::Shell::{IShellLinkW, ShellLink}}};
        use std::ptr;
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let base = std::env::temp_dir().join(format!("rx-shortcut-{}", std::process::id()));
        let (dest, src) = (base.join("dest"), base.join("src dir"));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        let file = src.join("a file.txt");
        std::fs::write(&file, "x").unwrap();
        let a = super::super::drop_util::create_shortcut(&file, &dest).unwrap();
        assert_eq!(a.file_name().unwrap(), "a file.txt - Shortcut.lnk");
        let b = super::super::drop_util::create_shortcut(&file, &dest).unwrap();
        assert_eq!(b.file_name().unwrap(), "a file.txt - Shortcut (2).lnk");
        unsafe {
            let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            l.cast::<IPersistFile>().unwrap().Load(PCWSTR(super::super::fileop::wide(&a).as_ptr()), STGM_READ).unwrap();
            let mut buf = [0u16; 1024];
            l.GetPath(&mut buf, ptr::null_mut(), 0).unwrap();
            let n = buf.iter().position(|&c| c == 0).unwrap();
            // GetPath can return the 8.3 short form (RUNNER~1), so compare resolved paths.
            let got = std::fs::canonicalize(String::from_utf16_lossy(&buf[..n])).unwrap();
            let want = std::fs::canonicalize(&file).unwrap();
            assert_eq!(got, want);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_drop_that_changes_nothing_is_skipped() {
        let p = |s: &str| PathBuf::from(s);
        let to = p(r"C:\a");
        assert!(super::super::drop::to_do(vec![p(r"C:\a")], &p(r"C:\a\child"), true).is_empty());
        let list = || vec![p(r"C:\a"), p(r"C:\a\x.txt"), p(r"C:\b\y.txt")];
        assert_eq!(super::super::drop::to_do(list(), &to, false), [p(r"C:\b\y.txt")]);
        assert_eq!(super::super::drop::to_do(list(), &to, true), [p(r"C:\a\x.txt"), p(r"C:\b\y.txt")]); // Ctrl: a copy next to it
    }

    #[test]
    fn ctrl_copies_and_shift_moves_like_explorer() {
        let (c, d) = (PathBuf::from(r"C:\a\x.txt"), PathBuf::from(r"D:\b"));
        let any = windows::Win32::System::Ole::DROPEFFECT(windows::Win32::System::Ole::DROPEFFECT_COPY.0 | windows::Win32::System::Ole::DROPEFFECT_MOVE.0);
        let effect = |keys, to: &PathBuf| super::super::drop::transfer(windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS(keys), any, std::slice::from_ref(&c), to);
        let copies = |keys, to: &PathBuf| effect(keys, to) == windows::Win32::System::Ole::DROPEFFECT_COPY;
        assert!(copies(0, &d)); // another drive copies
        assert!(!copies(0, &PathBuf::from(r"C:\b"))); // the same drive moves
        assert!(copies(8, &PathBuf::from(r"C:\b"))); // Ctrl
        assert!(!copies(4, &d)); // Shift
        assert!(effect(12, &d) == windows::Win32::System::Ole::DROPEFFECT_NONE); // both ask for a shortcut: never a transfer
    }

    fn encode_descriptor_name(name: &str) -> [u16; 260] {
        let mut buf = [0u16; 260];
        for (dst, src) in buf[..259].iter_mut().zip(name.encode_utf16()) {
            *dst = src;
        }
        buf
    }

    #[test]
    fn encode_descriptor_name_always_nul_terminates() {
        let long_name = "a".repeat(300);
        let out = encode_descriptor_name(&long_name);
        assert_eq!(out[259], 0);
        assert_eq!(out[258], b'a' as u16);
    }

    #[test]
    fn paste_data_object_transfers_virtual_rdp_files() {
        use windows::{core::*, Win32::{Foundation::*, System::{Com::*, DataExchange::RegisterClipboardFormatW, Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock}, Ole::*}, UI::Shell::*}};

        #[implement(IDataObject)]
        struct VirtualFiles {
            cf_desc: u16,
            cf_contents: u16,
            cf_effect: u16,
            items: Vec<(String, bool, Vec<u8>)>,
        }

        impl IDataObject_Impl for VirtualFiles_Impl {
            fn GetData(&self, f: *const FORMATETC) -> Result<STGMEDIUM> {
                unsafe {
                    let f = &*f;
                    if f.cfFormat == self.cf_desc && (f.tymed & TYMED_HGLOBAL.0 as u32) != 0 {
                        let header = size_of::<u32>();
                        let elem = size_of::<FILEDESCRIPTORW>();
                        let hg = GlobalAlloc(GMEM_MOVEABLE, header + elem * self.items.len())?;
                        let base = GlobalLock(hg) as *mut u8;
                        if base.is_null() {
                            let _ = GlobalFree(Some(hg));
                            return Err(E_OUTOFMEMORY.into());
                        }
                        std::ptr::write_unaligned(base as *mut u32, self.items.len() as u32);
                        for (i, (name, is_dir, data)) in self.items.iter().enumerate() {
                            let mut fd: FILEDESCRIPTORW = std::mem::zeroed();
                            fd.dwFlags = (FD_ATTRIBUTES.0 | FD_FILESIZE.0) as u32;
                            fd.dwFileAttributes = if *is_dir { 0x10 } else { 0x80 };
                            fd.nFileSizeLow = data.len() as u32;
                            fd.cFileName = encode_descriptor_name(name);
                            std::ptr::write_unaligned(base.add(header + i * elem) as *mut FILEDESCRIPTORW, fd);
                        }
                        let _ = GlobalUnlock(hg);
                        return Ok(STGMEDIUM {
                            tymed: TYMED_HGLOBAL.0 as u32,
                            u: STGMEDIUM_0 { hGlobal: hg },
                            pUnkForRelease: std::mem::ManuallyDrop::new(None),
                        });
                    }
                    if f.cfFormat == self.cf_contents && (f.tymed & TYMED_ISTREAM.0 as u32) != 0 {
                        let idx = usize::try_from(f.lindex).map_err(|_| Error::from(DV_E_LINDEX))?;
                        let (_, _, data) = self.items.get(idx).ok_or_else(|| Error::from(DV_E_LINDEX))?;
                        let stm = SHCreateMemStream(Some(data)).ok_or_else(|| Error::from(E_OUTOFMEMORY))?;
                        return Ok(STGMEDIUM {
                            tymed: TYMED_ISTREAM.0 as u32,
                            u: STGMEDIUM_0 { pstm: std::mem::ManuallyDrop::new(Some(stm)) },
                            pUnkForRelease: std::mem::ManuallyDrop::new(None),
                        });
                    }
                    if f.cfFormat == self.cf_effect && (f.tymed & TYMED_HGLOBAL.0 as u32) != 0 {
                        let hg = GlobalAlloc(GMEM_MOVEABLE, 4)?;
                        let ptr = GlobalLock(hg) as *mut u32;
                        if ptr.is_null() {
                            let _ = GlobalFree(Some(hg));
                            return Err(E_OUTOFMEMORY.into());
                        }
                        *ptr = DROPEFFECT_COPY.0;
                        let _ = GlobalUnlock(hg);
                        return Ok(STGMEDIUM {
                            tymed: TYMED_HGLOBAL.0 as u32,
                            u: STGMEDIUM_0 { hGlobal: hg },
                            pUnkForRelease: std::mem::ManuallyDrop::new(None),
                        });
                    }
                    Err(DV_E_FORMATETC.into())
                }
            }
            fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> { Err(E_NOTIMPL.into()) }
            fn QueryGetData(&self, f: *const FORMATETC) -> HRESULT {
                unsafe {
                    let f = &*f;
                    let ok = (f.cfFormat == self.cf_desc && (f.tymed & TYMED_HGLOBAL.0 as u32) != 0)
                        || (f.cfFormat == self.cf_contents && (f.tymed & TYMED_ISTREAM.0 as u32) != 0 && (f.lindex == -1 || (f.lindex >= 0 && (f.lindex as usize) < self.items.len())))
                        || (f.cfFormat == self.cf_effect && (f.tymed & TYMED_HGLOBAL.0 as u32) != 0);
                    if ok { S_OK } else { DV_E_FORMATETC }
                }
            }
            fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
                unsafe { if !out.is_null() { (*out).ptd = std::ptr::null_mut(); } }
                DATA_S_SAMEFORMATETC
            }
            fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> { Ok(()) }
            fn EnumFormatEtc(&self, dir: u32) -> Result<IEnumFORMATETC> {
                if dir != DATADIR_GET.0 as u32 {
                    return Err(E_NOTIMPL.into());
                }
                let fmts = [
                    FORMATETC { cfFormat: self.cf_desc, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 },
                    FORMATETC { cfFormat: self.cf_contents, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_ISTREAM.0 as u32 },
                    FORMATETC { cfFormat: self.cf_effect, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 },
                ];
                unsafe { SHCreateStdEnumFmtEtc(&fmts) }
            }
            fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<'_, IAdviseSink>) -> Result<u32> { Err(OLE_E_ADVISENOTSUPPORTED.into()) }
            fn DUnadvise(&self, _: u32) -> Result<()> { Err(OLE_E_ADVISENOTSUPPORTED.into()) }
            fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> { Err(OLE_E_ADVISENOTSUPPORTED.into()) }
        }

        unsafe { let _ = OleInitialize(None); }
        let dir = std::env::temp_dir().join(format!("rust-explorer-rdp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let data: IDataObject = unsafe {
            VirtualFiles {
                cf_desc: RegisterClipboardFormatW(w!("FileGroupDescriptorW")) as u16,
                cf_contents: RegisterClipboardFormatW(w!("FileContents")) as u16,
                cf_effect: RegisterClipboardFormatW(w!("Preferred DropEffect")) as u16,
                items: vec![
                    ("hello.txt".into(), false, b"from rdp".to_vec()),
                    ("sub".into(), true, vec![]),
                    (r"sub\nested.txt".into(), false, b"nested payload".to_vec()),
                ],
            }.into()
        };

        // Verify IFileOperation::CopyItems alone rejects virtual FileGroupDescriptorW data (reproduces #617)
        let copy_items_hr = unsafe {
            let fo: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL).unwrap();
            let dest = super::super::fileop::item(&dir).unwrap();
            fo.CopyItems(&data, &dest)
        };
        assert!(copy_items_hr.is_err(), "expected IFileOperation::CopyItems to reject virtual FileGroupDescriptorW data");

        // Verify paste_data_object succeeds and materializes both files and subdirectories
        super::super::fileop::paste_data_object(HWND::default(), &data, &dir).expect("paste_data_object should transfer virtual files");
        assert_eq!(std::fs::read(dir.join("hello.txt")).unwrap(), b"from rdp");
        assert_eq!(std::fs::read(dir.join("sub").join("nested.txt")).unwrap(), b"nested payload");

        // Verify non-file virtual data objects (e.g. plain text / URLs) are not pasted as files
        let empty_data: IDataObject = VirtualFiles {
            cf_desc: 0,
            cf_contents: 0,
            cf_effect: 0,
            items: vec![],
        }.into();
        assert!(!super::super::fileop::has_virtual_files(&empty_data));
        assert!(super::super::fileop::paste_data_object(HWND::default(), &empty_data, &dir).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_image_drop_with_fd_linkui_and_no_preferred_effect_saves_exact_image() {
        use windows::{core::*, Win32::{Foundation::*, System::{Com::*, DataExchange::RegisterClipboardFormatW, Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock}, Ole::*}, UI::Shell::*}};

        #[implement(IDataObject)]
        struct BrowserImageData {
            cf_desc: u16,
            cf_contents: u16,
            cf_url_w: u16,
            name: String,
            bytes: Vec<u8>,
        }

        impl IDataObject_Impl for BrowserImageData_Impl {
            fn GetData(&self, f: *const FORMATETC) -> Result<STGMEDIUM> {
                unsafe {
                    let f = &*f;
                    if f.cfFormat == self.cf_desc && f.lindex == -1 && (f.tymed & TYMED_HGLOBAL.0 as u32) != 0 {
                        let header = size_of::<u32>();
                        let elem = size_of::<FILEDESCRIPTORW>();
                        let hg = GlobalAlloc(GMEM_MOVEABLE, header + elem)?;
                        let base = GlobalLock(hg) as *mut u8;
                        if base.is_null() {
                            let _ = GlobalFree(Some(hg));
                            return Err(E_OUTOFMEMORY.into());
                        }
                        std::ptr::write_unaligned(base as *mut u32, 1u32);
                        let mut fd: FILEDESCRIPTORW = std::mem::zeroed();
                        // Exact Chromium OSExchangeDataProviderWin::CreateStorageForFileDescriptor flags:
                        fd.dwFlags = FD_LINKUI.0 as u32;
                        fd.cFileName = encode_descriptor_name(&self.name);
                        std::ptr::write_unaligned(base.add(header) as *mut FILEDESCRIPTORW, fd);
                        let _ = GlobalUnlock(hg);
                        return Ok(STGMEDIUM {
                            tymed: TYMED_HGLOBAL.0 as u32,
                            u: STGMEDIUM_0 { hGlobal: hg },
                            pUnkForRelease: std::mem::ManuallyDrop::new(None),
                        });
                    }
                    if f.cfFormat == self.cf_contents && f.lindex == 0 && (f.tymed & (TYMED_ISTREAM.0 | TYMED_HGLOBAL.0) as u32) != 0 {
                        if f.tymed == TYMED_HGLOBAL.0 as u32 {
                            let hg = GlobalAlloc(GMEM_MOVEABLE, self.bytes.len())?;
                            let ptr = GlobalLock(hg) as *mut u8;
                            if ptr.is_null() {
                                let _ = GlobalFree(Some(hg));
                                return Err(E_OUTOFMEMORY.into());
                            }
                            std::ptr::copy_nonoverlapping(self.bytes.as_ptr(), ptr, self.bytes.len());
                            let _ = GlobalUnlock(hg);
                            return Ok(STGMEDIUM {
                                tymed: TYMED_HGLOBAL.0 as u32,
                                u: STGMEDIUM_0 { hGlobal: hg },
                                pUnkForRelease: std::mem::ManuallyDrop::new(None),
                            });
                        }
                        let stm = SHCreateMemStream(Some(&self.bytes)).ok_or_else(|| Error::from(E_OUTOFMEMORY))?;
                        return Ok(STGMEDIUM {
                            tymed: TYMED_ISTREAM.0 as u32,
                            u: STGMEDIUM_0 { pstm: std::mem::ManuallyDrop::new(Some(stm)) },
                            pUnkForRelease: std::mem::ManuallyDrop::new(None),
                        });
                    }
                    if f.cfFormat == self.cf_url_w && f.lindex == -1 && (f.tymed & TYMED_HGLOBAL.0 as u32) != 0 {
                        let url: Vec<u16> = format!("https://example.com/{}\0", self.name).encode_utf16().collect();
                        let hg = GlobalAlloc(GMEM_MOVEABLE, url.len() * 2)?;
                        let ptr = GlobalLock(hg) as *mut u16;
                        if ptr.is_null() {
                            let _ = GlobalFree(Some(hg));
                            return Err(E_OUTOFMEMORY.into());
                        }
                        std::ptr::copy_nonoverlapping(url.as_ptr(), ptr, url.len());
                        let _ = GlobalUnlock(hg);
                        return Ok(STGMEDIUM {
                            tymed: TYMED_HGLOBAL.0 as u32,
                            u: STGMEDIUM_0 { hGlobal: hg },
                            pUnkForRelease: std::mem::ManuallyDrop::new(None),
                        });
                    }
                    Err(DV_E_FORMATETC.into())
                }
            }
            fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> { Err(E_NOTIMPL.into()) }
            fn QueryGetData(&self, f: *const FORMATETC) -> HRESULT {
                unsafe {
                    let cf = (*f).cfFormat;
                    if cf == self.cf_desc || cf == self.cf_contents || cf == self.cf_url_w { S_OK } else { DV_E_FORMATETC }
                }
            }
            fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
                unsafe { if !out.is_null() { (*out).ptd = std::ptr::null_mut(); } }
                E_NOTIMPL
            }
            fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> { Ok(()) }
            fn EnumFormatEtc(&self, dir: u32) -> Result<IEnumFORMATETC> {
                if dir != DATADIR_GET.0 as u32 { return Err(E_NOTIMPL.into()); }
                let fmts = [
                    FORMATETC { cfFormat: self.cf_desc, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 },
                    FORMATETC { cfFormat: self.cf_contents, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: 0, tymed: (TYMED_ISTREAM.0 | TYMED_HGLOBAL.0) as u32 },
                    FORMATETC { cfFormat: self.cf_url_w, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 },
                ];
                unsafe { SHCreateStdEnumFmtEtc(&fmts) }
            }
            fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<'_, IAdviseSink>) -> Result<u32> { Err(OLE_E_ADVISENOTSUPPORTED.into()) }
            fn DUnadvise(&self, _: u32) -> Result<()> { Err(OLE_E_ADVISENOTSUPPORTED.into()) }
            fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> { Err(OLE_E_ADVISENOTSUPPORTED.into()) }
        }

        unsafe { let _ = OleInitialize(None); }
        let dir = std::env::temp_dir().join(format!("rust-explorer-browser-img-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
        let data: IDataObject = unsafe {
            BrowserImageData {
                cf_desc: RegisterClipboardFormatW(w!("FileGroupDescriptorW")) as u16,
                cf_contents: RegisterClipboardFormatW(w!("FileContents")) as u16,
                cf_url_w: RegisterClipboardFormatW(w!("UniformResourceLocatorW")) as u16,
                name: "browser_photo.png".into(),
                bytes: png_bytes.clone(),
            }.into()
        };

        assert!(super::super::fileop::has_shell_drop_files(&data));
        assert_eq!(super::virtual_drop_effect(DROPEFFECT_COPY | DROPEFFECT_LINK), DROPEFFECT_COPY);
        assert_eq!(super::virtual_drop_effect(DROPEFFECT_LINK), DROPEFFECT_LINK);
        assert_eq!(super::virtual_drop_effect(DROPEFFECT_NONE), DROPEFFECT_NONE);

        let ok = super::super::fileop::paste_data_object(HWND::default(), &data, &dir)
            .expect("browser image drop with FD_LINKUI must succeed");
        assert!(ok);
        assert_eq!(std::fs::read(dir.join("browser_photo.png")).unwrap(), png_bytes);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tab_drop_folder_classification_and_effects() {
        use windows::Win32::System::{Ole::{DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE}, SystemServices::MODIFIERKEYS_FLAGS};
        let base = std::env::temp_dir().join(format!("rx-tabdrop-folders-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let d1 = base.join("one");
        let d2 = base.join("two");
        let f1 = base.join("file.txt");
        std::fs::create_dir_all(&d1).unwrap();
        std::fs::create_dir_all(&d2).unwrap();
        std::fs::write(&f1, b"x").unwrap();

        assert_eq!(super::dragged_folders(&[]), None);
        assert_eq!(super::dragged_folders(std::slice::from_ref(&d1)), Some(vec![d1.clone()]));
        assert_eq!(super::dragged_folders(&[d1.clone(), d2.clone()]), Some(vec![d1.clone(), d2.clone()]));
        assert_eq!(super::dragged_folders(std::slice::from_ref(&f1)), None);
        assert_eq!(super::dragged_folders(&[d1.clone(), f1.clone()]), None);

        // Plain left drag opens folder in existing tab; right drag or Ctrl/Shift/Alt transfers into tab's folder.
        assert!(super::wants_folder_open_on_tab(false, MODIFIERKEYS_FLAGS(0)));
        assert!(!super::wants_folder_open_on_tab(true, MODIFIERKEYS_FLAGS(0)));
        assert!(!super::wants_folder_open_on_tab(false, MODIFIERKEYS_FLAGS(super::MK_CONTROL_BIT)));
        assert!(!super::wants_folder_open_on_tab(false, MODIFIERKEYS_FLAGS(super::MK_SHIFT_BIT)));
        assert!(!super::wants_folder_open_on_tab(false, MODIFIERKEYS_FLAGS(super::MK_ALT_BIT)));

        // Never return DROPEFFECT_MOVE on folder-to-tab open so sources never delete the folder.
        let all = DROPEFFECT(DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0 | DROPEFFECT_LINK.0);
        assert_eq!(super::open_tab_drop_effect(all), DROPEFFECT_LINK);
        assert_eq!(super::open_tab_drop_effect(DROPEFFECT_MOVE), DROPEFFECT_NONE);
        assert_eq!(super::open_tab_drop_effect(DROPEFFECT_COPY), DROPEFFECT_NONE);

        let _ = std::fs::remove_dir_all(&base);
    }
}
