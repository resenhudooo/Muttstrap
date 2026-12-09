// Muttstrap - entry point.
// a GUI app in every build: no console window pops up (debug builds are what gets run day to day too)
#![windows_subsystem = "windows"]
mod about;
mod accounts;
mod activity;
mod advisor;
mod auto_presets;
mod appearance;
mod bg_fps;
mod bg_update;
mod cleanup;
mod crash_analyzer;
mod custom_macros;
mod custom_integrations;
mod datacenters;
mod discord_rpc;
mod fastflags;
mod ffm_bridge;
mod first_run;
mod flag_defaults;
mod flag_editor;
mod flag_import;
mod font_preview;
mod game_profiles;
mod global_settings;
mod gpu;
mod health_check;
mod http;
mod i18n;
mod i18n_pages;
mod imported_sets;
mod importer;
mod install;
mod integrations;
mod known_flags;
mod links;
mod live_flags;
mod log;
mod lowest_ping;
mod macro_engine;
mod mods;
mod multi;
mod onboarding;
mod offset_discovery;
mod offset_loader;
mod optimizer;
mod playtime;
mod prefs;
mod preset_editor;
mod preset_merge;
mod presets;
mod recent_servers;
mod privacy;
mod roblox;
mod roblox_api;
mod scrubber;
mod search;
mod self_check;
mod server_browser;
mod settings;
mod shop;
mod shortcuts;
mod splash;
mod stream_mode;
mod studio;
mod studio_rpc;
mod tray;
mod updater;
mod version_profiles;
mod win;
mod window_tiler;

use slint::ComponentHandle;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

slint::include_modules!();

/// What a footer / title-bar button asks for.
#[derive(Clone, PartialEq)]
enum Job {
    /// Footer "Save"
    Save,
    /// Footer "Save and Launch"
    SaveAndLaunch,
    /// Launch without saving, with these Roblox args: none for title-bar Play, a link for Join Game
    Launch(Vec<String>),
}

/// One job at a time; extra clicks while one runs are ignored.
static BUSY: AtomicBool = AtomicBool::new(false);
/// Number of the newest job. Footer updates from an older job are dropped, so a late message
/// or reset timer from job 1 never overwrites what job 2 is showing.
static LATEST_JOB: AtomicU64 = AtomicU64::new(0);

/// How long a finished job's message stays in the footer before it returns to "Ready".
const DONE_SHOWN_FOR: Duration = Duration::from_millis(2500);
const ERROR_SHOWN_FOR: Duration = Duration::from_secs(6);

/// Early CLI subcommands that must run before first-run self-installation or loading UI state.
fn run_early_cli(args: &[String]) -> Option<i32> {
    if args.iter().any(|a| a.trim().eq_ignore_ascii_case("--self-check")) {
        return Some(self_check::run());
    }
    if let Some(first) = args.first().map(String::as_str) {
        if first.eq_ignore_ascii_case("--optimizer") {
            return Some(optimizer::handle_optimizer_cli(args));
        }
        if first.eq_ignore_ascii_case("--ping-shield") {
            return Some(optimizer::handle_ping_shield_cli(args));
        }
        if first.eq_ignore_ascii_case("--gpu-amd") {
            return Some(gpu::handle_amd_cli(args));
        }
    }
    if let Some(code) = updater::handle_update_arg(args) {
        return Some(code);
    }
    if let Some(code) = bg_update::handle_arg(args) {
        return Some(code);
    }
    if let Some(code) = first_run::handle_uninstall(args) {
        return Some(code);
    }
    None
}

/// Connects `SettingsBridge.open_versions_manager` so Settings opens the `VersionsDialog` modal.
fn wire_versions_dialog_opener(app: &AppWindow) {
    let weak = app.as_weak();
    app.global::<SettingsBridge>().on_open_versions_manager(move || {
        if let Some(a) = weak.upgrade() {
            let vm = a.global::<VersionsManager>();
            vm.invoke_refresh();
            vm.set_open(true);
        }
    });
}

fn main() -> Result<(), slint::PlatformError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = run_early_cli(&args) {
        std::process::exit(code);
    }
    win::tray::set_app_user_model_id(win::tray::APP_USER_MODEL_ID);
    if let Some(code) = first_run::ensure_installed(&args) {
        std::process::exit(code);
    }

    let store = Arc::new(settings::Settings::open(settings::Settings::default_path()));
    http::sync_from_settings(&store);
    live_flags::init_from_disk_cache();
    if std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none() {
        ffm_bridge::publish_heartbeat(&store, true);
    }
    if let Some(code) = run_headless(&store, &args) {
        std::process::exit(code);
    }

    let app = create_app_window()?;
    prefs::load(&app, &store);
    i18n::offer_windows_language(&app, &store);
    appearance::wire(&app, &store);
    shop::wire(&app);
    mods::wire(&app, &store);
    presets::wire(&app, &store);
    preset_editor::wire(&app, &store);
    preset_merge::wire(&app, &store);
    recent_servers::wire(&app);
    flag_editor::wire(&app, &store);
    known_flags::wire(&app, &store);
    known_flags::wire_browser(&app);
    global_settings::wire(&app, &store);
    integrations::wire(&app, &store);
    multi::apply(&store);
    bg_fps::apply(&store);
    optimizer::wire(&app, &store);
    advisor::wire(&app, &store);
    macro_engine::wire(&app, &store);
    log::wire(&app, &store);
    importer::wire_settings_ui(&app, &store);
    ffm_bridge::wire_conflict_dialog(&app, &store);
    updater::wire(&app, &store);
    about::wire(&app);
    onboarding::wire(&app, &store);
    if !cfg!(test)
        && !onboarding::is_pending(&store)
        && std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none()
        && std::env::var_os("MUTTSTRAP_DEV_ONBOARDING").is_none()
    {
        schedule_startup_ffm_check(app.as_weak(), store.clone(), 0);
    }
    {
        let (weak, store_p) = (app.as_weak(), store.clone());
        app.on_page_opened(move |page| {
            if cfg!(test) || std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_some() {
                return;
            }
            let Some(a) = weak.upgrade() else { return };
            let ctx = match page {
                2 => "Flag Presets",
                15 => "FastFlag Editor",
                _ => return,
            };
            let _ = ffm_bridge::maybe_prompt_conflict(&a, &store_p, ctx);
        });
    }
    {
        // About's flashy "CLICK ME!!" tag stays until About is opened once, then never again
        let nav = app.global::<NavState>();
        nav.set_show_click_me(!store.switch(settings::ABOUT_CLICK_ME_SEEN));
        let s = store.clone();
        nav.on_about_opened(move || {
            s.set(settings::ABOUT_CLICK_ME_SEEN.0, serde_json::Value::Bool(true));
            let _ = s.save();
        });
    }
    {
        let sb = app.global::<SettingsBridge>();
        sb.set_proxy_detected(win::proxy::describe_system_proxy().into());
        let weak = app.as_weak();
        let store_s = store.clone();
        sb.on_launch_studio(move || {
            let Some(a) = weak.upgrade() else { return };
            let sb = a.global::<SettingsBridge>();
            if sb.get_studio_busy() {
                return;
            }
            sb.set_studio_busy(true);
            sb.set_studio_status("Checking isolated Roblox Studio...".into());
            let weak_bg = weak.clone();
            let store_bg = store_s.clone();
            std::thread::spawn(move || {
                let res = studio::launch(&store_bg, &[], &|msg| {
                    let m = msg.to_owned();
                    let _ = weak_bg.upgrade_in_event_loop(move |a| {
                        a.global::<SettingsBridge>().set_studio_status(m.into());
                    });
                });
                let _ = weak_bg.upgrade_in_event_loop(move |a| {
                    let sb = a.global::<SettingsBridge>();
                    sb.set_studio_busy(false);
                    match res {
                        Ok(done) => sb.set_studio_status(done.into()),
                        Err(e) => sb.set_studio_status(e.into()),
                    }
                });
            });
        });
    }
    search::wire(&app, &store);
    version_profiles::wire(&app);
    wire_versions_dialog_opener(&app);
    {
        let (weak, store_s) = (app.as_weak(), store.clone());
        app.on_save(move || {
            let Some(a) = weak.upgrade() else { return };
            let _ = preset_editor::save_active_draft_if_dirty(&a, &store_s);
            start_job(&weak, &store_s, Job::Save);
            if !cfg!(test)
                && std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none()
                && matches!(a.get_current_page(), 2 | 7 | 8 | 15)
            {
                let _ = ffm_bridge::maybe_prompt_conflict(&a, &store_s, "Save FastFlags");
            }
        });
    }
    wire_autosave(&app, &store);
    {
        let (weak, store_l) = (app.as_weak(), store.clone());
        app.on_save_and_launch(move || {
            let Some(a) = weak.upgrade() else { return };
            let _ = preset_editor::save_active_draft_if_dirty(&a, &store_l);
            launch_with_conflict_check(&weak, &store_l, Job::SaveAndLaunch);
        });
    }
    app.on_quick_launch(launch_handler(&app, &store, Job::Launch(vec![])));
    app.on_join_game(join_handler(&app, &store));
    links::wire(&app);
    accounts::wire(&app, &store);
    tray::start(app.as_weak(), store.clone());
    if std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none() {
        live_flags::start_watchdog(store.clone());
    }

    {
        let store_close = store.clone();
        let weak_close = app.as_weak();
        app.window().on_close_requested(move || {
            // only hide when there really is a tray icon to bring the window back
            if tray::is_active()
                && store_close.get_bool("minimizeToTray", false)
                && std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none()
            {
                if let Some(a) = weak_close.upgrade() {
                    let _ = a.hide();
                }
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        });
    }

    // keep roblox:// pointing at the right exe & run background maintenance + startup Self-Dumper; skipped for dev snapshots
    if std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none() {
        let store = store.clone();
        let weak_startup = app.as_weak();
        std::thread::spawn(move || {
            links::repair_schemes();
            links::register_handler(&store);
            if let (Some(versions), Some(parked)) = (roblox::versions_root(), version_profiles::parked_root()) {
                version_profiles::migrate_legacy_parked_installs(&versions, &parked);
            }
            let app_dir = settings::app_dir();
            let active_id =
                version_profiles::ProfilesState::load(&version_profiles::state_path(&app_dir)).active_profile_id;
            version_profiles::migrate_global_flags_if_needed(&app_dir, &active_id);

            if !cfg!(test)
                && !onboarding::is_pending(&store)
                && std::env::var_os("MUTTSTRAP_DEV_ONBOARDING").is_none()
            {
                let weak_prog = weak_startup.clone();
                let res = live_flags::sync_update_and_self_dump(&store, false, &|msg| {
                    let m = msg.to_owned();
                    let _ = weak_prog.upgrade_in_event_loop(move |a| {
                        if !BUSY.load(Ordering::SeqCst) {
                            a.set_status(m.clone().into());
                        }
                        a.global::<ConsoleBridge>().set_live_engine_status(m.clone().into());
                        a.global::<FlagEditor>().set_inspector_status(m.into());
                    });
                });
                let store_ui = store.clone();
                let _ = weak_startup.upgrade_in_event_loop(move |a| {
                    if !BUSY.load(Ordering::SeqCst) {
                        a.set_status("Ready".into());
                    }
                    a.global::<ConsoleBridge>()
                        .set_live_engine_status(live_flags::status_summary().into());
                    flag_editor::refresh_rows(&a, &store_ui);
                    match res {
                        Ok(msg) => {
                            let status = known_flags::snapshot()
                                .map(|s| s.format_loaded_status())
                                .unwrap_or(msg);
                            a.global::<FlagEditor>().set_inspector_status(status.into());
                        }
                        Err(e) => {
                            log::line("LiveFlags", &format!("Startup Self-Dumper skipped: {e}"));
                            a.global::<FlagEditor>().set_inspector_status(format!("Self-Dump note: {e}").into());
                        }
                    }
                });
            }
        });
    }

    // Dev aid: MUTTSTRAP_DEV_SIZE=1920x1080 pins physical window dimensions (run with SLINT_SCALE_FACTOR=1).
    if let Some((w, h)) = std::env::var("MUTTSTRAP_DEV_SIZE")
        .ok()
        .and_then(|s| s.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))))
    {
        app.window().set_position(slint::PhysicalPosition::new(0, 0));
        app.window().set_size(slint::PhysicalSize::new(w, h));
    }
    // Dev aid: MUTTSTRAP_DEV_PAGE=<nav index> opens straight onto a page for capture.
    if let Some(page) = std::env::var("MUTTSTRAP_DEV_PAGE").ok().and_then(|s| s.parse().ok()) {
        app.set_current_page(page);
    }
    // Dev aid: MUTTSTRAP_DEV_SNAPSHOT=<out.png> renders one frame from the window's own buffer and exits.
    if let Ok(path) = std::env::var("MUTTSTRAP_DEV_SNAPSHOT") {
        // off-screen, so it neither covers the desktop nor catches stray wheel events
        app.window().set_position(slint::PhysicalPosition::new(-4000, 0));
        let weak = app.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(700), move || {
            let Some(app) = weak.upgrade() else { return };
            match app.window().take_snapshot() {
                Ok(buf) => {
                    let saved = image::RgbaImage::from_raw(buf.width(), buf.height(), buf.as_bytes().to_vec())
                        .map(|img| img.save(&path));
                    if !matches!(saved, Some(Ok(()))) {
                        eprintln!("snapshot: could not write {path}");
                    }
                }
                Err(e) => eprintln!("snapshot failed: {e}"),
            }
            let _ = slint::quit_event_loop();
        });
    }

    app.show()?;
    if std::env::var_os("MUTTSTRAP_DEV_SIZE").is_none() && std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none() {
        splash::schedule_center_on_primary(app.as_weak());
    }
    let ran = slint::run_event_loop_until_quit();
    let _ = app.hide();
    macro_engine::stop();
    live_flags::stop_watchdog();
    multi::finish_reaping();
    activity::wait_for_active_sessions();
    bg_fps::stop();
    studio_rpc::stop();
    discord_rpc::shutdown();
    tray::shutdown();
    if std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none() {
        ffm_bridge::publish_heartbeat(&store, false);
    }
    ran
}

/// Startup dispatch: `--save-and-launch` or a Roblox link in argv launches Roblox
/// with the frameless splash progress dialog (or silent with `--no-splash`). Returns the exit code,
/// or None to open the main window. Never logs the link.
fn run_headless(store: &Arc<settings::Settings>, args: &[String]) -> Option<i32> {
    if let Some(code) = run_early_cli(args) {
        return Some(code);
    }
    let use_splash = !splash::wants_no_splash(args) && std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none();
    // Dev aid: MUTTSTRAP_DEV_SPLASH=<seconds> shows the launch splash with a fake wait (no Roblox started).
    if let Some(secs) = std::env::var("MUTTSTRAP_DEV_SPLASH").ok().and_then(|s| s.parse::<u64>().ok()) {
        return Some(splash::run_dev_preview(store, secs));
    }
    if let Some(studio_args) = studio::parse_studio_cli(args) {
        if use_splash {
            return Some(splash::run_studio_with_splash(store, studio_args));
        }
        let res = studio::launch(store, &studio_args, &|msg| eprintln!("{msg}"));
        return Some(exit_code(res));
    }
    let cli = accounts::parse_launch_cli(args);
    let launch_args = if links::wants_headless_launch(args) {
        vec![]
    } else {
        let roblox_args = links::link_to_args(&cli.link?);
        if !cli.multi_instance && !store.switch(settings::PROTOCOL_INTERCEPTION) {
            // "Launch via Muttstrap" is off: hand the link straight to Roblox, no flags, no window
            return Some(exit_code(roblox::start_direct(&roblox_args).map(|()| "Roblox started")));
        }
        roblox_args
    };
    let profile_override = cli.version_profile.or_else(|| version_profiles::parse_version_profile_arg(args));
    if let Some(profile_id) = profile_override.as_deref() {
        log::line(log::LAUNCH, &format!("Using per-launch version profile override: {profile_id}"));
    }
    if cli.multi_instance {
        // Force Multi Roblox for this process only without saving to settings.json
        multi::hold_for_headless();
    } else {
        multi::apply(store);
    }
    // macros and live FastFlag enforcement must work in the game this link opens, not only in GUI mode
    macro_engine::start_saved();
    live_flags::start_watchdog(store.clone());
    let code = if use_splash {
        splash::run_headless_with_splash(store, launch_args, profile_override, cli.multi_instance)
    } else {
        let res = roblox::launch_with_options(
            store,
            &launch_args,
            roblox::LaunchOptions {
                version_profile_override: profile_override.as_deref(),
                multi_instance_override: cli.multi_instance,
            },
            &|msg| eprintln!("{msg}"),
        );
        exit_code(res)
    };
    if code == 0 {
        live_flags::wait_for_pending_launch_apply();
        macro_engine::hold_until_roblox_exits();
    }
    macro_engine::stop();
    multi::finish_reaping();
    activity::wait_for_active_sessions();
    if code == 0 {
        live_flags::hold_until_roblox_exits_if_needed(store);
    }
    live_flags::stop_watchdog();
    bg_fps::stop();
    discord_rpc::shutdown();
    tray::shutdown();
    Some(code)
}

/// Prints a headless launch's outcome and turns it into a process exit code.
fn exit_code(result: Result<&str, String>) -> i32 {
    match result {
        Ok(done) => {
            eprintln!("{done}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            // headless runs have no window or console, so show the error instead of dropping the link silently
            win::show_error("Muttstrap", &e);
            1
        }
    }
}

fn should_retry_software_renderer(backend_unset: bool, err: &str) -> bool {
    if !backend_unset {
        return false;
    }
    let lower = err.to_ascii_lowercase();
    lower.contains("opengl")
        || lower.contains("wgl")
        || lower.contains("femtovg")
        || lower.contains("skia")
        || lower.contains("shader")
        || lower.contains("surface")
        || lower.contains("graphics")
        || lower.contains("renderer")
        || lower.contains("pixel format")
        || lower.contains("context")
}

/// Creates the Slint main window, falling back cleanly to `SLINT_BACKEND=winit-software`
/// when a Win10/VM OpenGL/WGL driver rejects hardware initialization.
fn create_app_window() -> Result<AppWindow, slint::PlatformError> {
    match AppWindow::new() {
        Ok(app) => Ok(app),
        Err(err) => {
            let msg = err.to_string();
            let backend_unset = std::env::var_os("SLINT_BACKEND").is_none();
            if should_retry_software_renderer(backend_unset, &msg) {
                eprintln!(
                    "Renderer initialization failed ({msg}); retrying with SLINT_BACKEND=winit-software"
                );
                log::line(
                    "Startup",
                    &format!(
                        "Renderer init failed ({msg}); retrying with SLINT_BACKEND=winit-software"
                    ),
                );
                std::env::set_var("SLINT_BACKEND", "winit-software");
                AppWindow::new()
            } else {
                Err(err)
            }
        }
    }
}

fn schedule_startup_ffm_check(
    weak: slint::Weak<AppWindow>,
    store: Arc<settings::Settings>,
    attempts: u32,
) {
    let delay = if attempts == 0 {
        Duration::from_millis(550)
    } else {
        Duration::from_millis(250)
    };
    slint::Timer::single_shot(delay, move || {
        let Some(a) = weak.upgrade() else { return };
        if a.global::<LangPrompt>().get_visible() || a.global::<OnboardingState>().get_step() != 0 {
            if attempts < 120 {
                schedule_startup_ffm_check(weak, store, attempts + 1);
            }
            return;
        }
        let _ = ffm_bridge::maybe_prompt_conflict(&a, &store, "Startup");
    });
}

static PENDING_LAUNCH_SEQ: AtomicU64 = AtomicU64::new(0);

fn launch_with_conflict_check(
    weak: &slint::Weak<AppWindow>,
    store: &Arc<settings::Settings>,
    job: Job,
) {
    let Some(a) = weak.upgrade() else { return };
    if cfg!(test) || std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_some() {
        start_job(weak, store, job);
        return;
    }
    if ffm_bridge::maybe_prompt_conflict(&a, store, "Launch") == ffm_bridge::FfmConflictKind::None {
        start_job(weak, store, job);
        return;
    }
    let seq = PENDING_LAUNCH_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    wait_conflict_then_launch(weak.clone(), store.clone(), job, seq);
}

fn wait_conflict_then_launch(
    weak: slint::Weak<AppWindow>,
    store: Arc<settings::Settings>,
    job: Job,
    seq: u64,
) {
    slint::Timer::single_shot(Duration::from_millis(80), move || {
        if PENDING_LAUNCH_SEQ.load(Ordering::SeqCst) != seq {
            return;
        }
        let Some(a) = weak.upgrade() else { return };
        if a.global::<SettingsBridge>().get_ffm_conflict_mode() != 0 {
            wait_conflict_then_launch(weak, store, job, seq);
            return;
        }
        start_job(&weak, &store, job);
    });
}

/// Button handler: runs `job` after checking live FFM conflicts.
fn launch_handler(app: &AppWindow, store: &Arc<settings::Settings>, job: Job) -> impl FnMut() + 'static {
    let weak = app.as_weak();
    let store = store.clone();
    move || launch_with_conflict_check(&weak, &store, job.clone())
}

/// Home "Join Game" PLAY: launches the place without saving, or says why it cannot.
fn join_handler(app: &AppWindow, store: &Arc<settings::Settings>) -> impl FnMut(slint::SharedString, slint::SharedString) + 'static {
    let weak = app.as_weak();
    let store = store.clone();
    move |game, server| match links::join_game_url(&game, &server) {
        Some(url) => launch_with_conflict_check(&weak, &store, Job::Launch(links::link_to_args(&url))),
        None => show_error_now(&weak, links::JOIN_INVALID),
    }
}

/// Copies the UI into the store (unless only launching), then runs the job on a worker thread so
/// the window stays responsive while Roblox starts. Ignored while another job runs.
fn start_job(weak: &slint::Weak<AppWindow>, store: &Arc<settings::Settings>, job: Job) {
    let Some(a) = weak.upgrade() else { return };
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let id = LATEST_JOB.fetch_add(1, Ordering::SeqCst) + 1;
    // Launch alone keeps unsaved edits out of Roblox; pages backed by their own files are read
    // on the UI thread (FramerateCap needs the FPS limit stored first).
    let (user_flags, pages_saved) = if !matches!(job, Job::Launch(_)) {
        prefs::store(&a, store);
        importer::sync_settings_bridge_to_store(&a, store);
        let pages_saved = global_settings::save(&a, store)
            & integrations::save_and_apply(&a, store)
            & mods::save(&a);
        flag_editor::refresh_count(&a, store);
        let flags = flag_editor::pending(&a);
        (flags, pages_saved)
    } else {
        (None, true)
    };
    multi::apply(store);
    bg_fps::apply(store);
    tray::follow_setting(weak, store);
    let (weak, store) = (weak.clone(), store.clone());
    std::thread::spawn(move || {
        let result = run_job(&job, &store, user_flags.as_deref(), pages_saved, &|msg| show_status(&weak, id, msg, false, None));
        BUSY.store(false, Ordering::SeqCst);
        // Successful launches close unless Multi Roblox, tray hold, macros, or live watchdog need the loop.
        if job != Job::Save && result.is_ok() && !store.switch(settings::MULTI_INSTANCE) {
            match store.get_str("afterLaunch", prefs::AFTER_LAUNCH[0].0).as_str() {
                "stay" => {}
                // keep the event loop (tray "Open Muttstrap", running macros, live watchdog/hotkey) alive while Roblox runs
                "close" if tray::is_active() || macro_engine::is_running() || live_flags::needs_background_hold(&store) => {
                    hide_until_roblox_exits(&weak, false)
                }
                "close" => {
                    live_flags::wait_for_pending_launch_apply();
                    let _ = slint::quit_event_loop();
                }
                _ => hide_until_roblox_exits(&weak, true),
            }
        }
        match result {
            Ok(done) => show_status(&weak, id, done, false, Some(DONE_SHOWN_FOR)),
            Err(e) => show_status(&weak, id, &e, true, Some(ERROR_SHOWN_FOR)),
        }
    });
}

/// After a launch: hides the window while Roblox runs. Once Roblox has closed it shows the window again
/// (`come_back`) or quits, unless the user brought the window back from the tray in the meantime.
fn hide_until_roblox_exits(weak: &slint::Weak<AppWindow>, come_back: bool) {
    let _ = weak.upgrade_in_event_loop(|a| {
        let _ = a.hide();
    });
    let weak = weak.clone();
    std::thread::spawn(move || {
        let mut misses = 0;
        // three quiet polls in a row, so a Roblox restart (teleport, rejoin) does not end the app
        while misses < 3 {
            std::thread::sleep(Duration::from_secs(2));
            misses = if win::any_running(&[roblox::PLAYER_EXE]) { 0 } else { misses + 1 };
        }
        let _ = weak.upgrade_in_event_loop(move |a| {
            if a.window().is_visible() {
                return;
            }
            if come_back {
                let _ = a.show();
            } else {
                let _ = slint::quit_event_loop();
            }
        });
    });
}

/// Quiet time after the last settings change before auto-save runs (typing in a box saves once, at the end).
const AUTOSAVE_DELAY: Duration = Duration::from_millis(900);

/// Auto-save: every settings control pokes `AutoSave` (ui/autosave.slint); after a short quiet moment the
/// same Save as the footer button runs, so changes stick without pressing Save.
fn wire_autosave(app: &AppWindow, store: &Arc<settings::Settings>) {
    let timer = std::rc::Rc::new(slint::Timer::default());
    let (weak, store) = (app.as_weak(), store.clone());
    app.global::<AutoSave>().on_poke(move || {
        let (weak, store) = (weak.clone(), store.clone());
        // restarting the timer on every poke = save once the user stops changing things
        timer.start(slint::TimerMode::SingleShot, AUTOSAVE_DELAY, move || run_autosave(&weak, &store));
    });
}

fn run_autosave(weak: &slint::Weak<AppWindow>, store: &Arc<settings::Settings>) {
    if BUSY.load(Ordering::SeqCst) {
        // a launch or save is running: try again shortly so the change is never lost
        let (weak, store) = (weak.clone(), store.clone());
        slint::Timer::single_shot(Duration::from_secs(2), move || run_autosave(&weak, &store));
        return;
    }
    start_job(weak, store, Job::Save);
}

/// Shows an error in the footer right away (UI thread), unless a running job owns the footer.
fn show_error_now(weak: &slint::Weak<AppWindow>, text: &str) {
    if BUSY.load(Ordering::SeqCst) {
        return;
    }
    let id = LATEST_JOB.fetch_add(1, Ordering::SeqCst) + 1;
    show_status(weak, id, text, true, Some(ERROR_SHOWN_FOR));
}

/// Runs on the worker thread. Ok = message for the footer; Err = what went wrong.
/// `pages_saved`: whether the Global and Integrations files were saved (done before, on the UI thread).
fn run_job(
    job: &Job,
    store: &Arc<settings::Settings>,
    user_flags: Option<&str>,
    pages_saved: bool,
    report: &dyn Fn(&str),
) -> Result<&'static str, String> {
    if let Job::Launch(args) = job {
        return roblox::launch(store, args, report);
    }
    report("Saving");
    let saved = save_all(store, user_flags) && pages_saved;
    if *job == Job::Save {
        return if saved { Ok("Saved") } else { Err("Could not save settings".into()) };
    }
    // Save and Launch still launches when saving fails, as in Masterstrap, but says so at the end.
    let done = roblox::launch(store, &[], report)?;
    if saved {
        Ok(done)
    } else {
        Err(format!("{done}, but settings could not be saved"))
    }
}

fn sync_existing_flags_to_profile(app_dir: &std::path::Path, active_id: &str) -> std::io::Result<()> {
    let global_path = app_dir.join("fastflags.json");
    let Ok(raw) = std::fs::read_to_string(&global_path) else {
        return Ok(());
    };
    let trimmed = raw.trim();
    let norm = if trimmed.is_empty() { "{}" } else { trimmed };
    let Some(prof_path) = version_profiles::profile_flags_path(app_dir, active_id) else {
        return Ok(());
    };
    let prof_norm = std::fs::read_to_string(&prof_path)
        .ok()
        .map(|s| s.trim().to_owned());
    if prof_norm.as_deref() != Some(norm) {
        version_profiles::save_profile_flags(app_dir, active_id, norm)?;
    }
    Ok(())
}

/// Writes settings.json, the editor's fastflags.json (when edited), ClientAppSettings.json,
/// and re-points the protocol handler (it reads the just-saved "Launch via Muttstrap" toggle).
/// False when settings or flags could not be written.
fn save_all(store: &settings::Settings, user_flags: Option<&str>) -> bool {
    let mut ok = store.save();
    if !ok {
        eprintln!("settings.json could not be written: {}", settings::Settings::default_path().display());
    }
    links::register_handler(store);
    studio::sync_protocol_handler(store);
    shortcuts::sync(store);
    prefs::sync_windows_startup(store);
    http::sync_from_settings(store);
    let app_dir = settings::app_dir();
    let active_id = version_profiles::ProfilesState::load(&version_profiles::state_path(&app_dir)).active_profile_id;
    version_profiles::migrate_global_flags_if_needed(&app_dir, &active_id);
    // before apply_flags, which reads this file back
    if let Some(json) = user_flags {
        if let Err(e) = flag_editor::save(json) {
            eprintln!("fastflags.json could not be written: {e}");
            ok = false;
        }
        if let Err(e) = version_profiles::save_profile_flags(&app_dir, &active_id, json) {
            eprintln!("profile fastflags could not be written: {e}");
            ok = false;
        }
    } else if let Err(e) = sync_existing_flags_to_profile(&app_dir, &active_id) {
        eprintln!("profile fastflags sync failed: {e}");
        ok = false;
    }
    let player = roblox::find_player();
    let apply_res = if active_id.eq_ignore_ascii_case(version_profiles::LIVE_BUILTIN_PROFILE_ID)
        && version_profiles::profile_flags_path(&app_dir, &active_id).is_none_or(|p| !p.is_file())
    {
        prefs::apply_flags(store, player.as_deref())
    } else {
        roblox::apply_profile_flags(store, &app_dir, &active_id, player.as_deref())
    };
    if let Err(e) = apply_res {
        eprintln!("ClientAppSettings.json could not be written: {e}");
        ok = false;
    }
    if let Err(e) = prefs::apply_gpu(store, player.as_deref()) {
        eprintln!("GPU profile sync failed: {e}");
    }
    ffm_bridge::publish_heartbeat(store, true);
    ok
}

/// Shows job `id`'s `text` in the footer (from any thread), unless a newer job has started.
/// With `reset_after`, goes back to "Ready" later, again only if no newer job has started.
fn show_status(weak: &slint::Weak<AppWindow>, id: u64, text: &str, error: bool, reset_after: Option<Duration>) {
    let is_latest = move || LATEST_JOB.load(Ordering::SeqCst) == id;
    let text = slint::SharedString::from(text);
    let _ = weak.upgrade_in_event_loop(move |a| {
        if !is_latest() {
            return;
        }
        a.set_status(text);
        a.set_status_error(error);
        let Some(delay) = reset_after else { return };
        let w = a.as_weak();
        slint::Timer::single_shot(delay, move || {
            if let Some(a) = w.upgrade().filter(|_| is_latest()) {
                a.set_status("Ready".into());
                a.set_status_error(false);
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_open_versions_manager_opens_versions_dialog() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        version_profiles::wire(&app);
        wire_versions_dialog_opener(&app);

        let vm = app.global::<VersionsManager>();
        assert!(!vm.get_open());
        app.global::<SettingsBridge>().invoke_open_versions_manager();
        assert!(vm.get_open(), "SettingsBridge.open_versions_manager must open VersionsDialog");
        vm.invoke_close();
        assert!(!vm.get_open());
    }

    #[test]
    fn software_fallback_decision_checks_gl_errors_and_env() {
        assert!(should_retry_software_renderer(
            true,
            "Failed to create OpenGL / WGL context"
        ));
        assert!(should_retry_software_renderer(true, "FemtoVG renderer init failed"));
        assert!(!should_retry_software_renderer(false, "OpenGL context failed"));
        assert!(!should_retry_software_renderer(true, "unrelated permissions failure"));
    }

    #[test]
    fn sync_existing_flags_to_profile_syncs_empty_object() {
        let dir = std::env::temp_dir().join(format!(
            "muttstrap-main-sync-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("fastflags.json"), "{}\n").unwrap();
        let prof_path = version_profiles::profile_flags_path(&dir, "live").unwrap();
        std::fs::create_dir_all(prof_path.parent().unwrap()).unwrap();
        std::fs::write(&prof_path, "{\"FFlagOld\":\"True\"}").unwrap();

        sync_existing_flags_to_profile(&dir, "live").unwrap();
        assert_eq!(std::fs::read_to_string(&prof_path).unwrap(), "{}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
