//! Windows DWM window attributes: dark titlebar/frame (`DWMWA_USE_IMMERSIVE_DARK_MODE`) and
//! Windows 11 system backdrop (`DWMWA_SYSTEMBACKDROP_TYPE`: Mica / Acrylic / None).
use std::ffi::c_void;
use std::mem::size_of;
use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindow, GetWindowThreadProcessId, IsWindowVisible, GW_OWNER,
};

/// `DWMWA_USE_IMMERSIVE_DARK_MODE` (Win10 20H1+ / Win11).
pub const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
/// `DWMWA_SYSTEMBACKDROP_TYPE` (Win11 22H2+).
pub const DWMWA_SYSTEMBACKDROP_TYPE: u32 = 38;
/// `DWMWA_WINDOW_CORNER_PREFERENCE` (Win11) with `DWMWCP_DONOTROUND` = 1 / `DWMWCP_ROUND` = 2.
pub const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;

/// Rounds (or squares) a frameless window's own corners. Windows 11 leaves borderless popups square,
/// so a rounded card inside showed the window's square corners. No-op on Windows 10.
pub fn set_round_corners(hwnd: HWND, round: bool) -> bool {
    if hwnd.is_null() {
        return false;
    }
    let pref: i32 = if round { 2 } else { 1 };
    // SAFETY: `pref` is a 4-byte i32 matching `DWMWA_WINDOW_CORNER_PREFERENCE`.
    unsafe {
        DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &pref as *const i32 as *const c_void, size_of::<i32>() as u32) == 0
    }
}

/// `DWM_SYSTEMBACKDROP_TYPE` enum values.
pub const DWMSBT_NONE: i32 = 1;
pub const DWMSBT_MAINWINDOW: i32 = 2; // Mica
pub const DWMSBT_TRANSIENTWINDOW: i32 = 3; // Acrylic

/// Backdrop modes exposed in Appearance settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backdrop {
    Default,
    Mica,
    Acrylic,
    Solid,
}

impl Backdrop {
    pub fn from_name(name: &str) -> Self {
        match name.trim() {
            "Mica" => Self::Mica,
            "Acrylic" => Self::Acrylic,
            "Solid" => Self::Solid,
            _ => Self::Default,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Mica => "Mica",
            Self::Acrylic => "Acrylic",
            Self::Solid => "Solid",
        }
    }

    pub fn dwm_type(self) -> i32 {
        match self {
            Self::Mica => DWMSBT_MAINWINDOW,
            Self::Acrylic => DWMSBT_TRANSIENTWINDOW,
            Self::Default | Self::Solid => DWMSBT_NONE,
        }
    }
}

/// Finds the current process's main top-level `HWND`, if one has been created.
pub fn current_process_hwnd() -> Option<HWND> {
    struct Search {
        pid: u32,
        visible: HWND,
        fallback: HWND,
    }
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> i32 {
        // SAFETY: `data` points to `Search` on the caller's stack for the duration of `EnumWindows`.
        let s = unsafe { &mut *(data as *mut Search) };
        let mut owner_pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut owner_pid) };
        if owner_pid != s.pid {
            return 1;
        }
        // Prefer an unowned top-level window.
        let is_unowned = unsafe { GetWindow(hwnd, GW_OWNER) }.is_null();
        if is_unowned && unsafe { IsWindowVisible(hwnd) } != 0 {
            s.visible = hwnd;
            return 0;
        }
        if is_unowned && s.fallback.is_null() {
            s.fallback = hwnd;
        }
        1
    }

    // SAFETY: plain Win32 query for current process id.
    let pid = unsafe { GetCurrentProcessId() };
    let mut s = Search { pid, visible: std::ptr::null_mut(), fallback: std::ptr::null_mut() };
    // SAFETY: callback accesses only `s`, which outlives this synchronous call.
    unsafe { EnumWindows(Some(visit), &mut s as *mut Search as LPARAM) };
    if !s.visible.is_null() {
        Some(s.visible)
    } else if !s.fallback.is_null() {
        Some(s.fallback)
    } else {
        None
    }
}

/// Applies `DWMWA_USE_IMMERSIVE_DARK_MODE` and `DWMWA_SYSTEMBACKDROP_TYPE` to the current
/// process's main window. Returns `true` only when a native Mica/Acrylic backdrop was applied
/// with `S_OK` (`0`), signaling that `bg.png` may be hidden.
pub fn apply_backdrop(backdrop: Backdrop, dark_mode: bool) -> bool {
    let Some(hwnd) = current_process_hwnd() else {
        return false;
    };
    apply_backdrop_to_hwnd(hwnd, backdrop, dark_mode)
}

/// Applies DWM attributes to a specific `HWND`. Returns `true` when Mica/Acrylic succeeded (`0`).
pub fn apply_backdrop_to_hwnd(hwnd: HWND, backdrop: Backdrop, dark_mode: bool) -> bool {
    if hwnd.is_null() {
        return false;
    }
    let dark: i32 = i32::from(dark_mode);
    // SAFETY: `dark` is a 4-byte i32 matching `DWMWA_USE_IMMERSIVE_DARK_MODE`.
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const i32 as *const c_void,
            size_of::<i32>() as u32,
        )
    };

    let sb_type = backdrop.dwm_type();
    // SAFETY: `sb_type` is a 4-byte i32 matching `DWMWA_SYSTEMBACKDROP_TYPE`.
    let hr = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &sb_type as *const i32 as *const c_void,
            size_of::<i32>() as u32,
        )
    };
    matches!(backdrop, Backdrop::Mica | Backdrop::Acrylic) && hr == 0
}
