//! Win32 foreground-only `WH_KEYBOARD_LL` hook thread and `SendInput` sink (`dwExtraInfo = 0x4D535452`).
//! Zero I/O, zero window-title reads, zero screen/pixel reads, zero `BlockInput`, zero memory writes.
use crate::macro_engine::{InputSink, OWN_INPUT_MARKER};
use crate::win::tiler_win;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MAPVK_VK_TO_VSC, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEINPUT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, PostThreadMessageW,
    SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION, KBDLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP,
    WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

const PID_CACHE_CAP: usize = 32;
const PID_REFRESH_INTERVAL: Duration = Duration::from_millis(500);

/// One hotkey registration watched by the low-level hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HookBinding {
    pub id: usize,
    pub vk: u16,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

/// Non-blocking events delivered from the hook callback to the macro worker thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookEvent {
    Pressed(usize),
    Released(usize),
}

// Lock-free physical key & swallowed tables updated only by the hook thread.
static PHYS_DOWN: [AtomicBool; 256] = [const { AtomicBool::new(false) }; 256];
static SWALLOWED: [AtomicBool; 256] = [const { AtomicBool::new(false) }; 256];
static SWALLOWED_ID: [AtomicUsize; 256] = [const { AtomicUsize::new(usize::MAX) }; 256];
static ROBLOX_PIDS: [AtomicU32; PID_CACHE_CAP] = [const { AtomicU32::new(0) }; PID_CACHE_CAP];
static ROBLOX_PID_COUNT: AtomicUsize = AtomicUsize::new(0);
static HOOK_ACTIVE: AtomicBool = AtomicBool::new(false);

struct HookDispatch {
    bindings: Vec<HookBinding>,
    tx: Option<SyncSender<HookEvent>>,
}

static DISPATCH: Mutex<HookDispatch> = Mutex::new(HookDispatch { bindings: Vec::new(), tx: None });

/// Updates the lock-free Roblox PID cache used by the hook callback.
pub fn update_cached_roblox_pids(pids: &[u32]) {
    let count = pids.len().min(PID_CACHE_CAP);
    for (i, &pid) in pids.iter().take(count).enumerate() {
        ROBLOX_PIDS[i].store(pid, Ordering::Relaxed);
    }
    ROBLOX_PID_COUNT.store(count, Ordering::Release);
}

/// Lock-free foreground check for the hook callback (zero allocations, zero I/O, zero title reads).
fn is_roblox_foreground_cached() -> bool {
    let count = ROBLOX_PID_COUNT.load(Ordering::Acquire);
    if count == 0 {
        return false;
    }
    // SAFETY: fast Win32 foreground HWND + PID query.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return false;
    }
    let mut pid = 0u32;
    // SAFETY: local output storage.
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    if pid == 0 {
        return false;
    }
    for slot in ROBLOX_PIDS.iter().take(count) {
        if slot.load(Ordering::Relaxed) == pid {
            return true;
        }
    }
    false
}

/// True if the user is physically holding `vk` (and it was not swallowed as a macro trigger).
pub fn is_physically_held_global(vk: u16) -> bool {
    let check = |k: usize| k < 256 && PHYS_DOWN[k].load(Ordering::Relaxed) && !SWALLOWED[k].load(Ordering::Relaxed);
    match vk {
        0x10 => check(0x10) || check(0xA0) || check(0xA1),
        0x11 => check(0x11) || check(0xA2) || check(0xA3),
        0x12 => check(0x12) || check(0xA4) || check(0xA5),
        other => check(other as usize),
    }
}

/// True if `vk` is physically down in the hook table (including swallowed state; used for Hold hotkeys).
pub fn is_key_down_global(vk: u16) -> bool {
    let k = vk as usize;
    k < 256 && PHYS_DOWN[k].load(Ordering::Relaxed)
}

fn modifier_down(generic: usize, left: usize, right: usize) -> bool {
    PHYS_DOWN[generic].load(Ordering::Relaxed)
        || PHYS_DOWN[left].load(Ordering::Relaxed)
        || PHYS_DOWN[right].load(Ordering::Relaxed)
}

/// Converts a Windows virtual-key code to `(hardware_scan_code, is_extended)`.
pub fn vk_to_scan(vk: u16) -> (u16, bool) {
    // SAFETY: pure lookup table call in user32.
    let scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) } as u16;
    let extended = matches!(
        vk,
        0x21..=0x28 // PgUp, PgDn, End, Home, Left, Up, Right, Down
            | 0x2C // PrintScreen
            | 0x2D // Insert
            | 0x2E // Delete
            | 0x5B // LWin
            | 0x5C // RWin
            | 0x5D // Apps
            | 0x6F // Numpad Divide
            | 0x90 // NumLock
            | 0xA3 // RCtrl
            | 0xA5 // RAlt
    );
    (scan, extended)
}

/// Production `InputSink` backed by Win32 `SendInput` with `dwExtraInfo = OWN_INPUT_MARKER`.
pub struct Win32InputSink {
    pid_cache: Mutex<(Instant, Vec<u32>)>,
}

impl Default for Win32InputSink {
    fn default() -> Self {
        Self::new()
    }
}

impl Win32InputSink {
    pub fn new() -> Self {
        let pids = tiler_win::find_pids_by_name("RobloxPlayerBeta.exe");
        update_cached_roblox_pids(&pids);
        Self { pid_cache: Mutex::new((Instant::now(), pids)) }
    }

    pub fn refresh_pids_if_due(&self) {
        if let Ok(mut guard) = self.pid_cache.lock() {
            if guard.0.elapsed() >= PID_REFRESH_INTERVAL {
                let pids = tiler_win::find_pids_by_name("RobloxPlayerBeta.exe");
                update_cached_roblox_pids(&pids);
                *guard = (Instant::now(), pids);
            }
        }
    }
}

impl InputSink for Win32InputSink {
    fn send_key(&self, vk: u16, scan: u16, extended: bool, key_up: bool) {
        let (scan, ext) = if scan == 0 { vk_to_scan(vk) } else { (scan, extended) };
        let mut flags = 0u32;
        let w_vk = if scan != 0 {
            flags |= KEYEVENTF_SCANCODE;
            0
        } else {
            vk
        };
        if ext {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if key_up {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT { wVk: w_vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: OWN_INPUT_MARKER },
            },
        };
        // SAFETY: `input` is a valid initialized Win32 `INPUT` struct; size matches `size_of::<INPUT>()`.
        unsafe {
            SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn send_mouse_click_step(&self, down: bool) {
        let flags = if down { MOUSEEVENTF_LEFTDOWN } else { MOUSEEVENTF_LEFTUP };
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: flags, time: 0, dwExtraInfo: OWN_INPUT_MARKER },
            },
        };
        // SAFETY: `input` is a valid initialized Win32 `INPUT` struct.
        unsafe {
            SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn send_mouse_move_rel(&self, dx: i32, dy: i32) {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT { dx, dy, mouseData: 0, dwFlags: MOUSEEVENTF_MOVE, time: 0, dwExtraInfo: OWN_INPUT_MARKER },
            },
        };
        // SAFETY: `input` is a valid initialized Win32 `INPUT` struct.
        unsafe {
            SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn is_roblox_foreground(&self) -> bool {
        self.refresh_pids_if_due();
        let Some(fg_pid) = tiler_win::foreground_pid() else { return false };
        self.pid_cache.lock().map(|g| g.1.contains(&fg_pid)).unwrap_or(false)
    }
}

unsafe extern "system" fn low_level_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code != HC_ACTION as i32 || !HOOK_ACTIVE.load(Ordering::Relaxed) || lparam == 0 {
        return unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) };
    }
    // SAFETY: `code == HC_ACTION` guarantees `lparam` points to `KBDLLHOOKSTRUCT`.
    let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
    // Never intercept our own synthetic SendInput traffic.
    if kb.dwExtraInfo == OWN_INPUT_MARKER {
        return unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) };
    }

    let vk = (kb.vkCode & 0xFF) as usize;
    let msg = wparam as u32;
    let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

    if is_up {
        PHYS_DOWN[vk].store(false, Ordering::Relaxed);
        if SWALLOWED[vk].swap(false, Ordering::Relaxed) {
            let id = SWALLOWED_ID[vk].swap(usize::MAX, Ordering::Relaxed);
            if id != usize::MAX {
                if let Ok(guard) = DISPATCH.try_lock() {
                    if let Some(tx) = &guard.tx {
                        let _ = tx.try_send(HookEvent::Released(id));
                    }
                }
            }
            return 1;
        }
        return unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) };
    }

    if is_down {
        let was_down = PHYS_DOWN[vk].swap(true, Ordering::Relaxed);
        if is_roblox_foreground_cached() {
            let ctrl = modifier_down(0x11, 0xA2, 0xA3);
            let shift = modifier_down(0x10, 0xA0, 0xA1);
            let alt = modifier_down(0x12, 0xA4, 0xA5);
            if let Ok(guard) = DISPATCH.try_lock() {
                if let Some(b) = guard
                    .bindings
                    .iter()
                    .find(|b| b.vk as usize == vk && b.ctrl == ctrl && b.shift == shift && b.alt == alt)
                {
                    SWALLOWED[vk].store(true, Ordering::Relaxed);
                    SWALLOWED_ID[vk].store(b.id, Ordering::Relaxed);
                    if !was_down {
                        if let Some(tx) = &guard.tx {
                            let _ = tx.try_send(HookEvent::Pressed(b.id));
                        }
                    }
                    return 1;
                }
            }
        }
        if SWALLOWED[vk].load(Ordering::Relaxed) {
            return 1;
        }
    }

    unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) }
}

/// Owns the dedicated `WH_KEYBOARD_LL` message-loop thread and unhooks cleanly on stop/drop.
pub struct HookHandle {
    tid: u32,
    join: Option<JoinHandle<()>>,
}

impl HookHandle {
    pub fn start(bindings: Vec<HookBinding>, tx: SyncSender<HookEvent>) -> Result<Self, String> {
        {
            let mut guard = DISPATCH.lock().unwrap();
            guard.bindings = bindings;
            guard.tx = Some(tx);
        }
        for slot in &SWALLOWED {
            slot.store(false, Ordering::Relaxed);
        }
        for slot in &SWALLOWED_ID {
            slot.store(usize::MAX, Ordering::Relaxed);
        }
        HOOK_ACTIVE.store(true, Ordering::Release);

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);
        let join = thread::Builder::new()
            .name("MacroHook".into())
            .spawn(move || {
                // Seed physical key table before installing hook.
                for (vk, slot) in PHYS_DOWN.iter().enumerate().skip(7) {
                    // SAFETY: plain key state query.
                    let down = unsafe { GetAsyncKeyState(vk as i32) } < 0;
                    slot.store(down, Ordering::Relaxed);
                }
                // SAFETY: returns calling thread's Win32 ID.
                let tid = unsafe { GetCurrentThreadId() };
                // SAFETY: installs global low-level keyboard hook on this thread's message pump.
                let hhook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), ptr::null_mut(), 0) };
                if hhook.is_null() {
                    HOOK_ACTIVE.store(false, Ordering::Release);
                    let _ = ready_tx.send(Err("SetWindowsHookExW(WH_KEYBOARD_LL) failed".into()));
                    return;
                }
                let _ = ready_tx.send(Ok(tid));
                // SAFETY: MSG is plain data; GetMessageW exits on WM_QUIT (return 0) or error (-1).
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                while unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0 {}
                // SAFETY: unhooks the handle created on this thread.
                unsafe { UnhookWindowsHookEx(hhook) };
                HOOK_ACTIVE.store(false, Ordering::Release);
            })
            .map_err(|e| format!("Could not spawn MacroHook thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_millis(1500)) {
            Ok(Ok(tid)) => Ok(Self { tid, join: Some(join) }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                HOOK_ACTIVE.store(false, Ordering::Release);
                Err("Timed out waiting for keyboard hook thread".into())
            }
        }
    }

    pub fn update_bindings(bindings: Vec<HookBinding>) {
        if let Ok(mut guard) = DISPATCH.lock() {
            guard.bindings = bindings;
        }
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        HOOK_ACTIVE.store(false, Ordering::Release);
        if let Ok(mut guard) = DISPATCH.lock() {
            guard.bindings.clear();
            guard.tx = None;
        }
        if self.tid != 0 {
            // SAFETY: posting WM_QUIT wakes GetMessageW cleanly on the hook thread.
            unsafe { PostThreadMessageW(self.tid, WM_QUIT, 0, 0) };
            self.tid = 0;
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for HookHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}
