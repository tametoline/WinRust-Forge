use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::{
        Dwm::{
            DWMWA_CAPTION_COLOR, DWMWA_COLOR_DEFAULT, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
            DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
        },
        Gdi::{RDW_FRAME, RDW_INVALIDATE, RedrawWindow},
    },
    UI::Controls::MARGINS,
};

/// Applies Windows 11 dark immersive frame, subtle 1px top DWM border/shadow for our borderless integrated chrome,
/// and dark theme for popup menus.
pub(super) fn apply(hwnd: HWND) {
    let (dark, caption, text) = if winrust_common::style::high_contrast() {
        (false, DWMWA_COLOR_DEFAULT, DWMWA_COLOR_DEFAULT)
    } else {
        (true, 0x0022_2020, 0x00F3_F3F3)
    };
    let set = |attr: i32, value: u32| unsafe {
        DwmSetWindowAttribute(hwnd, attr as u32, (&raw const value).cast(), size_of::<u32>() as u32)
    };
    set(DWMWA_USE_IMMERSIVE_DARK_MODE, u32::from(dark));
    set(DWMWA_CAPTION_COLOR, caption);
    set(DWMWA_TEXT_COLOR, text);
    // Keep 1px DWM shadow/border cleanly around our custom titlebar without drawing OS chrome over it.
    let m = MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 1, cyBottomHeight: 0 };
    unsafe { DwmExtendFrameIntoClientArea(hwnd, &m) };
    winrust_common::style::menus();
}

pub(super) fn refresh(hwnd: HWND) {
    winrust_common::style::reload();
    apply(hwnd);
    unsafe { RedrawWindow(hwnd, std::ptr::null(), std::ptr::null_mut(), RDW_FRAME | RDW_INVALIDATE) };
}
