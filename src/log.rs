//! Runtime log: the last lines in memory for the Console page, and every line appended to
//! `%TEMP%\Muttstrap_runtime.log` as `HH:mm:ss [Category] message` (as Masterstrap's runtime log).
//! Every line is scrubbed via `crate::scrubber::scrub` before storage or display.
use crate::crash_analyzer::{self, Fault};
use crate::health_check::{self, CheckStatus};
use crate::settings::{self, Settings};
use crate::{
    fastflags, flag_editor, links, live_flags, playtime, prefs, roblox, scrubber, version_profiles,
    win, AppWindow, ConsoleBridge, FlagEditor, LogLine,
};
use serde_json::Value;
use slint::{Color, ComponentHandle, Model};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Category for install and launch lines.
pub const LAUNCH: &str = "Launch";
pub const FULL_LOG_KEY: &str = "activityLogFullModeEnabled";

/// How many lines the Console keeps; older ones drop off the top (the file keeps everything).
const RING_SIZE: usize = 500;
/// How often the Console page checks for new lines.
const REFRESH_EVERY: Duration = Duration::from_millis(300);

static RING: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
static UTC_RING: Mutex<VecDeque<(i64, String)>> = Mutex::new(VecDeque::new());
/// Bumped on every change, so the Console rebuilds its list only when something happened.
static VERSION: AtomicU64 = AtomicU64::new(0);
static FULL_LOG: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
thread_local! {
    static THREAD_LOG_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub fn thread_log_count() -> usize {
    THREAD_LOG_COUNT.with(std::cell::Cell::get)
}

/// Logs one line from any thread. Sensitive paths, usernames (>= 3 chars), tickets, and cookies are scrubbed.
pub fn line(category: &str, message: &str) {
    #[cfg(test)]
    THREAD_LOG_COUNT.with(|c| c.set(c.get() + 1));
    let scrubbed = scrubber::scrub(message);
    let (h, m, s) = win::local_hms();
    let text = format_line(h, m, s, category, &scrubbed);
    let file = std::fs::OpenOptions::new().create(true).append(true).open(log_path());
    // shortcut: an append, not settings::write_atomic, since a log only ever grows; a torn last line is harmless
    if let Err(e) = file.and_then(|mut f| writeln!(f, "{text}")) {
        eprintln!("runtime log not written: {e}");
    }
    push(&mut RING.lock().unwrap(), text);

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let utc_text = format!("{} [{category}] {scrubbed}", format_iso_utc(now_ms / 1000));
    push_utc(&mut UTC_RING.lock().unwrap(), (now_ms, utc_text));

    VERSION.fetch_add(1, Ordering::SeqCst);
}

pub fn utc_snapshot() -> Vec<(i64, String)> {
    UTC_RING.lock().unwrap().iter().cloned().collect()
}

pub fn log_path() -> std::path::PathBuf {
    std::env::temp_dir().join("Muttstrap_runtime.log")
}

fn format_line(h: u16, m: u16, s: u16, category: &str, message: &str) -> String {
    format!("{h:02}:{m:02}:{s:02} [{category}] {message}")
}

fn format_iso_utc(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// Inverse of Howard Hinnant's `days_from_civil` (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

fn push(ring: &mut VecDeque<String>, text: String) {
    if ring.len() >= RING_SIZE {
        ring.pop_front();
    }
    ring.push_back(text);
}

fn push_utc(ring: &mut VecDeque<(i64, String)>, entry: (i64, String)) {
    if ring.len() >= RING_SIZE {
        ring.pop_front();
    }
    ring.push_back(entry);
}

/// Splits a line into the Console's bold prefix (`HH:mm:ss [Category]`) and its message.
fn split_line(text: &str) -> (&str, &str) {
    match text.find("] ") {
        Some(i) => (&text[..=i], &text[i + 2..]),
        None => (text, ""),
    }
}

fn tint_for(text: &str) -> Color {
    let lower = text.to_ascii_lowercase();
    if lower.contains("failed")
        || lower.contains("error")
        || lower.contains("[fail]")
        || lower.contains("fault: ours")
        || lower.contains("refusing")
    {
        Color::from_rgb_u8(0xff, 0x6b, 0x6b)
    } else if lower.contains("warn") || lower.contains("could not") || lower.contains("skipped") {
        Color::from_rgb_u8(0xf5, 0x9e, 0x0b)
    } else if lower.contains("applied ")
        || lower.contains("restored clean")
        || lower.contains("roblox opened")
        || lower.contains("imported from")
        || lower.contains("summary:")
        || lower.contains("[ ok ]")
    {
        Color::from_rgb_u8(0x22, 0xc5, 0x5e)
    } else {
        Color::default()
    }
}

fn visible_in_mode(line: &str, full_log: bool) -> bool {
    if full_log {
        return true;
    }
    // Compact mode hides verbose per-file/per-probe lines unless they warn/fail
    let lower = line.to_ascii_lowercase();
    if lower.contains("error") || lower.contains("failed") || lower.contains("warn") || lower.contains("[fail]") {
        return true;
    }
    !(lower.contains("[privacymode] truncated")
        || (lower.contains("[cleanup]") && lower.contains("cleaned "))
        || (lower.contains("[healthcheck]") && lower.contains("[ ok ]")))
}

fn format_flag_count(n: usize) -> String {
    if n == 1 {
        "1 Flag".into()
    } else {
        format!("{n} Flags")
    }
}

fn restore_config_targets(targets: &[std::path::PathBuf]) -> Result<usize, String> {
    fastflags::write_targets(targets, b"{}")
}

/// Updates the 4 Console status tiles (`JSON File`, `Count`, `Config & Mod Sync`, `Applied Flags`).
pub fn refresh_console_stats(app: &AppWindow, store: &Settings) {
    let c = app.global::<ConsoleBridge>();
    let ff_path = fastflags::user_flags_path();
    let user_text = std::fs::read_to_string(&ff_path).unwrap_or_default();
    let user_count = flag_editor::parse_import(&user_text).map_or(0, |l| l.len());
    let json_label = if ff_path.is_file() {
        "fastflags.json"
    } else {
        "fastflags.json (new)"
    };
    c.set_json_file(json_label.into());
    c.set_flag_count_label(format_flag_count(user_count).into());

    let effective = fastflags::compute(store, &user_text);
    let on_disk_count = fastflags::targets(roblox::find_player().as_deref())
        .into_iter()
        .find_map(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| flag_editor::parse_import(&s).ok())
        .map_or(effective.len(), |l| l.len());
    c.set_applied_count_label(format_flag_count(on_disk_count).into());
    let mut live_status = live_flags::status_summary();
    if let Some(ffm_note) = crate::ffm_bridge::console_banner_note(store) {
        live_status = format!("{ffm_note} | {live_status}");
    }
    c.set_live_engine_status(live_status.into());
    let (hist_rows, total_pt) = playtime::ui_snapshot();
    c.set_history(slint::ModelRc::new(slint::VecModel::from(hist_rows)));
    c.set_total_playtime(total_pt.into());
}

/// Evaluates whether a log line matches the current `full_log` mode, category filter pill, and search text.
pub fn filter_log_line(line: &str, full_log: bool, category: &str, query: &str) -> bool {
    let cat = category.trim();
    let lower = line.to_ascii_lowercase();
    let is_error_like = lower.contains("error")
        || lower.contains("failed")
        || lower.contains("warn")
        || lower.contains("[fail]")
        || lower.contains("fault")
        || lower.contains("refusing");

    if !cat.eq_ignore_ascii_case("errors") && !visible_in_mode(line, full_log) {
        return false;
    }

    let cat_ok = if cat.is_empty() || cat.eq_ignore_ascii_case("all") {
        true
    } else if cat.eq_ignore_ascii_case("errors") {
        is_error_like
    } else if cat.eq_ignore_ascii_case("ffm") {
        lower.contains("[ffm") || lower.contains("ffm")
    } else {
        lower.contains(&format!("[{}]", cat.to_ascii_lowercase()))
    };
    if !cat_ok {
        return false;
    }

    let q = query.trim().to_ascii_lowercase();
    q.is_empty() || lower.contains(&q)
}

fn build_rows(full_log: bool, category: &str, query: &str) -> Vec<LogLine> {
    RING.lock()
        .unwrap()
        .iter()
        .filter(|l| filter_log_line(l, full_log, category, query))
        .map(|l| {
            let (prefix, message) = split_line(l);
            LogLine {
                prefix: prefix.into(),
                message: message.into(),
                tint: tint_for(l),
            }
        })
        .collect()
}

fn filtered_plain_text(full_log: bool, category: &str, query: &str) -> String {
    RING.lock()
        .unwrap()
        .iter()
        .filter(|l| filter_log_line(l, full_log, category, query))
        .cloned()
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// Refreshes the live Attached Roblox Process monitor strip (PID, build hash, RAM MB, channel, FFM state).
pub fn refresh_process_monitor(app: &AppWindow, store: &Settings) {
    let c = app.global::<ConsoleBridge>();
    let app_dir = settings::app_dir();
    let st = version_profiles::ProfilesState::load(&version_profiles::state_path(&app_dir));
    let channel = st
        .find_profile(&st.active_profile_id)
        .map_or("LIVE", |p| p.channel.as_str());
    let ffm_tag = if cfg!(test) {
        String::new()
    } else {
        crate::ffm_bridge::console_banner_note(store)
            .map(|n| format!(" • {n}"))
            .unwrap_or_default()
    };

    if cfg!(test) {
        c.set_roblox_running(false);
        c.set_roblox_proc_summary(format!("Roblox not running • Channel: {channel}").into());
        return;
    }

    let pids = win::pids_named(&[roblox::PLAYER_EXE]);
    if let Some(&pid) = pids.first() {
        let build = win::mem::extract_build_version_from_pid(pid)
            .unwrap_or_else(|| "unknown build".into());
        let ram = win::process_working_set_mb(pid)
            .map(|mb| format!(" • {mb} MB"))
            .unwrap_or_default();
        let multi = if pids.len() > 1 {
            format!(" (+{} more)", pids.len() - 1)
        } else {
            String::new()
        };
        c.set_roblox_running(true);
        c.set_roblox_proc_summary(
            format!("Running (PID {pid}{multi}) • {build}{ram} • Channel: {channel}{ffm_tag}").into(),
        );
    } else {
        c.set_roblox_running(false);
        c.set_roblox_proc_summary(format!("Roblox not running • Channel: {channel}{ffm_tag}").into());
    }
}

/// Feeds the Console page live and wires Clear, Full Log, APPLY / SYNC, RESTORE,
/// HEALTH CHECK, and CRASH ANALYZER.
pub fn wire(app: &AppWindow, store: &Arc<Settings>) {
    let full = store.get_bool(FULL_LOG_KEY, false);
    FULL_LOG.store(full, Ordering::SeqCst);

    let c = app.global::<ConsoleBridge>();
    c.set_full_log(full);
    c.set_sync_status("Ready".into());
    refresh_console_stats(app, store);
    refresh_process_monitor(app, store);

    app.on_console_clear(|| {
        RING.lock().unwrap().clear();
        VERSION.fetch_add(1, Ordering::SeqCst);
    });

    {
        let weak = app.as_weak();
        c.on_log_filter_changed(move || {
            let Some(app) = weak.upgrade() else { return };
            let cb = app.global::<ConsoleBridge>();
            let full = FULL_LOG.load(Ordering::SeqCst);
            let rows = build_rows(full, &cb.get_log_category(), &cb.get_log_search());
            app.set_console_log(slint::ModelRc::new(slint::VecModel::from(rows)));
        });
    }

    {
        let weak = app.as_weak();
        c.on_copy_log(move || {
            let Some(app) = weak.upgrade() else { return };
            let cb = app.global::<ConsoleBridge>();
            let full = FULL_LOG.load(Ordering::SeqCst);
            let text = filtered_plain_text(full, &cb.get_log_category(), &cb.get_log_search());
            if !text.is_empty() && win::tray::copy_clipboard_text(&text) {
                cb.set_sync_status("Log Copied".into());
            }
        });
    }

    {
        c.on_open_log_file(|| {
            let path = log_path();
            let _ = std::process::Command::new("explorer").arg(&path).spawn();
        });
    }

    {
        let weak = app.as_weak();
        let store = store.clone();
        c.on_kill_roblox(move || {
            win::close_processes(&[roblox::PLAYER_EXE], true);
            line("Console", "Sent force-close to RobloxPlayerBeta.exe.");
            if let Some(app) = weak.upgrade() {
                refresh_process_monitor(&app, &store);
            }
        });
    }

    {
        let store = store.clone();
        c.on_full_log_toggled(move |on| {
            FULL_LOG.store(on, Ordering::SeqCst);
            store.set(FULL_LOG_KEY, Value::Bool(on));
            store.save();
            VERSION.fetch_add(1, Ordering::SeqCst);
        });
    }

    {
        let weak = app.as_weak();
        let store = store.clone();
        c.on_apply_sync(move || {
            let Some(app) = weak.upgrade() else { return };
            let c = app.global::<ConsoleBridge>();
            prefs::store(&app, &store);
            let app_dir = settings::app_dir();
            let active_id = version_profiles::ProfilesState::load(&version_profiles::state_path(&app_dir))
                .active_profile_id;
            if let Some(json) = flag_editor::pending(&app) {
                if let Err(e) = flag_editor::save(&json) {
                    line("Sync", &format!("Failed writing fastflags.json: {e}"));
                    c.set_sync_status("Error".into());
                    return;
                }
                let _ = version_profiles::save_profile_flags(&app_dir, &active_id, &json);
                app.global::<FlagEditor>().set_dirty(false);
            }
            let _ = store.save();
            let exe = roblox::find_player();
            match roblox::apply_profile_flags(&store, &app_dir, &active_id, exe.as_deref()) {
                Ok(target_count) => {
                    let user_json = version_profiles::load_profile_flags(&app_dir, &active_id);
                    let computed = fastflags::compute(&store, &user_json);
                    let applied = computed.len();
                    let ffm_st = crate::ffm_bridge::status(&store);
                    let yielded_json = target_count == 0
                        && crate::ffm_bridge::should_skip_startup_json(&store, &ffm_st);
                    c.set_sync_status(if yielded_json { "Yielded to FFM" } else { "Synced" }.into());
                    c.set_applied_count_label(format_flag_count(if yielded_json { 0 } else { applied }).into());
                    flag_editor::refresh_count(&app, &store);
                    refresh_console_stats(&app, &store);
                    if yielded_json {
                        line(
                            "Sync",
                            "Skipped ClientAppSettings.json write (FFM scheduled_apply_delay active).",
                        );
                    } else {
                        line(
                            "Sync",
                            &format!(
                                "Applied {applied} FastFlag(s) (profile '{active_id}') to {target_count} ClientAppSettings.json target(s)."
                            ),
                        );
                    }
                    if live_flags::is_enabled(&store) {
                        let store_bg = store.clone();
                        let weak_bg = weak.clone();
                        std::thread::spawn(move || {
                            let rep = live_flags::apply_live_to_running(&store_bg, &computed);
                            let _ = weak_bg.upgrade_in_event_loop(move |a| {
                                let cb = a.global::<ConsoleBridge>();
                                cb.set_live_engine_status(live_flags::status_summary().into());
                                if rep.applied > 0 {
                                    cb.set_sync_status(format!("Synced + {} Live", rep.applied).into());
                                }
                            });
                        });
                    }
                }
                Err(e) => {
                    c.set_sync_status("Error".into());
                    line("Sync", &format!("Apply/Sync failed: {e}"));
                }
            }
        });
    }

    {
        let weak = app.as_weak();
        let store = store.clone();
        c.on_discover_offsets(move || {
            let Some(app) = weak.upgrade() else { return };
            let c = app.global::<ConsoleBridge>();
            if c.get_busy() {
                return;
            }
            c.set_busy(true);
            c.set_live_engine_status("Checking Roblox & starting Self-Dumper…".into());
            let weak_bg = weak.clone();
            let store_bg = store.clone();
            std::thread::spawn(move || {
                let weak_prog = weak_bg.clone();
                let res = live_flags::discover_live_with_store(&store_bg, &|msg| {
                    let m = msg.to_owned();
                    let _ = weak_prog.upgrade_in_event_loop(move |a| {
                        a.global::<ConsoleBridge>().set_live_engine_status(m.clone().into());
                        a.global::<FlagEditor>().set_inspector_status(m.clone().into());
                        a.set_status(m.into());
                    });
                });
                let _ = weak_bg.upgrade_in_event_loop(move |a| {
                    let cb = a.global::<ConsoleBridge>();
                    cb.set_busy(false);
                    a.set_status("Ready".into());
                    match res {
                        Ok(msg) => {
                            line("LiveFlags", &msg);
                            cb.set_sync_status("Offsets Ready".into());
                        }
                        Err(e) => {
                            line("LiveFlags", &format!("Self-Dumper failed: {e}"));
                            cb.set_sync_status("Discovery Warn".into());
                        }
                    }
                    cb.set_live_engine_status(live_flags::status_summary().into());
                    if let Some(s) = crate::known_flags::snapshot() {
                        a.global::<FlagEditor>().set_inspector_status(s.format_loaded_status().into());
                    }
                    flag_editor::refresh_rows(&a, &store_bg);
                });
            });
        });
    }

    {
        let weak = app.as_weak();
        c.on_export_offsets(move |fmt| {
            let Some(app) = weak.upgrade() else { return };
            let cb = app.global::<ConsoleBridge>();
            match live_flags::export_active_offsets(&fmt) {
                Ok(path) => {
                    cb.set_sync_status("Offsets Exported".into());
                    cb.set_report_title("Exported Live Offsets".into());
                    cb.set_report_text(format!("Saved offset dump to:\n{}", path.display()).into());
                    cb.set_report_open(true);
                }
                Err(e) => {
                    line("LiveFlags", &format!("Offset export failed: {e}"));
                    cb.set_sync_status("Export Warn".into());
                }
            }
        });
    }

    {
        let weak = app.as_weak();
        let store_rev = store.clone();
        c.on_revert_live_defaults(move || {
            let Some(app) = weak.upgrade() else { return };
            let c = app.global::<ConsoleBridge>();
            if c.get_busy() {
                return;
            }
            c.set_busy(true);
            let weak_bg = weak.clone();
            let store_bg = store_rev.clone();
            std::thread::spawn(move || {
                let res = live_flags::revert_live_defaults(&store_bg);
                let _ = weak_bg.upgrade_in_event_loop(move |a| {
                    let cb = a.global::<ConsoleBridge>();
                    cb.set_busy(false);
                    match res {
                        Ok(n) => cb.set_sync_status(format!("Reverted {n}").into()),
                        Err(e) => {
                            line("LiveFlags", &format!("Revert failed: {e}"));
                            cb.set_sync_status("Revert Warn".into());
                        }
                    }
                    cb.set_live_engine_status(live_flags::status_summary().into());
                });
            });
        });
    }

    {
        c.on_copy_history_job(move |job_id| {
            let j = job_id.to_string();
            if !j.is_empty() && win::tray::copy_clipboard_text(&j) {
                line("History", "Copied JobId to clipboard.");
            }
        });
    }

    {
        let store = store.clone();
        c.on_rejoin_history(move |place_id, job_id| {
            let p = place_id.trim().to_owned();
            let j = job_id.trim().to_owned();
            if let Some(url) = links::join_game_url(&p, &j) {
                let store_c = store.clone();
                std::thread::spawn(move || {
                    let args = links::link_to_args(&url);
                    let _ = roblox::launch(&store_c, &args, &|_| {});
                });
            }
        });
    }

    {
        let weak = app.as_weak();
        let store = store.clone();
        c.on_clear_history(move || {
            playtime::clear();
            if let Some(a) = weak.upgrade() {
                refresh_console_stats(&a, &store);
            }
        });
    }

    {
        let weak = app.as_weak();
        let store = store.clone();
        c.on_restore_config(move || {
            let Some(app) = weak.upgrade() else { return };
            let c = app.global::<ConsoleBridge>();
            let targets = fastflags::targets(roblox::find_player().as_deref());
            match restore_config_targets(&targets) {
                Ok(n) => {
                    c.set_sync_status("Restored".into());
                    c.set_applied_count_label("0 Flags".into());
                    refresh_console_stats(&app, &store);
                    c.set_applied_count_label("0 Flags".into());
                    line(
                        "Sync",
                        &format!("Restored clean ClientAppSettings.json across {n} target(s)."),
                    );
                }
                Err(e) => {
                    c.set_sync_status("Error".into());
                    line("Sync", &format!("Restore failed: {e}"));
                }
            }
        });
    }

    {
        let weak = app.as_weak();
        let store = store.clone();
        c.on_run_health_check(move || {
            let Some(app) = weak.upgrade() else { return };
            let c = app.global::<ConsoleBridge>();
            if c.get_busy() {
                return;
            }
            c.set_busy(true);
            c.set_sync_status("Checking...".into());
            let weak_bg = weak.clone();
            let store_bg = store.clone();
            std::thread::spawn(move || {
                let results = health_check::run_all(&store_bg);
                let ok = results.iter().filter(|r| r.status == CheckStatus::Ok).count();
                let warn = results.iter().filter(|r| r.status == CheckStatus::Warn).count();
                let fail = results.iter().filter(|r| r.status == CheckStatus::Fail).count();
                for r in &results {
                    let tag = match r.status {
                        CheckStatus::Ok => "OK",
                        CheckStatus::Warn => "WARN",
                        CheckStatus::Fail => "FAIL",
                    };
                    line("HealthCheck", &format!("[ {tag} ] {}: {}", r.name, r.detail));
                }
                line(
                    "HealthCheck",
                    &format!("Summary: {ok} OK, {warn} warn, {fail} fail."),
                );
                let rendered = health_check::render(&results);
                let status_label = if fail > 0 {
                    format!("{fail} Issue(s)")
                } else if warn > 0 {
                    format!("{warn} Warn")
                } else {
                    "Healthy".into()
                };
                let _ = weak_bg.upgrade_in_event_loop(move |app| {
                    let c = app.global::<ConsoleBridge>();
                    c.set_busy(false);
                    c.set_sync_status(status_label.into());
                    c.set_report_title("Health Check Report".into());
                    c.set_report_text(rendered.into());
                    c.set_report_open(true);
                });
            });
        });
    }

    {
        let weak = app.as_weak();
        c.on_run_crash_analyzer(move || {
            let Some(app) = weak.upgrade() else { return };
            let c = app.global::<ConsoleBridge>();
            if c.get_busy() {
                return;
            }
            c.set_busy(true);
            c.set_sync_status("Analyzing...".into());
            let weak_bg = weak.clone();
            std::thread::spawn(move || {
                let verdict = crash_analyzer::analyze_default();
                let report_text = match verdict.fault {
                    Fault::Ours => format!(
                        "Fault: Muttstrap ({}){}\n\n{}",
                        verdict.rule_id,
                        if verdict.certain { "" } else { " (possible)" },
                        verdict.message
                    ),
                    Fault::Theirs => format!(
                        "Fault: External / Roblox ({})\n\n{}",
                        verdict.rule_id, verdict.message
                    ),
                    Fault::Unknown => {
                        "Verdict: Unknown (none)\n\nNo known crash signature was detected in recent Muttstrap or Roblox logs.".into()
                    }
                };
                let status_label = match verdict.fault {
                    Fault::Ours => "Fault: Ours",
                    Fault::Theirs => "Fault: External",
                    Fault::Unknown => "No Fault Found",
                };
                let _ = weak_bg.upgrade_in_event_loop(move |app| {
                    let c = app.global::<ConsoleBridge>();
                    c.set_busy(false);
                    c.set_sync_status(status_label.into());
                    c.set_report_title("Crash Analyzer Verdict".into());
                    c.set_report_text(report_text.into());
                    c.set_report_open(true);
                });
            });
        });
    }

    let weak = app.as_weak();
    let store_timer = store.clone();
    let mut shown = u64::MAX;
    let mut last_editor_len = usize::MAX;
    let mut proc_tick = 0u32;
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, REFRESH_EVERY, move || {
        let now = VERSION.load(Ordering::SeqCst);
        let Some(app) = weak.upgrade() else { return };
        let ed_len = app.global::<FlagEditor>().get_all().row_count();
        proc_tick = proc_tick.wrapping_add(1);
        if now != shown {
            shown = now;
            let cb = app.global::<ConsoleBridge>();
            let full = FULL_LOG.load(Ordering::SeqCst);
            let rows = build_rows(full, &cb.get_log_category(), &cb.get_log_search());
            app.set_console_log(slint::ModelRc::new(slint::VecModel::from(rows)));
            refresh_console_stats(&app, &store_timer);
        } else if ed_len != last_editor_len {
            last_editor_len = ed_len;
            refresh_console_stats(&app, &store_timer);
        }
        if proc_tick.is_multiple_of(5) {
            refresh_process_monitor(&app, &store_timer);
        }
    });
    CONSOLE_TIMER.with(|t| *t.borrow_mut() = Some(timer));
}

thread_local! {
    // keeps the Console refresh timer alive for the app's lifetime (dropping a Timer stops it)
    static CONSOLE_TIMER: std::cell::RefCell<Option<slint::Timer>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_format_matches_runtime_log() {
        assert_eq!(format_line(7, 5, 9, LAUNCH, "Starting Roblox..."), "07:05:09 [Launch] Starting Roblox...");
        assert_eq!(split_line("07:05:09 [Launch] Roblox opened"), ("07:05:09 [Launch]", "Roblox opened"));
        assert_eq!(split_line("no prefix"), ("no prefix", ""));
    }

    #[test]
    fn ring_keeps_only_the_newest_lines() {
        let mut ring = VecDeque::new();
        for i in 0..RING_SIZE + 3 {
            push(&mut ring, i.to_string());
        }
        assert_eq!(ring.len(), RING_SIZE);
        assert_eq!(ring.front().map(String::as_str), Some("3"));
        assert_eq!(ring.back(), Some(&(RING_SIZE + 2).to_string()));
    }

    #[test]
    fn log_line_scrubs_secrets_and_console_buttons_work() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let dir = std::env::temp_dir().join(format!("muttstrap-console-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Settings::open(dir.join("settings.json")));

        line("Launch", "gameinfo:superSecretTicket123");
        let last = RING.lock().unwrap().back().cloned().unwrap();
        assert!(!last.contains("superSecretTicket123"), "{last}");
        assert!(last.contains("gameinfo:<redacted>"), "{last}");

        wire(&app, &store);
        let c = app.global::<ConsoleBridge>();
        c.invoke_full_log_toggled(true);
        assert!(store.get_bool(FULL_LOG_KEY, false));
        let fake_cas = dir.join("ClientAppSettings.json");
        std::fs::write(&fake_cas, br#"{"FFlagOld":"True"}"#).unwrap();
        assert_eq!(restore_config_targets(std::slice::from_ref(&fake_cas)).unwrap(), 1);
        assert_eq!(std::fs::read_to_string(&fake_cas).unwrap(), "{}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_category_and_search_filtering_matches_expected_lines() {
        let launch = "12:00:01 [Launch] Starting RobloxPlayerBeta.exe";
        let ffm = "12:00:02 [FFM] Imported 12 flags from FFM";
        let err = "12:00:03 [Sync] Apply failed: access denied";
        let live = "12:00:04 [LiveFlags] Applied 8 live offsets";

        assert!(filter_log_line(launch, false, "All", ""));
        assert!(filter_log_line(launch, false, "Launch", "roblox"));
        assert!(!filter_log_line(launch, false, "Sync", ""));
        assert!(filter_log_line(ffm, false, "FFM", "imported"));
        assert!(filter_log_line(live, false, "LiveFlags", "8 live"));
        assert!(filter_log_line(err, false, "Errors", "denied"));
        assert!(!filter_log_line(launch, false, "Errors", ""));
    }
}
