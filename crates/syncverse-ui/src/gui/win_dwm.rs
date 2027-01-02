//! Windows 10/11 Desktop Window Manager (DWM) immersive dark titlebar & AppUserModelID support.
//!
//! Provides zero-dependency Win32 FFI bindings on Windows (`dwmapi.dll` and `shell32.dll`)
//! to enable native dark window chrome (`DWMWA_USE_IMMERSIVE_DARK_MODE`) and register
//! Syncverse's explicit taskbar grouping identifier (`Syncverse.Syncverse`), with clean
//! zero-cost no-op stubs on non-Windows platforms.

/// Explicit Windows AppUserModelID used for taskbar grouping and jump lists.
pub const SYNCVERSE_APP_USER_MODEL_ID: &str = "Syncverse.Syncverse";

/// `DWMWA_USE_IMMERSIVE_DARK_MODE` attribute ID for Windows 10 20H1 (build 19041+) and Windows 11.
pub const DWMWA_USE_IMMERSIVE_DARK_MODE_ATTR: u32 = 20;

/// Legacy `DWMWA_USE_IMMERSIVE_DARK_MODE` attribute ID for Windows 10 1903–1909 (builds 18362–18985).
pub const DWMWA_USE_IMMERSIVE_DARK_MODE_LEGACY_ATTR: u32 = 19;

/// Encodes a Rust UTF-8 string slice as a null-terminated UTF-16 (`PCWSTR`) buffer.
pub fn encode_utf16_nul(input: &str) -> Vec<u16> {
    input.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Registers Syncverse's explicit Windows `AppUserModelID` (`"Syncverse.Syncverse"`)
/// so pinned taskbar icons and notifications group under Syncverse.
///
/// No-op on non-Windows platforms.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub fn set_app_user_model_id() {
    #[link(name = "shell32")]
    extern "system" {
        fn SetCurrentProcessExplicitAppUserModelID(app_id: *const u16) -> i32;
    }

    let wide = encode_utf16_nul(SYNCVERSE_APP_USER_MODEL_ID);
    // SAFETY: `wide` is a valid, null-terminated UTF-16 buffer that outlives the Win32 call.
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(wide.as_ptr());
    }
}

/// Registers Syncverse's explicit Windows `AppUserModelID`. No-op on non-Windows platforms.
#[cfg(not(target_os = "windows"))]
pub fn set_app_user_model_id() {}

/// Applies Windows 10/11 immersive dark mode (`DWMWA_USE_IMMERSIVE_DARK_MODE`) to the
/// current process's active top-level window.
///
/// Tries attribute `20` (Windows 10 20H1+ / Windows 11) first and falls back to legacy
/// attribute `19` (Windows 10 1903–1909). Returns `true` if DWM accepted the attribute.
/// Always returns `false` on non-Windows platforms.
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub fn apply_immersive_dark_mode(dark: bool) -> bool {
    use core::ffi::c_void;

    type Hwnd = *mut c_void;

    #[link(name = "user32")]
    extern "system" {
        fn GetActiveWindow() -> Hwnd;
        fn GetForegroundWindow() -> Hwnd;
        fn GetWindowThreadProcessId(hwnd: Hwnd, lpdw_process_id: *mut u32) -> u32;
    }

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: Hwnd,
            dw_attribute: u32,
            pv_attribute: *const c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    // SAFETY: Win32 window queries take no invalid pointers and return either a valid HWND or null.
    let hwnd = unsafe {
        let active = GetActiveWindow();
        if !active.is_null() {
            active
        } else {
            let fg = GetForegroundWindow();
            if fg.is_null() {
                return false;
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(fg, &mut pid);
            if pid == std::process::id() {
                fg
            } else {
                return false;
            }
        }
    };

    let value: i32 = i32::from(dark);
    let value_ptr = (&value as *const i32).cast::<c_void>();
    let value_size = core::mem::size_of::<i32>() as u32;

    // SAFETY: `hwnd` is a non-null HWND owned by this process; `value_ptr` points to a valid
    // 4-byte `BOOL` (`i32`) matching `value_size`.
    unsafe {
        if DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE_ATTR, value_ptr, value_size)
            >= 0
        {
            return true;
        }
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE_LEGACY_ATTR,
            value_ptr,
            value_size,
        ) >= 0
    }
}

/// Applies Windows 10/11 immersive dark mode to the top-level window. No-op on non-Windows platforms.
#[cfg(not(target_os = "windows"))]
pub fn apply_immersive_dark_mode(_dark: bool) -> bool {
    false
}
