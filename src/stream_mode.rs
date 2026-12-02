//! Stream Mode (`enableStreamMode` in `settings.json`):
//! Masks place and account details in Discord Rich Presence, activity logs, and status,
//! and polls every 2 s calling `SetWindowTextW(hwnd, w!("Roblox"))` on `RobloxPlayerBeta.exe` windows.
use crate::settings::Settings;
use crate::{roblox, win};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
    SetWindowTextW, WM_CLOSE,
};

pub const SETTING_KEY: &str = "enableStreamMode";
pub const TARGET_WINDOW_TITLE: &str = "Roblox";
pub const POLL_INTERVAL: Duration = Duration::from_secs(2);
const POLL_SLICE: Duration = Duration::from_millis(200);

pub fn is_active(store: &Settings) -> bool {
    store.get_bool(SETTING_KEY, false)
}

pub fn set_active(store: &Settings, on: bool) {
    if is_active(store) != on {
        store.set(SETTING_KEY, serde_json::Value::Bool(on));
    }
}

/// Replaces place/experience status lines with a generic string when Stream Mode is active.
pub fn mask_place_status(active: bool, normal: &str) -> String {
    if active {
        "Playing a Roblox experience".to_owned()
    } else {
        normal.to_owned()
    }
}

/// Replaces joining readout ("Joining place <id>") when Stream Mode is active.
pub fn mask_joining_status(active: bool, place_id: i64) -> String {
    if active {
        "Joining a Roblox experience".to_owned()
    } else {
        format!("Joining place {place_id}")
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Calls `cb(hwnd)` for every visible top-level window owned by a PID in `pids`.
fn for_each_visible_window(pids: &[u32], cb: &mut dyn FnMut(HWND)) {
    if pids.is_empty() {
        return;
    }
    struct Ctx<'a> {
        pids: &'a [u32],
        cb: &'a mut dyn FnMut(HWND),
    }
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> i32 {
        // SAFETY: `data` points to `Ctx` on the stack, alive for this synchronous `EnumWindows` call.
        let ctx = unsafe { &mut *(data as *mut Ctx<'_>) };
        let mut owner = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut owner) };
        if ctx.pids.contains(&owner) && unsafe { IsWindowVisible(hwnd) } != 0 {
            (ctx.cb)(hwnd);
        }
        1
    }
    let mut ctx = Ctx { pids, cb };
    // SAFETY: `ctx` outlives `EnumWindows`; callback only invokes `ctx.cb`.
    unsafe { EnumWindows(Some(visit), &mut ctx as *mut Ctx<'_> as LPARAM) };
}

fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: `buf` holds 256 `u16` elements and `GetWindowTextW` NUL-terminates within `nMaxCount`.
    let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

/// Rewrites any visible `RobloxPlayerBeta.exe` window title that isn't already `"Roblox"`.
pub fn rewrite_roblox_titles_once() {
    let pids = win::pids_named(&[roblox::PLAYER_EXE]);
    if pids.is_empty() {
        return;
    }
    let target = to_wide(TARGET_WINDOW_TITLE);
    for_each_visible_window(&pids, &mut |hwnd| {
        if window_text(hwnd) != TARGET_WINDOW_TITLE {
            // SAFETY: `target` is NUL-terminated UTF-16 alive for this synchronous call.
            unsafe { SetWindowTextW(hwnd, target.as_ptr()) };
        }
    });
}

/// Politely asks all visible top-level windows of `pid` to close (`WM_CLOSE`).
pub fn close_pid_windows(pid: u32) -> bool {
    let mut sent = false;
    for_each_visible_window(&[pid], &mut |hwnd| {
        // SAFETY: `hwnd` is a valid top-level window discovered during `EnumWindows`.
        if unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) } != 0 {
            sent = true;
        }
    });
    sent
}

/// Polls every 2 s calling `SetWindowTextW(hwnd, "Roblox")` on running `RobloxPlayerBeta.exe`
/// windows until `stop` becomes `true`.
pub fn start_window_title_loop(stop: Arc<AtomicBool>) -> JoinHandle<()> {
    thread::spawn(move || {
        let slices = (POLL_INTERVAL.as_millis() / POLL_SLICE.as_millis()).max(1);
        while !stop.load(Ordering::Relaxed) {
            rewrite_roblox_titles_once();
            for _ in 0..slices {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                thread::sleep(POLL_SLICE);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn masks_place_and_joining_text_when_active() {
        assert_eq!(mask_joining_status(false, 12345), "Joining place 12345");
        assert_eq!(mask_joining_status(true, 12345), "Joining a Roblox experience");
        assert_eq!(mask_place_status(false, "Playing Jailbreak"), "Playing Jailbreak");
        assert_eq!(mask_place_status(true, "Playing Jailbreak"), "Playing a Roblox experience");
    }

    #[test]
    fn setting_roundtrip_uses_enable_stream_mode_key() {
        let p = std::env::temp_dir().join(format!("muttstrap-stream-{}.json", std::process::id()));
        let _ = fs::remove_file(&p);
        let s = Settings::open(p.clone());
        assert!(!is_active(&s));
        set_active(&s, true);
        assert!(is_active(&s));
        assert!(s.save());
        let json: serde_json::Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
        assert_eq!(json["enableStreamMode"], true);
        fs::remove_file(&p).ok();
    }
}
