//! Finding and launching Roblox. Ported from Masterstrap (MIT, see THIRD_PARTY_NOTICES.md).
use crate::log::{self, LAUNCH};
use crate::settings::{self, Settings};
use crate::{activity, bg_fps, bg_update, fastflags, i18n, install, integrations, live_flags, mods, multi, privacy, version_profiles, win, window_tiler};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc,
    },
    thread::sleep,
    time::{Duration, Instant, SystemTime},
};

static LAST_LAUNCHED_PID: AtomicU32 = AtomicU32::new(0);

/// PID of the most recently spawned `RobloxPlayerBeta.exe` process, if any.
pub fn last_launched_pid() -> Option<u32> {
    let pid = LAST_LAUNCHED_PID.load(Ordering::SeqCst);
    (pid != 0).then_some(pid)
}

pub const PLAYER_EXE: &str = "RobloxPlayerBeta.exe";
pub const PLAYER_DLL: &str = "RobloxPlayerBeta.dll";
/// Written by `install` after every package is unpacked, so it marks a finished install.
pub const APP_SETTINGS: &str = "AppSettings.xml";

/// Processes closed before a launch when Multi Roblox is off (section 7).
const ROBLOX_PROCESSES: [&str; 4] = ["RobloxPlayerBeta.exe", "RobloxPlayerLauncher.exe", "roblox.exe", "RobloxPlayer.exe"];
const LAUNCHER: &str = "RobloxPlayerLauncher.exe";
const CHANNEL_KEY: &str = r"Software\ROBLOX Corporation\Environments\RobloxPlayer\Channel";

/// How long a graceful close may take before Roblox is killed, and how long the kill may take.
const CLOSE_GRACE: Duration = Duration::from_secs(2);
/// Wait for the Roblox window: 120 checks (about 30 s).
const WINDOW_CHECKS: u32 = 120;
/// Pause between process checks, both while closing old clients and while waiting for the window.
const POLL_EVERY: Duration = Duration::from_millis(250);

/// `%LOCALAPPDATA%\Muttstrap`: installed builds and the package cache live here.
pub fn local_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join("Muttstrap"))
}

/// `%LOCALAPPDATA%\Muttstrap\version`: the `version-*` builds Muttstrap installs (section 1).
/// Like Masterstrap, Roblox's own install under `%LOCALAPPDATA%\Roblox\Versions` is never used.
pub fn versions_root() -> Option<PathBuf> {
    local_dir().map(|d| d.join("version"))
}

/// A build is usable only when the exe, its dll and the AppSettings.xml written at the end of an
/// install are all present (section 2 `is_complete`, plus the marker so an interrupted install
/// never counts as done).
pub fn is_complete(build_dir: &Path) -> bool {
    [PLAYER_EXE, PLAYER_DLL, APP_SETTINGS].iter().all(|f| build_dir.join(f).is_file())
}

/// Newest complete `version-*` build under `root`, judged by the exe's last-write time (section 2).
pub fn newest_build(root: &Path) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in fs::read_dir(root).ok()?.flatten() {
        let dir = entry.path();
        let is_version = entry.file_name().to_string_lossy().to_ascii_lowercase().starts_with("version-");
        if !is_version || !is_complete(&dir) {
            continue;
        }
        let exe = dir.join(PLAYER_EXE);
        let Ok(modified) = fs::metadata(&exe).and_then(|m| m.modified()) else { continue };
        if best.as_ref().is_none_or(|(t, _)| modified >= *t) {
            best = Some((modified, exe));
        }
    }
    best.map(|(_, exe)| exe)
}

/// Path of the `RobloxPlayerBeta.exe` to launch, or None when Roblox is not installed.
pub fn find_player() -> Option<PathBuf> {
    newest_build(&versions_root()?)
}

/// "1920x1080" or "3840x2160 (4K)" -> (1920, 1080); None for "Default" or anything unreadable.
pub fn parse_window_size(tag: &str) -> Option<(i32, i32)> {
    let t = tag.trim().strip_prefix("tag:").unwrap_or(tag.trim());
    let (w, rest) = t.split_once('x')?;
    let h: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let (w, h) = (w.trim().parse::<i32>().ok()?, h.parse::<i32>().ok()?);
    (w >= 320 && h >= 240).then_some((w, h))
}

/// FastFlag Settings "Roblox screen size": resizes the just-opened Roblox window, centred on the main
/// screen (clamped to the screen). Only the window changes; Roblox's render quality stays as it is.
fn apply_window_size(store: &Settings) {
    let Some((w, h)) = store.get_field(fastflags::FFS, "FFSRobloxResolutionCombo").as_deref().and_then(parse_window_size) else {
        return;
    };
    let area = win::tiler_win::primary_work_area();
    let (w, h) = (w.min(area.w), h.min(area.h));
    let rect = window_tiler::Rect { x: area.x + (area.w - w) / 2, y: area.y + (area.h - h) / 2, w, h };
    for hwnd in win::tiler_win::find_roblox_windows() {
        win::tiler_win::place_window(hwnd, rect);
    }
    log::line(LAUNCH, &format!("Roblox window set to {w}x{h}."));
}

/// Closes running Roblox clients: politely first, then by force after [`CLOSE_GRACE`] (section 7).
/// Returns once they are gone (or the kill has had [`CLOSE_GRACE`] too), so the new client
/// does not start while an old one still holds Roblox's single-instance lock.
fn close_running_roblox() {
    let running = win::pids_named(&ROBLOX_PROCESSES).len();
    if running == 0 {
        return;
    }
    log::line(LAUNCH, &format!("Closed {running} running Roblox process(es)."));
    win::close_processes(&ROBLOX_PROCESSES, false);
    if wait_until_closed(CLOSE_GRACE) {
        return;
    }
    win::close_processes(&ROBLOX_PROCESSES, true);
    if !wait_until_closed(CLOSE_GRACE) {
        log::line(LAUNCH, "old Roblox processes are still running; launching anyway");
    }
}

/// True once no Roblox process is left, false when `limit` runs out first.
fn wait_until_closed(limit: Duration) -> bool {
    let started = Instant::now();
    while win::any_running(&ROBLOX_PROCESSES) {
        if started.elapsed() >= limit {
            return false;
        }
        sleep(POLL_EVERY);
    }
    true
}

/// Writes the deployment channel into RobloxPlayer's registry key (`""` for LIVE, or the active
/// non-LIVE channel name) and verifies read-back (SPEC 1 § 5).
fn apply_channel_registry(channel: &str) -> Result<(), String> {
    let reg_val = if channel.eq_ignore_ascii_case("LIVE") { "" } else { channel };
    let mut errors = Vec::new();
    for site in ["www.roblox.com", "www.roblox.cn"] {
        match win::reparse::set_and_verify_hkcu_sz(CHANNEL_KEY, site, reg_val) {
            Ok(()) => log::line(LAUNCH, &format!("Channel registry verified ({site} -> '{channel}')")),
            Err(e) => {
                log::line(LAUNCH, &format!("Channel registry FAIL ({site}): {e}"));
                errors.push(format!("{site}: {e}"));
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Rewrites `+channel:<ch>` on `roblox-player:` launch arguments when targeting a non-LIVE channel.
pub fn apply_channel_to_args(args: &[String], channel: &str) -> Vec<String> {
    if channel.eq_ignore_ascii_case("LIVE") {
        return args.to_vec();
    }
    args.iter()
        .map(|arg| {
            if !arg.to_ascii_lowercase().starts_with("roblox-player:") {
                return arg.clone();
            }
            let mut parts: Vec<String> = arg
                .split('+')
                .filter(|p| !p.to_ascii_lowercase().starts_with("channel:"))
                .map(str::to_owned)
                .collect();
            parts.push(format!("channel:{channel}"));
            parts.join("+")
        })
        .collect()
}

/// Computes and writes `ClientAppSettings.json` targets (with read-back verification + retry once)
/// using the specified profile's `FastFlagProfiles\<profile_id>.json` (preserving `CHANNEL_PIN`
/// precedence when `FORCE_LIVE_CHANNEL` is on, or writing exact `{}` when empty / `VANILLA_NO_FLAGS` is on).
pub fn apply_profile_flags(
    store: &Settings,
    app_dir: &Path,
    effective_profile_id: &str,
    roblox_exe: Option<&Path>,
) -> Result<usize, String> {
    if !cfg!(test) {
        if store.switch(settings::PRIMARY_INJECTOR_FFM) {
            log::line(
                LAUNCH,
                "Primary FastFlag Injector is FFM — skipping ClientAppSettings.json write.",
            );
            return Ok(0);
        }
        let ffm_st = crate::ffm_bridge::status(store);
        if !store.switch(settings::VANILLA_NO_FLAGS)
            && crate::ffm_bridge::should_skip_startup_json(store, &ffm_st)
        {
            log::line(
                LAUNCH,
                &format!(
                    "FFM active with scheduled_apply_delay={}s — skipping ClientAppSettings.json write.",
                    ffm_st.settings.scheduled_apply_delay
                ),
            );
            return Ok(0);
        }
    }
    let user_json = version_profiles::load_profile_flags(app_dir, effective_profile_id);
    let (flags, warnings) = fastflags::compute_checked(store, &user_json);
    for w in warnings {
        log::line(LAUNCH, &w);
    }
    let bytes = fastflags::to_json(&flags);
    let written = fastflags::write_targets_verified(&fastflags::targets(roblox_exe), &bytes)?;
    if flags.is_empty() {
        fastflags::handle_empty_flags_if_running(store);
    }
    Ok(written)
}

/// Starts Roblox with `args` and returns at once: no flags, no waiting (section 5.4, used when
/// "Launch via Muttstrap" is off but a link still reaches Muttstrap).
pub fn start_direct(args: &[String]) -> Result<(), String> {
    let exe = find_player().ok_or("Roblox is not installed")?;
    let dir = exe.parent().ok_or("Roblox path has no folder")?;
    Command::new(&exe).args(args).current_dir(dir).spawn().map(drop).map_err(|e| format!("Roblox did not start: {e}"))
}

/// Per-launch overrides applied without mutating saved `settings.json` or `version-profiles.json`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaunchOptions<'a> {
    pub version_profile_override: Option<&'a str>,
    pub multi_instance_override: bool,
}

/// The launch pipeline (sections 5.1 and 6): Park-and-Rename version profile resolution, close/reap
/// clients, install/update, verified LIVE channel lock, mods & skybox sync, per-profile FastFlags,
/// pre-launch PrivacyMode, bg_fps EcoQoS watcher, Roblox spawn + window wait, optional multi-window
/// tiling, and ActivityWatcher / Discord RPC / Custom Integrations startup.
/// `args` go to Roblox as separate argv entries; a plain launch passes none.
/// `report` receives each progress message. Blocks until Roblox shows its window, so run it
/// on a worker thread. Ok = message to show when done, Err = message to show when it failed.
/// Every progress message and the outcome also go to the runtime log (Console page).
pub fn launch(store: &Arc<Settings>, args: &[String], report: &dyn Fn(&str)) -> Result<&'static str, String> {
    launch_with_options(store, args, LaunchOptions::default(), report)
}

/// Launch pipeline with optional per-launch `-versionprofile <id>` and `-multiinstance` overrides.
/// Neither override mutates saved `activeProfileId` or `settings.json`.
pub fn launch_with_options(
    store: &Arc<Settings>,
    args: &[String],
    opts: LaunchOptions<'_>,
    report: &dyn Fn(&str),
) -> Result<&'static str, String> {
    let never_cancel = AtomicBool::new(false);
    launch_with_progress(store, args, opts, &never_cancel, &|p| report(&p.message))
}

/// Launch pipeline with structured byte/package progress and cooperative cancellation (for `SplashWindow`).
pub fn launch_with_progress(
    store: &Arc<Settings>,
    args: &[String],
    opts: LaunchOptions<'_>,
    cancel: &AtomicBool,
    on_progress: &dyn Fn(&install::InstallProgress),
) -> Result<&'static str, String> {
    let wrapped = |p: &install::InstallProgress| {
        log::line(LAUNCH, &p.message);
        on_progress(p);
    };
    let result = launch_steps(store, args, opts, cancel, &wrapped);
    match &result {
        Ok(done) => log::line(LAUNCH, done),
        Err(e) => log::line(LAUNCH, &format!("Launch failed: {e}")),
    }
    result
}

fn launch_steps(
    store: &Arc<Settings>,
    args: &[String],
    opts: LaunchOptions<'_>,
    cancel: &AtomicBool,
    on_progress: &dyn Fn(&install::InstallProgress),
) -> Result<&'static str, String> {
    let failed = |e: String| format!("Roblox install failed: {e}");
    let stage = |msg: &str, frac: f32| on_progress(&install::InstallProgress::stage(msg, frac));
    stage("Checking Roblox...", 0.05);
    if cancel.load(Ordering::SeqCst) {
        return Err("Launch cancelled by user.".into());
    }
    let multi_on = opts.multi_instance_override || store.switch(settings::MULTI_INSTANCE);
    if !multi_on && store.switch(settings::CONFIRM_LAUNCHES) && win::any_running(&[PLAYER_EXE]) {
        let loc = i18n::normalize_locale(&store.get_str("locale", "en"));
        if !win::ask_yes_no("Muttstrap", i18n::t(loc, "confirm_launch_text")) {
            // a deliberate "No" is a cancel, so the splash closes without an error box
            cancel.store(true, Ordering::SeqCst);
            return Err("Launch cancelled by user.".into());
        }
    }
    let root = versions_root().ok_or("LOCALAPPDATA is not set")?;
    let parked = version_profiles::parked_root().ok_or("LOCALAPPDATA is not set")?;
    let app_dir = settings::app_dir();
    let state_path = version_profiles::state_path(&app_dir);

    version_profiles::migrate_legacy_parked_installs(&root, &parked);
    let mut profiles_state = version_profiles::ProfilesState::load(&state_path);
    version_profiles::migrate_global_flags_if_needed(&app_dir, &profiles_state.active_profile_id);

    let effective_profile_id = profiles_state
        .resolve_profile(opts.version_profile_override)
        .map_err(failed)?
        .id
        .clone();

    let force_live = store.switch(settings::FORCE_LIVE_CHANNEL);
    let plan = install::plan_for_profile(
        &root,
        &parked,
        &mut profiles_state,
        opts.version_profile_override,
        force_live,
    )
    .map_err(failed)?;
    if let Err(e) = profiles_state.save(&state_path) {
        log::line(LAUNCH, &format!("Could not save version-profiles.json: {e}"));
    }

    if multi_on {
        multi::close_stuck_clients();
    } else {
        close_running_roblox();
    }
    // background updates: start the installed build now when the new one may install for next time
    let deferred = bg_update::try_defer(store, &plan, &effective_profile_id, &root);
    let exe = match &deferred {
        Some(installed) => installed.clone(),
        None => {
            bg_update::wait_if_running(cancel, on_progress);
            install::ensure_with_progress(&plan, cancel, on_progress).map_err(failed)?
        }
    };

    // Record the verified installed hash on the resolved profile without touching activeProfileId.
    if let Some(p) = profiles_state.find_profile_mut(&effective_profile_id).filter(|_| deferred.is_none()) {
        if p.installed_version_guid.as_deref() != Some(plan.version.as_str()) {
            p.installed_version_guid = Some(plan.version.clone());
            let _ = profiles_state.save(&state_path);
        }
    }

    if force_live || !plan.channel.eq_ignore_ascii_case("LIVE") {
        let _ = apply_channel_registry(&plan.channel);
    }

    if let Some(build_dir) = exe.parent() {
        stage("Syncing mods...", 0.93);
        if let Err(e) = mods::sync_for_build(build_dir) {
            log::line(LAUNCH, &format!("Mods could not be synced: {e}"));
        }
    }

    stage("Writing ClientSettings.json...", 0.95);
    // which game is opening decides the game-only Auto-run presets written below
    crate::auto_presets::on_launch(args);
    if let Err(e) = apply_profile_flags(store, &app_dir, &effective_profile_id, Some(&exe)) {
        // Still launch even if ClientAppSettings.json cannot be written.
        log::line(LAUNCH, &format!("ClientAppSettings.json could not be written: {e}"));
    }

    privacy::apply_before_launch(store);
    bg_fps::apply(store);

    if cancel.load(Ordering::SeqCst) {
        return Err("Launch cancelled by user.".into());
    }

    let launch_utc_secs = activity::unix_now_secs();
    stage("Starting Roblox...", 0.97);
    let dir = exe.parent().ok_or("Roblox path has no folder")?;
    let launch_args = apply_channel_to_args(args, &plan.channel);
    let mut child = Command::new(&exe)
        .args(&launch_args)
        .current_dir(dir)
        .spawn()
        .map_err(|e| format!("Roblox did not start: {e}"))?;
    let launched = multi::record_launch(child.id());
    LAST_LAUNCHED_PID.store(child.id(), Ordering::SeqCst);

    on_progress(&install::InstallProgress::indeterminate("Waiting for Roblox to open..."));
    for _ in 0..WINDOW_CHECKS {
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            return Err("Launch cancelled by user.".into());
        }
        if child.try_wait().ok().flatten().is_some() {
            return Err("Roblox closed unexpectedly".into());
        }
        if win::has_visible_window(child.id()) {
            break;
        }
        sleep(POLL_EVERY);
        // The launcher pops up when Roblox wants to self-update; Ensure already installed the
        // latest build, so close any launcher spawned during this 30 s wait.
        win::close_processes(&[LAUNCHER], true);
    }
    multi::reap_older_clients(dir.to_path_buf(), child.id(), launched, multi_on);
    let mut tiled = false;
    if multi_on {
        let layout_str = store.get_str("windowTileLayout", "");
        if !layout_str.is_empty() && win::tiler_win::find_roblox_windows().len() >= 2 {
            let _ = window_tiler::tile_roblox_windows(window_tiler::TileLayout::from_label(&layout_str));
            tiled = true;
        }
    }
    if !tiled {
        apply_window_size(store);
    }
    integrations::on_roblox_launch(store, launch_utc_secs);
    // Layer 2 Live FastFlag Engine (strict PID-build guarded, standalone or companion-yielded).
    if store.switch(settings::VANILLA_NO_FLAGS) {
        log::line(LAUNCH, "Vanilla / No Flags at All mode active — skipping Layer-2 Live FastFlag injection.");
    } else {
        let live_user_json = version_profiles::load_profile_flags(&app_dir, &effective_profile_id);
        let mut live_computed = fastflags::compute(store, &live_user_json);
        crate::game_profiles::overlay_active_flags(&mut live_computed);
        live_flags::on_roblox_launched(store, live_computed);
    }
    stage("Roblox opened", 1.0);
    Ok("Roblox opened")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_size_tags_parse_and_default_does_nothing() {
        assert_eq!(parse_window_size("tag:1920x1080"), Some((1920, 1080)));
        assert_eq!(parse_window_size("3840x2160 (4K)"), Some((3840, 2160)));
        assert_eq!(parse_window_size("tag:Default"), None);
        assert_eq!(parse_window_size("10x10"), None, "nonsense sizes are refused");
    }

    fn make_build(root: &Path, name: &str, with_dll: bool, age_secs: u64) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join(PLAYER_EXE);
        fs::write(&exe, b"x").unwrap();
        fs::write(dir.join(APP_SETTINGS), b"x").unwrap();
        if with_dll {
            fs::write(dir.join(PLAYER_DLL), b"x").unwrap();
        }
        let when = SystemTime::now() - Duration::from_secs(age_secs);
        fs::File::options().write(true).open(&exe).unwrap().set_modified(when).unwrap();
        exe
    }

    #[test]
    fn newest_complete_build_wins() {
        let root = std::env::temp_dir().join(format!("muttstrap-versions-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        make_build(&root, "version-old", true, 3600);
        let newest = make_build(&root, "version-new", true, 60);
        make_build(&root, "version-newer-but-broken", false, 1); // no dll
        make_build(&root, "not-a-version", true, 0); // wrong folder name
        assert_eq!(newest_build(&root), Some(newest));
        assert!(!is_complete(&root.join("version-newer-but-broken")));
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(newest_build(&root), None, "missing root");
    }

    #[test]
    fn apply_profile_flags_uses_override_profile_and_keeps_channel_pin() {
        let root = std::env::temp_dir().join(format!("muttstrap-roblox-flags-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let build_dir = root.join("version").join("version-11223344");
        fs::create_dir_all(&build_dir).unwrap();
        let fake_exe = build_dir.join(PLAYER_EXE);
        fs::write(&fake_exe, b"x").unwrap();

        version_profiles::save_profile_flags(&root, "live-builtin", r#"{"FFlagFromLive":"True"}"#).unwrap();
        version_profiles::save_profile_flags(
            &root,
            "pinned-alt",
            r#"{"FFlagFromPinned":"True","FFlagEnableDesktopApp":"True"}"#,
        )
        .unwrap();

        let cfg = root.join("settings.json");
        fs::write(&cfg, r#"{"forceLiveClientChannelEnabled":true,"fastFlagSettings":{"FFSFasterSpeedPhysicsToggle":false}}"#).unwrap();
        let store = Settings::open(cfg);

        // Apply flags for `pinned-alt` specifically; write into build_dir\ClientSettings\ClientAppSettings.json
        let user_json = version_profiles::load_profile_flags(&root, "pinned-alt");
        let flags = fastflags::compute(&store, &user_json);
        let cas = build_dir.join("ClientSettings").join("ClientAppSettings.json");
        fastflags::write_targets(std::slice::from_ref(&cas), &fastflags::to_json(&flags)).unwrap();

        let written: serde_json::Value = serde_json::from_slice(&fs::read(&cas).unwrap()).unwrap();
        assert_eq!(written["FFlagFromPinned"], "True");
        assert!(written.get("FFlagFromLive").is_none());
        // CHANNEL_PIN must still win over user flags when FORCE_LIVE_CHANNEL is true
        assert_eq!(written["FFlagEnableDesktopApp"], "False");
        assert_eq!(written["DFFlagUpdateClientChannelA"], "True");

        // VANILLA_NO_FLAGS writes exact `{}` over stale ClientAppSettings.json
        store.set(settings::VANILLA_NO_FLAGS.0, serde_json::Value::Bool(true));
        let vanilla_flags = fastflags::compute(&store, &user_json);
        assert!(vanilla_flags.is_empty());
        fastflags::write_targets_verified(std::slice::from_ref(&cas), &fastflags::to_json(&vanilla_flags)).unwrap();
        assert_eq!(fs::read_to_string(&cas).unwrap(), "{}");

        fs::remove_dir_all(&root).unwrap();
    }
}
