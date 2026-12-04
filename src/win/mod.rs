//! Every Windows-specific call lives here, so the rest of the code reads as plain logic.
//! Process kills and registry writes go through the built-in `taskkill` and `reg` tools;
//! process lookup, window checks, process times, named mutexes and the clock use the Win32 API.
pub mod dpapi;
pub mod dwm;
pub mod elevation;
pub mod file_dialog;
pub mod hook;
pub mod hw_probe;
pub mod media;
pub mod mem;
pub mod pipe;
pub mod proxy;
pub mod reparse;
pub mod shell_link;
pub mod tiler_win;
pub mod tray;

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, FILETIME, HANDLE};

/// Stops helper tools from flashing a console window.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn run(program: &str, args: &[&str]) -> Option<Output> {
    Command::new(program).args(args).creation_flags(CREATE_NO_WINDOW).output().ok()
}

/// Pids of the running processes with one of these image names (case-insensitive).
/// In-process ToolHelp walk (a few ms); spawning `tasklist` took ~800 ms and froze the UI.
pub fn pids_named(names: &[&str]) -> Vec<u32> {
    names.iter().flat_map(|n| tiler_win::find_pids_by_name(n)).collect()
}

/// First Windows display language, e.g. `tr-TR` (`GetUserPreferredUILanguages`).
pub fn ui_language() -> Option<String> {
    use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    let (mut count, mut len) = (0u32, 0u32);
    // SAFETY: size query; a null buffer asks only for the required length.
    if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, std::ptr::null_mut(), &mut len) } == 0 || len == 0 {
        return None;
    }
    let mut buf = vec![0u16; len as usize];
    // SAFETY: `buf` holds exactly the `len` UTF-16 units the size query reported.
    if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buf.as_mut_ptr(), &mut len) } == 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    (end > 0).then(|| String::from_utf16_lossy(&buf[..end]))
}

/// True when any process with one of these image names is running (case-insensitive).
pub fn any_running(names: &[&str]) -> bool {
    !pids_named(names).is_empty()
}

/// Asks the processes to close (`force` = kill them and their child processes).
pub fn close_processes(names: &[&str], force: bool) {
    let mut args = vec![];
    if force {
        args.extend(["/F", "/T"]);
    }
    for n in names {
        args.extend(["/IM", n]);
    }
    let _ = run("taskkill", &args);
}

/// Kills one process and its child processes.
pub fn kill_pid(pid: u32) {
    let _ = run("taskkill", &["/F", "/T", "/PID", &pid.to_string()]);
}

/// True when `a` and `b` refer to the same Windows executable path (case-insensitive).
pub fn same_exe_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    let norm = |p: &std::path::Path| {
        let s = p.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned()
    };
    if norm(a) == norm(b) {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => norm(&ca) == norm(&cb),
        _ => false,
    }
}

/// Closes any OTHER running process whose executable matches `target_exe` (never `current_pid` or
/// self), waiting up to 2 seconds per matching process for lock release. Returns count closed.
pub fn close_other_muttstrap(current_pid: u32, target_exe: &std::path::Path) -> usize {
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };

    let exe_name = target_exe
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Muttstrap.exe");
    let self_pid = std::process::id();
    let mut closed = 0usize;
    for pid in pids_named(&[exe_name]) {
        if pid == 0 || pid == current_pid || pid == self_pid {
            continue;
        }
        let Some(img) = process_image(pid) else {
            continue;
        };
        if !same_exe_path(&img, target_exe) {
            continue;
        }
        // SAFETY: plain Win32 call; null handle means process exited or is inaccessible.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
        if handle.is_null() {
            continue;
        }
        // SAFETY: `handle` came from OpenProcess above with TERMINATE | SYNCHRONIZE and is closed once.
        let exited = unsafe {
            let _ = TerminateProcess(handle, 0);
            let wait = WaitForSingleObject(handle, 2_000);
            CloseHandle(handle);
            wait == WAIT_OBJECT_0
        };
        if exited {
            closed += 1;
        }
    }
    closed
}

#[cfg(test)]
pub fn spawn_hidden_piped(exe: &std::path::Path, args: &[&str]) -> std::io::Result<std::process::Child> {
    Command::new(exe)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
}

/// Sets a REG_SZ value under HKEY_CURRENT_USER, creating the key if needed.
/// An empty `name` sets the key's (Default) value.
pub fn set_user_reg_string(key: &str, name: &str, value: &str) -> bool {
    let key = format!(r"HKCU\{key}");
    let name_args: &[&str] = if name.is_empty() { &["/ve"] } else { &["/v", name] };
    let args = [&["add", key.as_str()][..], name_args, &["/t", "REG_SZ", "/d", value, "/f"]].concat();
    run("reg", &args).is_some_and(|o| o.status.success())
}

/// Deletes a key and everything under it from HKEY_CURRENT_USER. A missing key counts as done.
pub fn delete_user_reg_tree(key: &str) -> bool {
    let key = format!(r"HKCU\{key}");
    if run("reg", &["query", &key]).is_some_and(|o| !o.status.success()) {
        return true; // not there
    }
    run("reg", &["delete", &key, "/f"]).is_some_and(|o| o.status.success())
}

/// Opens an https URL in the user's default browser (does not wait for it).
pub fn open_in_browser(url: &str) {
    // explorer hands the URL to the default browser; no shell, so the URL cannot run commands
    if let Err(e) = Command::new("explorer").arg(url).spawn() {
        eprintln!("could not open the browser: {e}");
    }
}

/// Shows a blocking error message box (used when there is no main window to show it in).
pub fn show_error(title: &str, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (title, text) = (wide(title), wide(text));
    // SAFETY: both buffers are NUL-terminated UTF-16 and outlive this synchronous call.
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR) };
}

/// Asks a blocking Yes/No question above every window (the splash is always-on-top); true = Yes.
pub fn ask_yes_no(title: &str, text: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDYES, MB_ICONWARNING, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO,
    };
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (title, text) = (wide(title), wide(text));
    let flags = MB_YESNO | MB_ICONWARNING | MB_TOPMOST | MB_SETFOREGROUND;
    // SAFETY: both buffers are NUL-terminated UTF-16 and outlive this synchronous call.
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), flags) == IDYES }
}

/// Minor part of an exe's file version (Roblox `0.701.0.x` -> 701), from its version resource.
pub fn exe_version_minor(path: &std::path::Path) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: `wide` is NUL-terminated; the handle out-pointer may be null.
    let size = unsafe { GetFileVersionInfoSizeW(wide.as_ptr(), std::ptr::null_mut()) };
    if size == 0 {
        return None;
    }
    let mut block = vec![0u8; size as usize];
    // SAFETY: `block` is exactly `size` bytes, as the call requires.
    if unsafe { GetFileVersionInfoW(wide.as_ptr(), 0, size, block.as_mut_ptr().cast()) } == 0 {
        return None;
    }
    let root = [u16::from(b'\\'), 0];
    let (mut info, mut len) = (std::ptr::null_mut(), 0u32);
    // SAFETY: `block` holds the version resource just read; `info` points into it on success.
    let found = unsafe { VerQueryValueW(block.as_ptr().cast(), root.as_ptr(), &mut info, &mut len) } != 0;
    if !found || info.is_null() || (len as usize) < size_of::<VS_FIXEDFILEINFO>() {
        return None;
    }
    // SAFETY: VerQueryValueW returned a pointer to a VS_FIXEDFILEINFO inside `block`, which is alive.
    let fixed = unsafe { std::ptr::read_unaligned(info.cast::<VS_FIXEDFILEINFO>()) };
    Some(fixed.dwFileVersionMS & 0xFFFF)
}

/// Starts `exe args` in the background without a console window and without waiting for it.
pub fn spawn_hidden(exe: &std::path::Path, args: &[&str]) -> std::io::Result<()> {
    Command::new(exe).args(args).creation_flags(CREATE_NO_WINDOW).spawn().map(drop)
}

/// Bytes free for this user on the drive holding `dir` (which must exist), or None if unknown.
pub fn free_disk_space(dir: &std::path::Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: `wide` is NUL-terminated and outlives the call; the unused outputs may be null.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
    (ok != 0).then_some(free)
}

/// Sets or clears only FILE_ATTRIBUTE_READONLY; the file's other attributes are kept.
pub fn set_read_only(path: &std::path::Path, on: bool) -> std::io::Result<()> {
    let mut perm = std::fs::metadata(path)?.permissions();
    if perm.readonly() != on {
        // Windows: this flips only the read-only attribute (the lint is about Unix modes)
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(on);
        std::fs::set_permissions(path, perm)?;
    }
    Ok(())
}

/// True once the process owns a visible top-level window (Roblox has finished starting).
pub fn has_visible_window(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId, IsWindowVisible};

    struct Search {
        pid: u32,
        found: bool,
    }
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> i32 {
        // SAFETY: `data` is the &mut Search passed to EnumWindows below, alive for the whole call.
        let s = unsafe { &mut *(data as *mut Search) };
        let mut owner = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut owner) };
        if owner == s.pid && unsafe { IsWindowVisible(hwnd) } != 0 {
            s.found = true;
            return 0; // stop enumerating
        }
        1
    }
    let mut s = Search { pid, found: false };
    // SAFETY: the callback only touches `s`, which outlives this synchronous call.
    unsafe { EnumWindows(Some(visit), &mut s as *mut Search as LPARAM) };
    s.found
}

/// Runs `f` with a query-only handle to process `pid`, closing it afterwards. None = no access or no process.
fn with_process<T>(pid: u32, f: impl FnOnce(HANDLE) -> Option<T>) -> Option<T> {
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: plain FFI call; a null result is handled below.
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return None;
    }
    let out = f(h);
    // SAFETY: `h` came from OpenProcess above and is closed exactly once.
    unsafe { CloseHandle(h) };
    out
}

/// When process `pid` started, as a raw UTC FILETIME (100 ns units since 1601).
pub fn process_start_filetime(pid: u32) -> Option<u64> {
    use windows_sys::Win32::System::Threading::GetProcessTimes;
    with_process(pid, |h| {
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: `h` is a live process handle and every out pointer is a local FILETIME.
        let ok = unsafe { GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) } != 0;
        ok.then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    })
}

/// Resident working set (RAM) of process `pid` in MiB, or None if unavailable.
pub fn process_working_set_mb(pid: u32) -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    if pid == 0 {
        return None;
    }
    with_process(pid, |h| {
        // SAFETY: PROCESS_MEMORY_COUNTERS is plain POD data; cb is set to its exact byte size.
        let mut pmc: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        // SAFETY: `h` is a valid process handle and `pmc` outlives this synchronous call.
        let ok = unsafe { K32GetProcessMemoryInfo(h, &mut pmc, pmc.cb) } != 0;
        ok.then_some((pmc.WorkingSetSize as u64) / (1024 * 1024))
    })
}

/// Full path of the exe that process `pid` runs from.
pub fn process_image(pid: u32) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Threading::{QueryFullProcessImageNameW, PROCESS_NAME_WIN32};
    with_process(pid, |h| {
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        // SAFETY: `buf` holds `len` u16s and the call writes at most that many.
        let ok = unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) } != 0;
        ok.then(|| PathBuf::from(std::ffi::OsString::from_wide(&buf[..len as usize])))
    })
}

/// A named mutex and event kept open (the mutex also owned, when this process created it) until dropped.
pub struct NamedLock {
    mutex: HANDLE,
    event: HANDLE,
    /// True when this process created the mutex and so owns it; false when it already existed.
    pub owned: bool,
}

/// Creates or opens the named mutex and event. Call it from the thread that will drop the lock:
/// only the owning thread can release a mutex.
pub fn hold_named_lock(mutex_name: &str, event_name: &str) -> Option<NamedLock> {
    use windows_sys::Win32::System::Threading::{CreateEventW, CreateMutexW};
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (m, e) = (wide(mutex_name), wide(event_name));
    // SAFETY: names are NUL-terminated UTF-16 buffers alive for the call; null attributes = defaults.
    let mutex = unsafe { CreateMutexW(std::ptr::null(), 1, m.as_ptr()) };
    // SAFETY: read right after CreateMutexW, it says whether the mutex already existed.
    let owned = !mutex.is_null() && unsafe { GetLastError() } != ERROR_ALREADY_EXISTS;
    // SAFETY: as above; auto-reset, initially unsignalled.
    let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, e.as_ptr()) };
    let lock = NamedLock { mutex, event, owned };
    // on failure `lock` is dropped here, which closes whichever handle did open
    (!mutex.is_null() && !event.is_null()).then_some(lock)
}

// SAFETY: kernel object handles are process-wide; moving them to another thread is fine.
unsafe impl Send for NamedLock {}

impl Drop for NamedLock {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Threading::ReleaseMutex;
        // SAFETY: the handles came from hold_named_lock and are released and closed exactly once, here.
        unsafe {
            if self.owned {
                ReleaseMutex(self.mutex);
            }
            for h in [self.mutex, self.event] {
                if !h.is_null() {
                    CloseHandle(h);
                }
            }
        }
    }
}

/// True when process `pid` exists and has not exited (`STILL_ACTIVE`).
pub fn is_pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::System::Threading::GetExitCodeProcess;
    const STILL_ACTIVE: u32 = 259;
    if pid == 0 {
        return false;
    }
    with_process(pid, |h| {
        let mut code = 0u32;
        // SAFETY: `h` is a live process handle and `code` is a local u32 out pointer.
        let ok = unsafe { GetExitCodeProcess(h, &mut code) } != 0;
        Some(ok && code == STILL_ACTIVE)
    })
    .unwrap_or(false)
}

/// True when a named Win32 mutex currently exists (without creating it).
pub fn mutex_exists(name: &str) -> bool {
    use windows_sys::Win32::System::Threading::OpenMutexW;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    if name.is_empty() {
        return false;
    }
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: `wide` is NUL-terminated UTF-16 alive for the call.
    let h = unsafe { OpenMutexW(SYNCHRONIZE, 0, wide.as_ptr()) };
    if h.is_null() {
        return false;
    }
    // SAFETY: `h` was returned by OpenMutexW and is closed exactly once.
    unsafe { CloseHandle(h) };
    true
}

/// Local wall-clock time as (hour, minute, second).
pub fn local_hms() -> (u16, u16, u16) {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: SYSTEMTIME is plain data, so all-zero is valid; GetLocalTime fills it in.
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    (t.wHour, t.wMinute, t.wSecond)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_file_version_minor_of_a_system_dll() {
        let windir = std::env::var_os("WINDIR").expect("WINDIR");
        let kernel32 = std::path::PathBuf::from(windir).join("System32").join("kernel32.dll");
        assert!(exe_version_minor(&kernel32).is_some());
        assert_eq!(exe_version_minor(std::path::Path::new(r"C:\definitely\missing.exe")), None);
    }

    #[test]
    fn sees_own_process_and_no_window_for_bogus_pid() {
        let me = std::env::current_exe().unwrap();
        let name = me.file_name().unwrap().to_str().unwrap();
        assert!(any_running(&[name]));
        assert!(pids_named(&[name]).contains(&std::process::id()));
        assert!(!has_visible_window(u32::MAX - 3));
    }

    #[test]
    fn reads_free_disk_space() {
        assert!(free_disk_space(&std::env::temp_dir()).is_some_and(|b| b > 0));
        assert_eq!(free_disk_space(std::path::Path::new(r"Q:\muttstrap\does\not\exist")), None);
    }

    #[test]
    fn reads_own_start_time_and_image() {
        let me = std::process::id();
        assert!(process_start_filetime(me).is_some_and(|ft| ft > 0));
        assert_eq!(process_image(me), std::env::current_exe().ok());
        assert_eq!(process_start_filetime(u32::MAX - 3), None);
    }

    #[test]
    fn named_lock_owned_only_by_its_creator() {
        let (m, e) = (format!("Local\\muttstrap-test-m-{}", std::process::id()), format!("Local\\muttstrap-test-e-{}", std::process::id()));
        let first = hold_named_lock(&m, &e).unwrap();
        assert!(first.owned);
        assert!(!hold_named_lock(&m, &e).unwrap().owned, "already exists");
        drop(first);
        assert!(hold_named_lock(&m, &e).unwrap().owned, "released on drop");
    }
}
