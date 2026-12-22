//! Windows 11 acrylic backdrop and reduced-motion detection.

use std::ffi::c_void;
use std::mem::size_of;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows_sys::Win32::UI::Controls::MARGINS;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetWindowLongPtrW, SPI_GETCLIENTAREAANIMATION, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, SystemParametersInfoW,
    WS_CAPTION, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_SYSMENU, WS_THICKFRAME,
};

/// DWM system backdrop type: transient acrylic (`DWMSBT_TRANSIENTWINDOW = 3`).
const DWMSBT_TRANSIENTWINDOW: i32 = 3;

/// Removes the hidden Win32 title bar styles from a frameless popup window and requests rounded corners.
pub fn remove_caption(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let hwnd = hwnd as HWND;
    let strip =
        (WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_THICKFRAME) as isize;
    let check = (WS_CAPTION | WS_SYSMENU) as isize;
    // SAFETY: `hwnd` is a valid top-level window handle provided by the Slint/winit event loop.
    // Checking `WS_CAPTION | WS_SYSMENU` first makes repeated calls cheap and avoids resize loops.
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        if style & check == 0 {
            return;
        }
        SetWindowLongPtrW(hwnd, GWL_STYLE, style & !strip);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
        let corner = DWMWCP_ROUND;
        // Intentionally ignore: rounded corner preference is unsupported on Windows 10.
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&raw const corner).cast::<c_void>(),
            size_of::<i32>() as u32,
        );
    }
}

/// Applies Windows 11 acrylic backdrop and dark mode frame to `hwnd`.
///
/// Returns `false` on Windows 10 or if DWM refuses the backdrop attribute.
pub fn apply_acrylic(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    let hwnd = hwnd as HWND;
    unsafe {
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            (&raw const dark).cast::<c_void>(),
            size_of::<i32>() as u32,
        );

        let backdrop = DWMSBT_TRANSIENTWINDOW;
        let hr_backdrop = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE as u32,
            (&raw const backdrop).cast::<c_void>(),
            size_of::<i32>() as u32,
        );
        if hr_backdrop < 0 {
            return false;
        }

        let margins = MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        };
        let hr_margins = DwmExtendFrameIntoClientArea(hwnd, &raw const margins);
        hr_margins >= 0
    }
}

/// Returns `true` when Windows "Animation effects" are disabled.
pub fn prefers_reduced_motion() -> bool {
    let mut anim_enabled: i32 = 1;
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&raw mut anim_enabled).cast::<c_void>(),
            0,
        )
    };
    ok != 0 && anim_enabled == 0
}
