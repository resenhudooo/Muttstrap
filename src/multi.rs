//! Multi Roblox: several Roblox clients at once, plus the clean-up of stuck and duplicate clients
//! around a launch. Ported from Masterstrap (MIT, see THIRD_PARTY_NOTICES.md).
use crate::log::{self, LAUNCH};
use crate::settings::{self, Settings};
use crate::{roblox, win};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Roblox treats itself as the only client while it can take these; holding them lets more start.
const SINGLETON_MUTEX: &str = "ROBLOX_singletonMutex";
const SINGLETON_EVENT: &str = "ROBLOX_singletonEvent";

/// A client with no window this long after starting counts as stuck (matches the launch wait timeout).
const STUCK_AFTER: Duration = Duration::from_secs(30);
/// After a launch, older clients are looked for 20 times, 500 ms apart.
const REAP_CHECKS: u32 = 20;
const REAP_EVERY: Duration = Duration::from_millis(500);
/// With Multi Roblox on, only a client started this soon before the new one is a duplicate.
const SAME_LAUNCH: Duration = Duration::from_secs(1);
const REAPED: [&str; 2] = [roblox::PLAYER_EXE, "RobloxCrashHandler.exe"];

/// .NET DateTime ticks (100 ns since 0001-01-01) of the FILETIME epoch (1601) and the Unix epoch (1970).
const FILETIME_EPOCH_TICKS: u64 = 504_911_232_000_000_000;
const UNIX_EPOCH_TICKS: u64 = 621_355_968_000_000_000;

thread_local! {
    // UI thread only: a mutex can be released only by the thread that took it.
    static HELD: RefCell<Option<win::NamedLock>> = const { RefCell::new(None) };
}
/// Background clean-ups still running; `finish_reaping` waits for them before the app exits.
static REAPERS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

/// Holds or releases Roblox's singleton mutex and event to match the Multi Roblox setting.
/// Call on the UI thread: at startup and after every Save or launch.
pub fn apply(store: &Settings) {
    apply_state(store.switch(settings::MULTI_INSTANCE));
}

/// Forces Roblox's singleton mutex and event to be held for a headless `-multiinstance` launch
/// without modifying `settings.json`.
pub fn hold_for_headless() {
    apply_state(true);
}

fn apply_state(on: bool) {
    HELD.with_borrow_mut(|held| {
        if on == held.is_some() {
            return;
        }
        if !on {
            *held = None;
            log::line(LAUNCH, &format!("Multi Roblox: {SINGLETON_MUTEX} released"));
            return;
        }
        *held = win::hold_named_lock(SINGLETON_MUTEX, SINGLETON_EVENT);
        match held {
            Some(lock) => log::line(LAUNCH, &format!("Multi Roblox: {SINGLETON_MUTEX} held (owned={})", lock.owned)),
            None => log::line(LAUNCH, &format!("Multi Roblox: could not hold {SINGLETON_MUTEX}")),
        }
    });
}

pub fn filetime_to_ticks(filetime: u64) -> u64 {
    filetime + FILETIME_EPOCH_TICKS
}

fn unix_to_ticks(since_epoch: Duration) -> u64 {
    ticks(since_epoch) + UNIX_EPOCH_TICKS
}

fn ticks(d: Duration) -> u64 {
    (d.as_nanos() / 100) as u64
}

fn now_ticks() -> u64 {
    unix_to_ticks(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default())
}

fn start_ticks(pid: u32) -> Option<u64> {
    win::process_start_filetime(pid).map(filetime_to_ticks)
}

fn latest_player_path() -> PathBuf {
    settings::app_dir().join("latest-player.txt")
}

/// Writes `latest-player.txt` with the new client's start time (UTC .NET ticks) and returns it.
pub fn record_launch(pid: u32) -> u64 {
    let started = start_ticks(pid).unwrap_or_else(now_ticks);
    if let Err(e) = settings::write_atomic(&latest_player_path(), started.to_string().as_bytes()) {
        log::line(LAUNCH, &format!("latest-player.txt not written: {e}"));
    }
    started
}

/// True when `latest-player.txt` shows a launch newer than `launched`.
fn newer_launch_than(launched: u64) -> bool {
    std::fs::read_to_string(latest_player_path())
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .is_some_and(|latest| latest > launched)
}

/// A client is stuck when it still has no window well after starting.
fn is_stuck(has_window: bool, age_ticks: u64) -> bool {
    !has_window && age_ticks >= ticks(STUCK_AFTER)
}

/// Whether a client started at `started` should go after the launch at `launched`: anything older
/// with Multi Roblox off, only a near-simultaneous duplicate with it on.
fn should_reap(started: u64, launched: u64, multi: bool) -> bool {
    started < launched && (!multi || launched - started <= ticks(SAME_LAUNCH))
}

/// True when `exe` lies inside `dir` (paths compared ignoring case, as Windows does).
fn in_folder(exe: &Path, dir: &Path) -> bool {
    let (exe, dir) = (exe.to_string_lossy().to_lowercase(), dir.to_string_lossy().to_lowercase());
    exe.strip_prefix(dir.trim_end_matches('\\')).is_some_and(|rest| rest.starts_with('\\'))
}

/// Multi Roblox on: closes only stuck `RobloxPlayerBeta` clients, so live ones keep running.
pub fn close_stuck_clients() {
    let now = now_ticks();
    let stuck: Vec<u32> = win::pids_named(&[roblox::PLAYER_EXE])
        .into_iter()
        .filter(|&pid| {
            let age = start_ticks(pid).map(|started| now.saturating_sub(started));
            age.is_some_and(|age| is_stuck(win::has_visible_window(pid), age))
        })
        .collect();
    for &pid in &stuck {
        win::kill_pid(pid);
    }
    if !stuck.is_empty() {
        log::line(LAUNCH, &format!("Closed {} running Roblox process(es).", stuck.len()));
    }
}

/// After a launch, closes older clients from the same build folder for a few seconds, on a
/// background thread. Stops early when a newer launch has taken over.
pub fn reap_older_clients(build_dir: PathBuf, new_pid: u32, launched: u64, multi: bool) {
    let worker = thread::spawn(move || {
        for _ in 0..REAP_CHECKS {
            thread::sleep(REAP_EVERY);
            if newer_launch_than(launched) {
                return;
            }
            for pid in win::pids_named(&REAPED).into_iter().filter(|&p| p != new_pid) {
                let older = start_ticks(pid).is_some_and(|started| should_reap(started, launched, multi));
                if older && win::process_image(pid).is_some_and(|exe| in_folder(&exe, &build_dir)) {
                    win::kill_pid(pid);
                    log::line(LAUNCH, &format!("Closed older Roblox process {pid}."));
                }
            }
        }
    });
    REAPERS.lock().unwrap().push(worker);
}

/// Waits for post-launch clean-ups still running, so closing the window does not cut one short.
pub fn finish_reaping() {
    let workers = std::mem::take(&mut *REAPERS.lock().unwrap());
    for w in workers {
        let _ = w.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_match_dotnet() {
        // 1970-01-01 and 1601-01-01 in .NET DateTime ticks
        assert_eq!(unix_to_ticks(Duration::ZERO), 621_355_968_000_000_000);
        assert_eq!(filetime_to_ticks(0), 504_911_232_000_000_000);
        // the same instant through both routes: FILETIME counts 369 years more than Unix time
        let unix = Duration::from_secs(1_700_000_000);
        let filetime = ticks(unix) + 116_444_736_000_000_000;
        assert_eq!(filetime_to_ticks(filetime), unix_to_ticks(unix));
        assert_eq!(unix_to_ticks(Duration::from_nanos(250)), UNIX_EPOCH_TICKS + 2, "100 ns units, truncated");
    }

    #[test]
    fn stuck_means_no_window_and_old() {
        let limit = ticks(STUCK_AFTER);
        assert!(is_stuck(false, limit));
        assert!(!is_stuck(false, limit - 1), "still starting");
        assert!(!is_stuck(true, limit * 10), "has a window");
    }

    #[test]
    fn reap_rule() {
        let launched = 1_000 * ticks(SAME_LAUNCH);
        let sec = ticks(SAME_LAUNCH);
        assert!(!should_reap(launched, launched, false), "never the new client");
        assert!(!should_reap(launched + 1, launched, false), "nor anything newer");
        assert!(should_reap(launched - 60 * sec, launched, false), "off: any older client");
        assert!(should_reap(launched - sec, launched, true), "on: a duplicate of this launch");
        assert!(!should_reap(launched - sec - 1, launched, true), "on: other live clients stay");
    }

    #[test]
    fn folder_match_ignores_case_and_partial_names() {
        let dir = Path::new(r"C:\Users\a\AppData\Local\Muttstrap\version\version-abc");
        assert!(in_folder(Path::new(r"c:\users\a\appdata\local\muttstrap\version\version-abc\RobloxPlayerBeta.exe"), dir));
        assert!(!in_folder(Path::new(r"C:\Users\a\AppData\Local\Muttstrap\version\version-abcd\RobloxPlayerBeta.exe"), dir));
        assert!(!in_folder(Path::new(r"D:\other\RobloxPlayerBeta.exe"), dir));
    }
}
