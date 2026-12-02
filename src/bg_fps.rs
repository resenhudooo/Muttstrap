//! Background FPS limiter (`Prefs.bg-fps-limiter` / `backgroundFpsLimiterEnabled`):
//! Pure Win32 foreground polling + EcoQoS / `BELOW_NORMAL_PRIORITY_CLASS` scheduling via
//! `PROCESS_SET_INFORMATION`. Zero cross-process memory writes into Roblox.
use crate::log;
use crate::settings::Settings;
use crate::win::tiler_win;
use std::collections::HashSet;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const LOG_CAT: &str = "BgFps";
const POLL_EVERY: Duration = Duration::from_millis(500);

/// Abstract OS interface so focus-watcher logic can be unit-tested without touching real processes.
pub trait FocusThrottleBackend: Send + Sync {
    fn foreground_pid(&self) -> Option<u32>;
    fn roblox_pids(&self) -> Vec<u32>;
    fn set_throttled(&self, pid: u32, throttle: bool) -> bool;
}

struct Win32FocusBackend;

impl FocusThrottleBackend for Win32FocusBackend {
    fn foreground_pid(&self) -> Option<u32> {
        tiler_win::foreground_pid()
    }

    fn roblox_pids(&self) -> Vec<u32> {
        tiler_win::find_pids_by_name("RobloxPlayerBeta.exe")
    }

    fn set_throttled(&self, pid: u32, throttle: bool) -> bool {
        tiler_win::set_process_bg_throttle(pid, throttle)
    }
}

/// Pure state machine tracking which Roblox PIDs currently have EcoQoS / low priority applied.
#[derive(Default)]
pub struct FocusThrottleState {
    throttled: HashSet<u32>,
}

impl FocusThrottleState {
    /// One polling tick: throttles unfocused Roblox PIDs, restores focused ones, and prunes exited PIDs.
    pub fn tick(&mut self, backend: &dyn FocusThrottleBackend) {
        let fg = backend.foreground_pid();
        let pids = backend.roblox_pids();
        let live: HashSet<u32> = pids.iter().copied().collect();
        self.throttled.retain(|pid| live.contains(pid));

        for pid in pids {
            let focused = fg == Some(pid);
            if focused {
                if self.throttled.remove(&pid) {
                    let _ = backend.set_throttled(pid, false);
                }
            } else if !self.throttled.contains(&pid) && backend.set_throttled(pid, true) {
                self.throttled.insert(pid);
            }
        }
    }

    /// Immediately restores normal priority & clears EcoQoS on every currently throttled PID.
    pub fn restore_all(&mut self, backend: &dyn FocusThrottleBackend) {
        for pid in self.throttled.drain() {
            let _ = backend.set_throttled(pid, false);
        }
    }

    #[cfg(test)]
    pub fn throttled_count(&self) -> usize {
        self.throttled.len()
    }
}

struct WatcherHandle {
    stop: Arc<(Mutex<bool>, Condvar)>,
    join: Option<JoinHandle<()>>,
}

impl WatcherHandle {
    fn stop_and_join(&mut self) {
        {
            let mut flag = self.stop.0.lock().unwrap();
            *flag = true;
            self.stop.1.notify_all();
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

static WATCHER: Mutex<Option<WatcherHandle>> = Mutex::new(None);

/// Starts or stops the background EcoQoS focus watcher to match `backgroundFpsLimiterEnabled`.
pub fn apply(store: &Settings) {
    let want = store.get_bool("backgroundFpsLimiterEnabled", false);
    set_enabled(want);
}

/// Explicitly enables or disables the focus watcher.
pub fn set_enabled(on: bool) {
    let mut guard = WATCHER.lock().unwrap();
    if on {
        if guard.is_some() {
            return;
        }
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = stop.clone();
        let join = thread::Builder::new()
            .name("BgFpsWatcher".into())
            .spawn(move || {
                let backend = Win32FocusBackend;
                let mut state = FocusThrottleState::default();
                log::line(LOG_CAT, "Background FPS limiter started (EcoQoS + BelowNormal when unfocused).");
                loop {
                    state.tick(&backend);
                    let flag = stop_bg.0.lock().unwrap();
                    if *flag {
                        break;
                    }
                    let (flag, _) = stop_bg.1.wait_timeout(flag, POLL_EVERY).unwrap();
                    if *flag {
                        break;
                    }
                }
                state.restore_all(&backend);
                log::line(LOG_CAT, "Background FPS limiter stopped; Roblox process priority restored.");
            })
            .ok();
        if join.is_some() {
            *guard = Some(WatcherHandle { stop, join });
        }
    } else if let Some(mut handle) = guard.take() {
        drop(guard);
        handle.stop_and_join();
    }
}

/// Stops the watcher cleanly on application exit and restores any throttled Roblox process.
pub fn stop() {
    set_enabled(false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct MockBackend {
        fg: AtomicU32, // 0 = None
        pids: Mutex<Vec<u32>>,
        events: Mutex<Vec<(u32, bool)>>,
    }

    impl MockBackend {
        fn new(fg: Option<u32>, pids: Vec<u32>) -> Self {
            Self { fg: AtomicU32::new(fg.unwrap_or(0)), pids: Mutex::new(pids), events: Mutex::new(Vec::new()) }
        }
    }

    impl FocusThrottleBackend for MockBackend {
        fn foreground_pid(&self) -> Option<u32> {
            let v = self.fg.load(Ordering::Relaxed);
            (v != 0).then_some(v)
        }

        fn roblox_pids(&self) -> Vec<u32> {
            self.pids.lock().unwrap().clone()
        }

        fn set_throttled(&self, pid: u32, throttle: bool) -> bool {
            self.events.lock().unwrap().push((pid, throttle));
            true
        }
    }

    #[test]
    fn throttles_unfocused_and_restores_on_focus_or_stop() {
        let mock = MockBackend::new(Some(999), vec![101, 202]);
        let mut st = FocusThrottleState::default();

        // Both Roblox PIDs unfocused -> both throttled once
        st.tick(&mock);
        assert_eq!(st.throttled_count(), 2);
        assert_eq!(*mock.events.lock().unwrap(), vec![(101, true), (202, true)]);

        // Second tick while still unfocused -> idempotent, zero duplicate OS calls
        st.tick(&mock);
        assert_eq!(mock.events.lock().unwrap().len(), 2);

        // Focus moves to PID 101 -> only 101 restored immediately, 202 stays throttled
        mock.fg.store(101, Ordering::Relaxed);
        st.tick(&mock);
        assert_eq!(st.throttled_count(), 1);
        assert_eq!(mock.events.lock().unwrap().last(), Some(&(101, false)));

        // Watcher stops -> remaining throttled PID 202 restored immediately
        st.restore_all(&mock);
        assert_eq!(st.throttled_count(), 0);
        assert_eq!(mock.events.lock().unwrap().last(), Some(&(202, false)));
    }
}
