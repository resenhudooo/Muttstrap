//! High-level Windows 10 / 11 System Tray & native Toast notification coordinator.
//! Tracks the active Roblox game session, respects Stream Mode privacy masking, and dispatches
//! tray actions (`Open Muttstrap`, `Copy Server Link`, `Rejoin`, `Launch Roblox`, `Close Roblox`, `Quit`).
use crate::discord_rpc::ServerKind;
use crate::settings::Settings;
use crate::win::tray::{TrayCommand, TrayDisplayState, TrayHandle};
use crate::{activity, links, log, roblox, win, AppWindow, ConsoleBridge};

/// Tray "Server Details" opens the Console page (nav index 11) on its Session & Server History tab.
const CONSOLE_PAGE: i32 = 11;
const CONSOLE_HISTORY_TAB: i32 = 1;
use slint::ComponentHandle;
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;

const LOG_CAT: &str = "Tray";

/// Active Roblox session metadata shown in the tray tooltip/menu and used for Copy Link / Rejoin.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActiveSession {
    pub place_id: i64,
    pub universe_name: String,
    pub job_id: String,
    pub server_kind: ServerKind,
    pub access_code: String,
    pub region: String,
    pub stream_mode: bool,
}

struct TrayRuntime {
    handle: Option<TrayHandle>,
    session: Option<ActiveSession>,
}

static STATE: OnceLock<Mutex<TrayRuntime>> = OnceLock::new();

fn state() -> &'static Mutex<TrayRuntime> {
    STATE.get_or_init(|| Mutex::new(TrayRuntime { handle: None, session: None }))
}

/// Formats the tray tooltip & menu header, masking place/region details when `Stream Mode` is active.
pub fn format_display(session: Option<&ActiveSession>) -> TrayDisplayState {
    let Some(s) = session else {
        return TrayDisplayState::default();
    };
    if s.stream_mode {
        return TrayDisplayState {
            tooltip: "Muttstrap — Playing Roblox (Stream Mode)".into(),
            header: "Playing Roblox (Stream Mode)".into(),
            in_game: true,
            can_copy_link: false,
        };
    }
    let game = if s.universe_name.trim().is_empty() {
        if s.place_id > 0 {
            format!("Place {}", s.place_id)
        } else {
            "Roblox".to_owned()
        }
    } else {
        s.universe_name.clone()
    };
    let loc_suffix = if s.region.trim().is_empty() {
        String::new()
    } else {
        format!(" • {}", s.region.trim())
    };
    let can_copy = s.place_id > 0 && (!s.job_id.is_empty() || !s.access_code.is_empty());
    TrayDisplayState {
        tooltip: format!("Muttstrap — {game}{loc_suffix}"),
        header: format!("{game}{loc_suffix}"),
        in_game: s.place_id > 0,
        can_copy_link: can_copy,
    }
}

/// Formats the native Windows 10 / 11 server-joined toast notification.
/// Returns `None` when `stream_mode` is active (never leaks server IP/region on stream).
pub fn format_server_toast(
    universe_name: &str,
    server_kind: ServerKind,
    location: Option<&str>,
    stream_mode: bool,
) -> Option<(String, String)> {
    if stream_mode {
        return None;
    }
    let kind = match server_kind {
        ServerKind::Public => "Public Server",
        ServerKind::Private => "Private Server",
        ServerKind::Reserved => "Reserved Server",
    };
    let title = if universe_name.trim().is_empty() {
        format!("Connected to {kind}")
    } else {
        format!("Connected — {}", universe_name.trim())
    };
    let body = match location.map(str::trim).filter(|l| !l.is_empty()) {
        Some(loc) => format!("{kind} • Location: {loc}"),
        None => format!("{kind} • Ready to play"),
    };
    Some((title, body))
}

/// Who answers "Open Muttstrap": the main window of this process, or (for a link launch, which has no
/// window) a fresh Muttstrap window process.
#[derive(Clone)]
enum WindowTarget {
    Main(slint::Weak<AppWindow>),
    SpawnNew,
}

fn tray_allowed(store: &Settings) -> bool {
    !cfg!(test) && std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none() && store.get_bool("trayIconEnabled", true)
}

/// Starts the Windows 10 / 11 system tray icon when `trayIconEnabled` is true (skipped in tests & snapshots).
pub fn start(weak: slint::Weak<AppWindow>, store: Arc<Settings>) {
    spawn_tray(store, WindowTarget::Main(weak));
}

/// Tray icon for link launches (`roblox-player:` from the website): same menu, every item works.
/// "Open Muttstrap" there starts a normal Muttstrap window.
pub fn ensure_headless_tray(store: &Arc<Settings>) {
    spawn_tray(store.clone(), WindowTarget::SpawnNew);
}

fn spawn_tray(store: Arc<Settings>, target: WindowTarget) {
    if !tray_allowed(&store) {
        return;
    }
    let mut g = state().lock().unwrap_or_else(|p| p.into_inner());
    if g.handle.is_some() {
        return;
    }
    let (tx, rx) = mpsc::channel::<TrayCommand>();
    match TrayHandle::spawn(tx) {
        Ok(h) => {
            g.handle = Some(h);
            log::line(LOG_CAT, "Windows 10 / 11 system tray icon active.");
        }
        Err(e) => {
            log::line(LOG_CAT, &format!("Could not start system tray icon: {e}"));
            return;
        }
    }
    drop(g);
    thread::spawn(move || {
        while let Ok(cmd) = rx.recv() {
            if !handle_command(cmd, &store, &target) {
                break;
            }
        }
    });
}

/// Brings the main window back. In the main process the event loop stays alive while Roblox runs
/// (the window is only hidden after a launch), so this always works there.
fn open_window(target: &WindowTarget, console_history: bool) {
    match target {
        WindowTarget::Main(weak) => {
            let _ = weak.upgrade_in_event_loop(move |app| {
                let _ = app.show();
                app.window().set_minimized(false);
                if console_history {
                    app.set_current_page(CONSOLE_PAGE);
                    app.global::<ConsoleBridge>().set_active_tab(CONSOLE_HISTORY_TAB);
                }
            });
        }
        WindowTarget::SpawnNew => match std::env::current_exe().and_then(|exe| std::process::Command::new(exe).spawn()) {
            Ok(_) => {
                log::line(LOG_CAT, "Opened the Muttstrap window from the launch tray icon.");
                // the new window brings its own tray icon; drop this one so there are never two
                shutdown();
            }
            Err(e) => notify("Muttstrap", &format!("Could not open Muttstrap: {e}")),
        },
    }
}

/// Runs one tray menu command. Returns false when the tray loop should end (Quit).
fn handle_command(cmd: TrayCommand, store: &Arc<Settings>, target: &WindowTarget) -> bool {
    match cmd {
        TrayCommand::OpenWindow => open_window(target, false),
        TrayCommand::ServerDetails => open_window(target, true),
        TrayCommand::CopyServerLink => {
            let sess = state().lock().unwrap_or_else(|p| p.into_inner()).session.clone();
            if let Some(s) = sess.filter(|s| !s.stream_mode && s.place_id > 0) {
                let url =
                    crate::discord_rpc::build_https_join_url(s.place_id, &s.job_id, s.server_kind, &s.access_code, "");
                if win::tray::copy_clipboard_text(&url) {
                    notify("Muttstrap", "Copied server join link to clipboard.");
                }
            }
        }
        TrayCommand::RejoinServer => {
            let sess = state().lock().unwrap_or_else(|p| p.into_inner()).session.clone();
            if let Some(url) =
                sess.and_then(|s| activity::build_rejoin_url(s.place_id, &s.job_id, s.server_kind, &s.access_code, true))
            {
                let store_c = store.clone();
                thread::spawn(move || {
                    let args = links::link_to_args(&url);
                    if let Err(e) = roblox::launch(&store_c, &args, &|_| {}) {
                        notify("Muttstrap", &e);
                    }
                });
            }
        }
        TrayCommand::LaunchRoblox => {
            let store_c = store.clone();
            thread::spawn(move || {
                if let Err(e) = roblox::launch(&store_c, &[], &|_| {}) {
                    notify("Muttstrap", &e);
                }
            });
        }
        TrayCommand::LaunchStudio => {
            log::line(LOG_CAT, "Launch Roblox Studio requested from tray.");
            let store_c = store.clone();
            thread::spawn(move || match crate::studio::launch(&store_c, &[], &|_| {}) {
                Ok(done) => notify("Muttstrap Studio", done),
                Err(e) => notify("Muttstrap Studio", &e),
            });
        }
        TrayCommand::KillRoblox => {
            win::close_processes(&[roblox::PLAYER_EXE, "RobloxPlayerLauncher.exe"], true);
            clear_session();
            notify("Muttstrap", "Closed running Roblox client(s).");
        }
        TrayCommand::Quit => {
            match target {
                WindowTarget::Main(_) => {
                    let _ = slint::invoke_from_event_loop(|| {
                        let _ = slint::quit_event_loop();
                    });
                }
                WindowTarget::SpawnNew => {
                    // a link-launch process has no event loop to end: release macro keys, drop the icon, exit
                    crate::macro_engine::stop();
                    shutdown();
                    std::process::exit(0);
                }
            }
            return false;
        }
    }
    true
}

/// Updates the active session metadata and refreshes the tray tooltip/menu.
pub fn update_session(session: ActiveSession) {
    let display = format_display(Some(&session));
    let mut g = state().lock().unwrap_or_else(|p| p.into_inner());
    g.session = Some(session);
    if let Some(h) = &g.handle {
        h.set_display(display);
    }
}

/// Updates only the resolved server region/location on the active session.
pub fn update_server_region(region: &str) {
    let mut g = state().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(sess) = g.session.as_mut() {
        sess.region = region.to_owned();
        let display = format_display(Some(sess));
        if let Some(h) = &g.handle {
            h.set_display(display);
        }
    }
}

/// Clears the active session and returns the tray to idle state.
pub fn clear_session() {
    let display = format_display(None);
    let mut g = state().lock().unwrap_or_else(|p| p.into_inner());
    g.session = None;
    if let Some(h) = &g.handle {
        h.set_display(display);
    }
}

/// Turns the tray icon on or off right after "System Tray Icon" changes (no restart needed).
pub fn follow_setting(weak: &slint::Weak<AppWindow>, store: &Arc<Settings>) {
    let want = store.get_bool("trayIconEnabled", true);
    if want && !is_active() {
        start(weak.clone(), store.clone());
    } else if !want && is_active() {
        shutdown();
    }
}

/// True while this process shows a tray icon (so a hidden window can be brought back from it).
pub fn is_active() -> bool {
    state().lock().unwrap_or_else(|p| p.into_inner()).handle.is_some()
}

/// Shows a native Windows 10 / 11 notification banner via the active tray icon.
pub fn notify(title: &str, body: &str) {
    if cfg!(test) || std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_some() {
        return;
    }
    let g = state().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(h) = &g.handle {
        h.show_toast(title, body);
    }
}

/// Fires a Windows 10 / 11 server-connected toast when `show_server_details` is enabled and Stream Mode is off.
pub fn notify_server_joined(
    universe_name: &str,
    server_kind: ServerKind,
    location: Option<&str>,
    stream_mode: bool,
) {
    if let Some((title, body)) = format_server_toast(universe_name, server_kind, location, stream_mode) {
        notify(&title, &body);
    }
}

/// Fires a Windows 10 / 11 notification when Auto-Rejoin begins its countdown.
pub fn notify_rejoin(delay_secs: u64) {
    notify(
        "Muttstrap Auto-Rejoin",
        &format!("Disconnected from server. Rejoining in {delay_secs}s..."),
    );
}

/// Cleanly removes the system tray icon and stops its background thread.
pub fn shutdown() {
    let handle = state().lock().unwrap_or_else(|p| p.into_inner()).handle.take();
    if let Some(h) = handle {
        h.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_display_and_masks_stream_mode() {
        let idle = format_display(None);
        assert!(!idle.in_game);
        assert!(!idle.can_copy_link);

        let mut sess = ActiveSession {
            place_id: 2753915549,
            universe_name: "Blox Fruits".into(),
            job_id: "job-xyz".into(),
            server_kind: ServerKind::Public,
            access_code: String::new(),
            region: "Ashburn, Virginia, US".into(),
            stream_mode: false,
        };
        let live = format_display(Some(&sess));
        assert!(live.in_game);
        assert!(live.can_copy_link);
        assert!(live.tooltip.contains("Blox Fruits"));
        assert!(live.tooltip.contains("Ashburn, Virginia, US"));

        sess.stream_mode = true;
        let masked = format_display(Some(&sess));
        assert!(masked.in_game);
        assert!(!masked.can_copy_link);
        assert!(!masked.tooltip.contains("Blox Fruits"));
        assert!(!masked.tooltip.contains("Ashburn"));
    }

    #[test]
    fn server_toast_formats_and_suppresses_in_stream_mode() {
        let (title, body) =
            format_server_toast("Evade", ServerKind::Public, Some("Frankfurt, DE"), false).unwrap();
        assert!(title.contains("Evade"));
        assert!(body.contains("Public Server"));
        assert!(body.contains("Frankfurt, DE"));

        assert_eq!(
            format_server_toast("Evade", ServerKind::Public, Some("Frankfurt, DE"), true),
            None
        );
    }
}
