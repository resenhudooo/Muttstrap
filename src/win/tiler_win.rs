//! Win32 helpers for WindowTiler (monitor work area, Roblox window enumeration, placement)
//! and `bg-fps-limiter` (ToolHelp PID discovery, foreground PID, EcoQoS + priority scheduling).
//! Zero cross-process memory writes (`PROCESS_SET_INFORMATION` only for EcoQoS/priority).
use crate::window_tiler::Rect;
use std::ptr;
use windows_sys::Win32::Foundation::{CloseHandle, HWND, INVALID_HANDLE_VALUE, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, SetPriorityClass, SetProcessInformation, ProcessPowerThrottling, BELOW_NORMAL_PRIORITY_CLASS,
    NORMAL_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_SET_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    IsWindowVisible, SetWindowPos, ShowWindow, SystemParametersInfoW, SPI_GETWORKAREA, SWP_NOACTIVATE, SWP_NOZORDER,
    SW_RESTORE,
};

/// Fast in-process ToolHelp enumeration of PIDs whose executable name matches `exe_name`
/// (case-insensitive). Avoids spawning `tasklist.exe` in hot 500 ms loops.
pub fn find_pids_by_name(exe_name: &str) -> Vec<u32> {
    // SAFETY: snapshot of running processes takes no pointers.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE || snap.is_null() {
        return Vec::new();
    }
    let mut pids = Vec::new();
    // SAFETY: PROCESSENTRY32W is plain data; dwSize must be initialized before Process32FirstW.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: `snap` is valid and `entry.dwSize` is set.
    let mut ok = unsafe { Process32FirstW(snap, &mut entry) } != 0;
    while ok {
        let nul = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
        if name.eq_ignore_ascii_case(exe_name) {
            pids.push(entry.th32ProcessID);
        }
        // SAFETY: advancing snapshot iteration with the same initialized struct.
        ok = unsafe { Process32NextW(snap, &mut entry) } != 0;
    }
    // SAFETY: closing ToolHelp snapshot handle once.
    unsafe { CloseHandle(snap) };
    pids
}

/// PID owning the current foreground top-level window, if any.
pub fn foreground_pid() -> Option<u32> {
    // SAFETY: pure Win32 query.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return None;
    }
    let mut pid = 0u32;
    // SAFETY: `pid` is valid local storage.
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    (pid != 0).then_some(pid)
}

/// Primary monitor working area (excluding taskbar) via `SPI_GETWORKAREA`.
pub fn primary_work_area() -> Rect {
    let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    // SAFETY: `SPI_GETWORKAREA` writes a `RECT` into `pvParam`.
    let ok = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut rc as *mut RECT).cast(), 0) } != 0;
    if ok && rc.right > rc.left && rc.bottom > rc.top {
        Rect { x: rc.left, y: rc.top, w: rc.right - rc.left, h: rc.bottom - rc.top }
    } else {
        Rect { x: 0, y: 0, w: 1920, h: 1080 }
    }
}

/// Primary monitor working area (excluding taskbar) in exact physical pixels via
/// `MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)` and `GetMonitorInfoW`,
/// falling back to [`primary_work_area`] if unavailable.
pub fn primary_monitor_work_area() -> Rect {
    // SAFETY: `MONITORINFO::cbSize` is initialized before calling `GetMonitorInfoW`.
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        if !hmon.is_null() {
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &mut mi) != 0
                && mi.rcWork.right > mi.rcWork.left
                && mi.rcWork.bottom > mi.rcWork.top
            {
                return Rect {
                    x: mi.rcWork.left,
                    y: mi.rcWork.top,
                    w: mi.rcWork.right - mi.rcWork.left,
                    h: mi.rcWork.bottom - mi.rcWork.top,
                };
            }
        }
    }
    primary_work_area()
}

/// Enumerates visible top-level `RobloxPlayerBeta.exe` main windows matching `WINDOWSCLIENT*` /
/// `ROBLOX` class or non-empty `Roblox*` title.
pub fn find_roblox_windows() -> Vec<isize> {
    let roblox_pids = find_pids_by_name("RobloxPlayerBeta.exe");
    if roblox_pids.is_empty() {
        return Vec::new();
    }

    struct Ctx {
        pids: Vec<u32>,
        found: Vec<isize>,
    }

    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> i32 {
        // SAFETY: `data` points to `Ctx` alive for the synchronous EnumWindows call.
        let ctx = unsafe { &mut *(data as *mut Ctx) };
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if !ctx.pids.contains(&pid) {
            return 1;
        }
        let title_len = unsafe { GetWindowTextLengthW(hwnd) };
        if title_len <= 0 {
            return 1;
        }
        let mut title_buf = vec![0u16; title_len as usize + 1];
        let copied = unsafe { GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32) };
        let title = if copied > 0 { String::from_utf16_lossy(&title_buf[..copied as usize]) } else { String::new() };
        if title.is_empty() {
            return 1;
        }

        let mut class_buf = [0u16; 128];
        let class_len = unsafe { GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32) };
        let class_name = if class_len > 0 { String::from_utf16_lossy(&class_buf[..class_len as usize]) } else { String::new() };

        let class_upper = class_name.to_ascii_uppercase();
        let matches_class = class_upper.starts_with("WINDOWSCLIENT") || class_upper == "ROBLOX";
        let matches_title = title.len() >= 6 && title[..6].eq_ignore_ascii_case("Roblox");
        if matches_class || matches_title {
            ctx.found.push(hwnd as isize);
        }
        1
    }

    let mut ctx = Ctx { pids: roblox_pids, found: Vec::new() };
    // SAFETY: `ctx` outlives synchronous EnumWindows traversal.
    unsafe { EnumWindows(Some(visit), (&mut ctx as *mut Ctx) as LPARAM) };
    ctx.found
}

/// Restores a window (un-maximizing if needed) and moves/resizes it to `r` without activating it.
pub fn place_window(hwnd: isize, r: Rect) -> bool {
    let hwnd = hwnd as HWND;
    // SAFETY: plain Win32 window placement on an enumerated HWND.
    unsafe {
        ShowWindow(hwnd, SW_RESTORE);
        SetWindowPos(hwnd, ptr::null_mut(), r.x, r.y, r.w, r.h, SWP_NOZORDER | SWP_NOACTIVATE) != 0
    }
}

/// Applies or removes background EcoQoS + `BELOW_NORMAL_PRIORITY_CLASS` throttling on `pid`
/// using strictly `PROCESS_SET_INFORMATION` (zero cross-process memory access).
pub fn set_process_bg_throttle(pid: u32, throttle: bool) -> bool {
    // SAFETY: opens process with scheduling-only `PROCESS_SET_INFORMATION` access.
    let h = unsafe { OpenProcess(PROCESS_SET_INFORMATION, 0, pid) };
    if h.is_null() {
        return false;
    }
    let prio = if throttle { BELOW_NORMAL_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: if throttle { PROCESS_POWER_THROTTLING_EXECUTION_SPEED } else { 0 },
    };
    // SAFETY: `h` has PROCESS_SET_INFORMATION and `state` matches `ProcessPowerThrottling`.
    let prio_ok = unsafe { SetPriorityClass(h, prio) } != 0;
    let qos_ok = unsafe {
        SetProcessInformation(
            h,
            ProcessPowerThrottling,
            (&state as *const PROCESS_POWER_THROTTLING_STATE).cast(),
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    } != 0;
    // SAFETY: `h` opened above and closed once.
    unsafe { CloseHandle(h) };
    prio_ok || qos_ok
}

/// Hides any visible top-level windows belonging to `pid` (used for silent Self-Dumper launches).
pub fn hide_windows_for_pid(pid: u32) {
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;
    if pid == 0 {
        return;
    }
    struct Ctx {
        pid: u32,
    }
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> i32 {
        // SAFETY: `data` points to `Ctx` alive for this synchronous EnumWindows call.
        let ctx = unsafe { &*(data as *const Ctx) };
        let mut win_pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut win_pid) };
        if win_pid == ctx.pid && unsafe { IsWindowVisible(hwnd) } != 0 {
            unsafe { ShowWindow(hwnd, SW_HIDE) };
        }
        1
    }
    let mut ctx = Ctx { pid };
    // SAFETY: `ctx` outlives synchronous EnumWindows traversal.
    unsafe { EnumWindows(Some(visit), (&mut ctx as *mut Ctx) as LPARAM) };
}

/// Spawns `exe` with `SW_HIDE` initial window state (so background Self-Dumper launches never flash on screen).
pub fn spawn_hidden_gui(exe: &std::path::Path, args: &[&str], dir: &std::path::Path) -> std::io::Result<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let mut cmd_parts = Vec::with_capacity(args.len() + 1);
    cmd_parts.push(format!("\"{}\"", exe.display()));
    for a in args {
        cmd_parts.push((*a).to_owned());
    }
    let mut cmd_wide: Vec<u16> = cmd_parts.join(" ").encode_utf16().chain([0]).collect();
    let app_wide: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
    let dir_wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();

    // SAFETY: zeroed WIN32 structs initialized with explicit `cb` size before CreateProcessW.
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    si.dwFlags = STARTF_USESHOWWINDOW;
    si.wShowWindow = SW_HIDE as u16;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let ok = unsafe {
        CreateProcessW(
            app_wide.as_ptr(),
            cmd_wide.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            0,
            ptr::null(),
            dir_wide.as_ptr(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let pid = pi.dwProcessId;
    unsafe {
        if !pi.hThread.is_null() {
            CloseHandle(pi.hThread);
        }
        if !pi.hProcess.is_null() {
            CloseHandle(pi.hProcess);
        }
    }
    Ok(pid)
}
