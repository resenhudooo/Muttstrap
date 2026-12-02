//! Pure Win32 Windows 11 system tray icon (`Shell_NotifyIconW`), native toast/balloon notifications
//! (`NIF_INFO`), `SetCurrentProcessExplicitAppUserModelID`, and Win32 clipboard helper.
use std::mem::size_of;
use std::ptr;
use std::sync::{mpsc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use windows_sys::Win32::Foundation::{GetLastError, GlobalFree, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::UI::Shell::{
    ExtractIconExW, SetCurrentProcessExplicitAppUserModelID, Shell_NotifyIconW, NIF_ICON, NIF_INFO,
    NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_LARGE_ICON, NIIF_USER, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NIM_SETVERSION, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, LoadIconW, PostMessageW,
    PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenuEx,
    TranslateMessage, HICON, IDI_APPLICATION, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE,
    WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_RBUTTONUP, WNDCLASSW,
};

pub const APP_USER_MODEL_ID: &str = "Muttstrap.App";

const TRAY_UID: u32 = 1;
const WM_TRAYICON: u32 = WM_APP + 42;
const WM_TRAY_UPDATE: u32 = WM_APP + 43;
const WM_TRAY_NOTIFY: u32 = WM_APP + 44;

const CMD_OPEN: u32 = 1001;
const CMD_COPY_LINK: u32 = 1002;
const CMD_REJOIN: u32 = 1003;
const CMD_LAUNCH_ROBLOX: u32 = 1004;
const CMD_LAUNCH_STUDIO: u32 = 1005;
const CMD_KILL_ROBLOX: u32 = 1006;
const CMD_QUIT: u32 = 1007;
const CMD_SERVER_DETAILS: u32 = 1008;

const CF_UNICODETEXT: u32 = 13;

/// User actions triggered from the Windows 11 system tray menu or double-click.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    OpenWindow,
    ServerDetails,
    CopyServerLink,
    RejoinServer,
    LaunchRoblox,
    LaunchStudio,
    KillRoblox,
    Quit,
}

/// Snapshot of state displayed in the tray tooltip & context menu header.
#[derive(Clone, Debug)]
pub struct TrayDisplayState {
    pub tooltip: String,
    pub header: String,
    pub in_game: bool,
    pub can_copy_link: bool,
}

impl Default for TrayDisplayState {
    fn default() -> Self {
        Self {
            tooltip: "Muttstrap".into(),
            header: "Muttstrap — Idle".into(),
            in_game: false,
            can_copy_link: false,
        }
    }
}

struct PendingToast {
    title: String,
    body: String,
}

struct SharedState {
    display: TrayDisplayState,
    pending_toast: Option<PendingToast>,
    taskbar_created_msg: u32,
    icon: usize,
    sender: Option<mpsc::Sender<TrayCommand>>,
}

static SHARED: OnceLock<Mutex<SharedState>> = OnceLock::new();

fn shared() -> &'static Mutex<SharedState> {
    SHARED.get_or_init(|| {
        Mutex::new(SharedState {
            display: TrayDisplayState::default(),
            pending_toast: None,
            taskbar_created_msg: 0,
            icon: 0,
            sender: None,
        })
    })
}

fn wide_str(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_wide_into(dst: &mut [u16], src: &str) {
    dst.fill(0);
    let max = dst.len().saturating_sub(1);
    for (i, unit) in src.encode_utf16().take(max).enumerate() {
        dst[i] = unit;
    }
}

/// Sets the process-wide Windows 11 AppUserModelID (`Muttstrap.App`) so notifications and taskbar
/// grouping bind cleanly to Muttstrap's Start Menu shortcut.
pub fn set_app_user_model_id(app_id: &str) {
    let w = wide_str(app_id);
    // SAFETY: `w` is NUL-terminated UTF-16 alive for the synchronous Shell32 call.
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(w.as_ptr());
    }
}

/// Copies UTF-8 text onto the Windows clipboard as `CF_UNICODETEXT`.
pub fn copy_clipboard_text(text: &str) -> bool {
    let wide = wide_str(text);
    let byte_len = wide.len() * size_of::<u16>();
    // SAFETY: standard Win32 clipboard sequence; ownership of `hmem` passes to Windows on success.
    unsafe {
        if OpenClipboard(ptr::null_mut()) == 0 {
            return false;
        }
        let _ = EmptyClipboard();
        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if hmem.is_null() {
            let _ = CloseClipboard();
            return false;
        }
        let locked = GlobalLock(hmem) as *mut u16;
        if locked.is_null() {
            let _ = GlobalFree(hmem);
            let _ = CloseClipboard();
            return false;
        }
        ptr::copy_nonoverlapping(wide.as_ptr(), locked, wide.len());
        let _ = GlobalUnlock(hmem);
        let ok = !SetClipboardData(CF_UNICODETEXT, hmem).is_null();
        if !ok {
            let _ = GlobalFree(hmem);
        }
        let _ = CloseClipboard();
        ok
    }
}

fn load_app_icon() -> HICON {
    if let Ok(exe) = std::env::current_exe() {
        let w = wide_str(&exe.to_string_lossy());
        let mut small: HICON = ptr::null_mut();
        // SAFETY: `w` is NUL-terminated UTF-16; `ExtractIconExW` extracts embedded icon #0 if present.
        let count = unsafe { ExtractIconExW(w.as_ptr(), 0, ptr::null_mut(), &mut small, 1) };
        if count > 0 && !small.is_null() {
            return small;
        }
    }
    // SAFETY: stock Win32 application icon fallback.
    unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION) }
}

fn add_tray_icon(hwnd: HWND, icon: HICON, tooltip: &str) {
    // SAFETY: zeroed `NOTIFYICONDATAW` initialized with `cbSize` and valid fields.
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_UID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        nid.uCallbackMessage = WM_TRAYICON;
        nid.hIcon = icon;
        copy_wide_into(&mut nid.szTip, tooltip);
        Shell_NotifyIconW(NIM_ADD, &nid);
        nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        Shell_NotifyIconW(NIM_SETVERSION, &nid);
    }
}

fn update_tray_tooltip(hwnd: HWND, tooltip: &str) {
    // SAFETY: zeroed `NOTIFYICONDATAW` initialized with `cbSize`.
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_UID;
        nid.uFlags = NIF_TIP | NIF_SHOWTIP;
        copy_wide_into(&mut nid.szTip, tooltip);
        Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn show_tray_balloon(hwnd: HWND, icon: HICON, title: &str, body: &str) {
    // SAFETY: zeroed `NOTIFYICONDATAW` initialized with `cbSize` and NUL-terminated UTF-16 buffers.
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_UID;
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_USER | NIIF_LARGE_ICON;
        nid.hBalloonIcon = icon;
        copy_wide_into(&mut nid.szInfoTitle, title);
        copy_wide_into(&mut nid.szInfo, body);
        Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn delete_tray_icon(hwnd: HWND) {
    // SAFETY: removes the icon registered for `(hwnd, TRAY_UID)`.
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_UID;
        Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

fn show_context_menu(hwnd: HWND) {
    let (display, sender) = {
        let g = shared().lock().unwrap_or_else(|p| p.into_inner());
        (g.display.clone(), g.sender.clone())
    };
    // SAFETY: Win32 popup menu creation, display, and destruction on the owning window thread.
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let add_item = |flags: u32, id: usize, text: &str| {
            let w = wide_str(text);
            AppendMenuW(menu, flags, id, w.as_ptr());
        };
        add_item(MF_STRING | MF_GRAYED, 0, &display.header);
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        add_item(MF_STRING, CMD_OPEN as usize, "Open Muttstrap");
        add_item(
            MF_STRING | if display.in_game { 0 } else { MF_GRAYED },
            CMD_SERVER_DETAILS as usize,
            "Server Details",
        );
        add_item(
            MF_STRING | if display.can_copy_link { 0 } else { MF_GRAYED },
            CMD_COPY_LINK as usize,
            "Copy Server Link",
        );
        add_item(
            MF_STRING | if display.in_game { 0 } else { MF_GRAYED },
            CMD_REJOIN as usize,
            "Rejoin Current Server",
        );
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        add_item(MF_STRING, CMD_LAUNCH_ROBLOX as usize, "Launch Roblox");
        add_item(MF_STRING, CMD_LAUNCH_STUDIO as usize, "Launch Roblox Studio");
        add_item(MF_STRING, CMD_KILL_ROBLOX as usize, "Close Running Roblox");
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        add_item(MF_STRING, CMD_QUIT as usize, "Quit Muttstrap");

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD,
            pt.x,
            pt.y,
            hwnd,
            ptr::null(),
        ) as u32;
        DestroyMenu(menu);

        let action = match cmd {
            CMD_OPEN => Some(TrayCommand::OpenWindow),
            CMD_SERVER_DETAILS => Some(TrayCommand::ServerDetails),
            CMD_COPY_LINK => Some(TrayCommand::CopyServerLink),
            CMD_REJOIN => Some(TrayCommand::RejoinServer),
            CMD_LAUNCH_ROBLOX => Some(TrayCommand::LaunchRoblox),
            CMD_LAUNCH_STUDIO => Some(TrayCommand::LaunchStudio),
            CMD_KILL_ROBLOX => Some(TrayCommand::KillRoblox),
            CMD_QUIT => Some(TrayCommand::Quit),
            _ => None,
        };
        if let (Some(tx), Some(act)) = (sender, action) {
            let _ = tx.send(act);
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let taskbar_msg = shared().lock().unwrap_or_else(|p| p.into_inner()).taskbar_created_msg;
    if taskbar_msg != 0 && msg == taskbar_msg {
        let (icon, tip) = {
            let g = shared().lock().unwrap_or_else(|p| p.into_inner());
            (g.icon as HICON, g.display.tooltip.clone())
        };
        add_tray_icon(hwnd, icon, &tip);
        return 0;
    }

    match msg {
        WM_TRAYICON => {
            let event = (lparam as u32) & 0xFFFF;
            if event == WM_LBUTTONDBLCLK {
                let tx = shared().lock().unwrap_or_else(|p| p.into_inner()).sender.clone();
                if let Some(tx) = tx {
                    let _ = tx.send(TrayCommand::OpenWindow);
                }
            } else if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                show_context_menu(hwnd);
            }
            0
        }
        WM_TRAY_UPDATE => {
            let tip = shared().lock().unwrap_or_else(|p| p.into_inner()).display.tooltip.clone();
            update_tray_tooltip(hwnd, &tip);
            0
        }
        WM_TRAY_NOTIFY => {
            let (icon, toast) = {
                let mut g = shared().lock().unwrap_or_else(|p| p.into_inner());
                (g.icon as HICON, g.pending_toast.take())
            };
            if let Some(t) = toast {
                show_tray_balloon(hwnd, icon, &t.title, &t.body);
            }
            0
        }
        WM_CLOSE => {
            delete_tray_icon(hwnd);
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Live handle to the background Windows 11 system tray thread.
pub struct TrayHandle {
    hwnd: usize,
    thread: Option<JoinHandle<()>>,
}

impl TrayHandle {
    /// Spawns the hidden tray message window and registers the system tray icon.
    pub fn spawn(sender: mpsc::Sender<TrayCommand>) -> Result<Self, String> {
        let (ready_tx, ready_rx) = mpsc::channel::<Result<usize, String>>();
        {
            let mut g = shared().lock().unwrap_or_else(|p| p.into_inner());
            g.sender = Some(sender);
        }

        let thread = thread::spawn(move || {
            // SAFETY: standard Win32 message-only window registration and message loop.
            unsafe {
                let hinstance: HINSTANCE = GetModuleHandleW(ptr::null());
                let class_name = wide_str("MuttstrapTrayHiddenWnd");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(tray_wnd_proc),
                    hInstance: hinstance,
                    lpszClassName: class_name.as_ptr(),
                    ..std::mem::zeroed()
                };
                let atom = RegisterClassW(&wc);
                // ERROR_CLASS_ALREADY_EXISTS (1410) is harmless on re-spawn
                if atom == 0 && GetLastError() != 1410 {
                    let _ = ready_tx.send(Err("RegisterClassW failed for tray window".into()));
                    return;
                }

                let title = wide_str("MuttstrapTray");
                let hwnd = CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    hinstance,
                    ptr::null(),
                );
                if hwnd.is_null() {
                    let _ = ready_tx.send(Err("CreateWindowExW failed for tray window".into()));
                    return;
                }

                let taskbar_msg_w = wide_str("TaskbarCreated");
                let taskbar_msg = RegisterWindowMessageW(taskbar_msg_w.as_ptr());
                let icon = load_app_icon();
                let tip = {
                    let mut g = shared().lock().unwrap_or_else(|p| p.into_inner());
                    g.taskbar_created_msg = taskbar_msg;
                    g.icon = icon as usize;
                    g.display.tooltip.clone()
                };
                add_tray_icon(hwnd, icon, &tip);
                let _ = ready_tx.send(Ok(hwnd as usize));

                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                delete_tray_icon(hwnd);
                if !icon.is_null() {
                    let _ = DestroyIcon(icon);
                }
            }
        });

        let hwnd = ready_rx
            .recv()
            .map_err(|_| "Tray thread exited before ready".to_owned())??;
        Ok(Self { hwnd, thread: Some(thread) })
    }

    /// Updates tooltip and context menu header live.
    pub fn set_display(&self, display: TrayDisplayState) {
        {
            let mut g = shared().lock().unwrap_or_else(|p| p.into_inner());
            g.display = display;
        }
        // SAFETY: `self.hwnd` is owned by the live tray thread.
        unsafe {
            let _ = PostMessageW(self.hwnd as HWND, WM_TRAY_UPDATE, 0, 0);
        }
    }

    /// Shows a native Windows 11 notification toast tied to Muttstrap's tray icon.
    pub fn show_toast(&self, title: &str, body: &str) {
        {
            let mut g = shared().lock().unwrap_or_else(|p| p.into_inner());
            g.pending_toast = Some(PendingToast {
                title: title.to_owned(),
                body: body.to_owned(),
            });
        }
        // SAFETY: `self.hwnd` is owned by the live tray thread.
        unsafe {
            let _ = PostMessageW(self.hwnd as HWND, WM_TRAY_NOTIFY, 0, 0);
        }
    }

    /// Removes the tray icon and cleanly stops the background message thread.
    pub fn shutdown(mut self) {
        if self.hwnd != 0 {
            // SAFETY: asks the tray window thread to destroy itself and exit `GetMessageW`.
            unsafe {
                let _ = PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
            }
            self.hwnd = 0;
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            // SAFETY: best-effort teardown if not shut down explicitly.
            unsafe {
                let _ = PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
            }
            self.hwnd = 0;
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}
