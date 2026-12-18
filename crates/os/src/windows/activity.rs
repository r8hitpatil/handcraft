//! Input-idle time and process names, read without observing any key contents.

use std::mem::size_of;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use windows_sys::Win32::Foundation::{CloseHandle, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
    SetWindowsHookExW, WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
};

static LAST_KEY_TICK: AtomicU64 = AtomicU64::new(0);
static KEY_HOOK_ACTIVE: AtomicBool = AtomicBool::new(false);
static START_KEY_HOOK: Once = Once::new();

/// Only the time of the last physical key press is stored. No key code is read.
unsafe extern "system" fn key_idle_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32
        && (wparam == WM_KEYDOWN as usize || wparam == WM_SYSKEYDOWN as usize)
        && lparam != 0
    {
        // SAFETY: `lparam` points to a valid `KBDLLHOOKSTRUCT` when `code == HC_ACTION`.
        let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        if (kb.flags & LLKHF_INJECTED) == 0 {
            // SAFETY: no arguments, always safe.
            LAST_KEY_TICK.store(unsafe { GetTickCount64() }, Ordering::Relaxed);
        }
    }
    // SAFETY: forwards the hook event to the next hook in the chain.
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

/// Starts the low-level keyboard idle-time hook thread once.
pub fn start_keyboard_idle_hook() {
    START_KEY_HOOK.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("hc-keyidle".to_string())
            .spawn(|| {
                // SAFETY: `NULL` requests the current module handle.
                let hmod = unsafe { GetModuleHandleW(std::ptr::null()) };
                // SAFETY: `key_idle_proc` has the exact `HOOKPROC` signature and a message loop follows.
                let hook =
                    unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_idle_proc), hmod, 0) };
                if hook.is_null() {
                    return;
                }
                // SAFETY: no arguments, always safe.
                LAST_KEY_TICK.store(unsafe { GetTickCount64() }, Ordering::Relaxed);
                KEY_HOOK_ACTIVE.store(true, Ordering::Release);
                // SAFETY: zeroed `MSG` is valid for `GetMessageW`.
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                // SAFETY: pumps messages for the low-level keyboard hook on this thread.
                while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {}
            });
    });
}

/// Milliseconds since the last physical key press, or `None` if the hook is inactive.
pub fn keyboard_idle_millis() -> Option<u64> {
    if !KEY_HOOK_ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    let last = LAST_KEY_TICK.load(Ordering::Relaxed);
    // SAFETY: no arguments, always safe.
    let now = unsafe { GetTickCount64() };
    Some(now.saturating_sub(last))
}

/// Milliseconds since the last keyboard or mouse input anywhere in the session.
///
/// Only a timestamp is read; no key or text is ever observed.
pub fn idle_millis() -> Option<u64> {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `info` is a valid, correctly sized out-parameter.
    let ok = unsafe { GetLastInputInfo(&mut info) };
    if ok == 0 {
        return None;
    }
    // SAFETY: no arguments, always safe.
    let now = unsafe { GetTickCount64() };
    // `dwTime` is a 32-bit tick count that wraps, so compare against the low 32 bits.
    let delta = (now as u32).wrapping_sub(info.dwTime);
    Some(u64::from(delta))
}

/// Lower-case executable name (for example `notepad.exe`) of process `pid`.
pub fn process_name(pid: u32) -> Option<String> {
    // SAFETY: plain Win32 call; the handle is closed below.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut buf = [0u16; 520];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` and `len` describe a valid writable buffer.
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
    // SAFETY: `handle` came from `OpenProcess` above.
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    let name = path.rsplit(['\\', '/']).next()?.to_ascii_lowercase();
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_time_is_readable() {
        assert!(idle_millis().is_some());
    }

    #[test]
    fn own_process_has_a_name() {
        let name = process_name(std::process::id()).expect("name");
        assert!(name.ends_with(".exe"), "{name}");
    }
}
