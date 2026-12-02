//! Layer 2 Live FastFlag Engine (FFM + Masterstrap hybrid).
//!
//! Wires `liveFastFlagInjectionEnabled` (100% free, zero paywalls) to apply extra / non-JSON FastFlags
//! directly into a running `RobloxPlayerBeta.exe` process memory behind a strict PID-build alignment
//! guard (`running_pid_build == offsets.target_build`). On mismatch or missing offsets, falls back
//! safely to Layer 1 JSON-only without risking corrupted memory writes.
use crate::fastflags::Flags;
use crate::offset_discovery::{self, FlagValueType};
use crate::offset_loader::{self, LoadedOffsets};
use crate::settings::Settings;
use crate::win::mem::{self, ProcessHandle};
use crate::{flag_defaults, log, roblox, win};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LOG_CAT: &str = "LiveFlags";
const SSO_MAX_BYTES: usize = 15;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Serializes all live discovery, memory apply, and revert operations.
static LIVE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
/// In-memory loaded offset table (local live discovery or verified remote `FFlags.hpp`).
static ACTIVE_OFFSETS: OnceLock<Mutex<Option<LoadedOffsets>>> = OnceLock::new();
/// Cached lowercase set of known live flag names (bare + full) for FastFlag Editor 3-tier badges.
static KNOWN_LIVE_NAMES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
/// Pending post-launch discovery/apply thread handle so headless / quick-close waits cleanly before exit.
static PENDING_LAUNCH_APPLY: OnceLock<Mutex<Option<JoinHandle<()>>>> = OnceLock::new();

fn live_lock() -> &'static Mutex<()> {
    LIVE_LOCK.get_or_init(|| Mutex::new(()))
}

fn active_offsets() -> &'static Mutex<Option<LoadedOffsets>> {
    ACTIVE_OFFSETS.get_or_init(|| Mutex::new(None))
}

fn known_live_names() -> &'static Mutex<HashSet<String>> {
    KNOWN_LIVE_NAMES.get_or_init(|| Mutex::new(HashSet::new()))
}

fn pending_launch_apply() -> &'static Mutex<Option<JoinHandle<()>>> {
    PENDING_LAUNCH_APPLY.get_or_init(|| Mutex::new(None))
}

/// True when Layer 2 live in-memory FastFlag injection is enabled in Settings (standalone or alongside FFM).
pub fn is_enabled(store: &Settings) -> bool {
    store.switch(crate::settings::LIVE_FAST_FLAGS)
}

/// Case-insensitive offset lookup (accepts `FFlagFoo`, whitespace-padded, or bare `Foo`).
pub fn find_flag_info<'a>(
    flags: &'a HashMap<String, offset_discovery::DiscoveredFlag>,
    raw_name: &str,
) -> Option<&'a offset_discovery::DiscoveredFlag> {
    let clean = crate::fastflags::clean_flag_name(raw_name);
    if let Some(exact) = flags.get(&clean) {
        return Some(exact);
    }
    let raw_trim = raw_name.trim();
    flags.iter().find_map(|(k, v)| {
        (k.eq_ignore_ascii_case(&clean) || v.full_name.eq_ignore_ascii_case(raw_trim)).then_some(v)
    })
}

fn prioritized_player_pids() -> Vec<u32> {
    let mut pids = win::pids_named(&[roblox::PLAYER_EXE]);
    if let Some(last) = roblox::last_launched_pid() {
        if let Some(pos) = pids.iter().position(|&p| p == last) {
            if pos > 0 {
                pids.swap(0, pos);
            }
        }
    }
    pids
}

fn fill_inferred_flag_types(flags: &mut HashMap<String, offset_discovery::DiscoveredFlag>) {
    for info in flags.values_mut() {
        if info.flag_type == FlagValueType::Unknown {
            info.flag_type = FlagValueType::from_name(&info.full_name);
        }
    }
}

fn index_known_names(loaded: &LoadedOffsets) {
    let mut set = HashSet::with_capacity(loaded.flags.len() * 2);
    for (clean, info) in &loaded.flags {
        set.insert(clean.to_ascii_uppercase());
        set.insert(info.full_name.to_ascii_uppercase());
    }
    *known_live_names().lock().unwrap_or_else(|p| p.into_inner()) = set;
}

/// Replaces the active in-memory offset table and known-live index (e.g. after a flag API refresh).
pub fn set_active_offsets(loaded: LoadedOffsets) {
    index_known_names(&loaded);
    *active_offsets().lock().unwrap_or_else(|p| p.into_inner()) = Some(loaded);
}

/// Initializes offset metadata from disk cache (or FFM's read-only cache) so FastFlag Editor shows
/// `Live Memory` badges immediately on cold start without touching the network.
pub fn init_from_disk_cache() {
    if active_offsets().lock().unwrap_or_else(|p| p.into_inner()).is_some() {
        return;
    }
    let loaded = offset_loader::load_cache_file(&offset_loader::cache_path()).or_else(|| {
        crate::ffm_bridge::ffm_dir().and_then(|d| offset_loader::load_latest_from_ffm_cache(&d))
    });
    if let Some(cached) = loaded {
        index_known_names(&cached);
        *active_offsets().lock().unwrap_or_else(|p| p.into_inner()) = Some(cached);
    }
}

/// True when `flag_name` (prefixed or bare) exists in the loaded Layer 2 live offset catalog.
pub fn has_live_offset(flag_name: &str) -> bool {
    let set = known_live_names().lock().unwrap_or_else(|p| p.into_inner());
    if set.is_empty() {
        return false;
    }
    let upper = flag_name.trim().to_ascii_uppercase();
    if set.contains(&upper) {
        return true;
    }
    let clean = crate::fastflags::clean_flag_name(flag_name).to_ascii_uppercase();
    set.contains(&clean)
}

/// Returns count of currently indexed live memory offsets (0 if none cached/discovered yet).
pub fn indexed_count() -> usize {
    active_offsets()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map_or(0, |o| o.flags.len())
}

/// Human-readable one-line status for the Console Hybrid Engine banner.
pub fn status_summary() -> String {
    let running = win::pids_named(&[roblox::PLAYER_EXE])
        .into_iter()
        .next()
        .and_then(mem::extract_build_version_from_pid);
    let loaded = active_offsets().lock().unwrap_or_else(|p| p.into_inner()).clone();

    match (loaded, running) {
        (Some(o), Some(run)) => {
            let aligned = o
                .target_build
                .as_deref()
                .is_some_and(|b| b.eq_ignore_ascii_case(&run));
            let state = if aligned { "ALIGNED" } else { "BUILD MISMATCH (JSON-only)" };
            format!(
                "{} • {} offsets ({}) • Running {}",
                state,
                o.flags.len(),
                o.source_id,
                run
            )
        }
        (Some(o), None) => format!(
            "Ready • {} offsets ({}) • Target {} • Roblox closed",
            o.flags.len(),
            o.source_id,
            o.target_build.as_deref().unwrap_or("untagged")
        ),
        (None, Some(run)) => format!("No offsets loaded yet • Running {run} (click DISCOVER OFFSETS)"),
        (None, None) => "Layer 1 JSON ready • Launch Roblox or click DISCOVER OFFSETS for Layer 2".into(),
    }
}

/// Strict build-alignment check: returns `true` ONLY when `offsets_build` matches `running_build`.
pub fn builds_align(running_build: Option<&str>, offsets_build: Option<&str>) -> bool {
    match (running_build, offsets_build) {
        (Some(r), Some(o)) => !r.is_empty() && r.eq_ignore_ascii_case(o),
        _ => false,
    }
}

/// Outcome of one live apply attempt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveApplyReport {
    pub applied: usize,
    pub skipped_long_string: usize,
    pub skipped_unknown: usize,
    pub build_mismatch: bool,
    pub message: String,
}

/// Encodes a single typed flag value to bytes for writing at `abs_addr`.
/// For `String`, returns `Err("sso_limit")` when UTF-8 byte length exceeds 15 bytes (SSO limit).
pub fn encode_flag_value(flag_type: FlagValueType, raw_value: &str) -> Result<Vec<u8>, &'static str> {
    let trimmed = raw_value.trim();
    match flag_type {
        FlagValueType::Bool => {
            if trimmed.eq_ignore_ascii_case("true") || trimmed == "1" {
                Ok(vec![1u8])
            } else if trimmed.eq_ignore_ascii_case("false") || trimmed == "0" {
                Ok(vec![0u8])
            } else {
                Err("invalid_bool")
            }
        }
        FlagValueType::Int => trimmed
            .parse::<i32>()
            .map(|v| v.to_le_bytes().to_vec())
            .map_err(|_| "invalid_int"),
        FlagValueType::Float => trimmed
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|v| v.to_le_bytes().to_vec())
            .ok_or("invalid_float"),
        FlagValueType::String => {
            let bytes = raw_value.as_bytes();
            if bytes.len() > SSO_MAX_BYTES {
                return Err("sso_limit");
            }
            // MSVC x64 SSO std::string layout: 16B inline buffer (NUL-terminated) + 8B len + 8B cap (15).
            let mut buf = vec![0u8; 32];
            buf[..bytes.len()].copy_from_slice(bytes);
            buf[16..24].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
            buf[24..32].copy_from_slice(&(SSO_MAX_BYTES as u64).to_le_bytes());
            Ok(buf)
        }
        FlagValueType::Unknown => Err("unknown_type"),
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Resolves matching offsets for `(pid, running_build)`:
/// 1. In-memory session cache (if aligned)
/// 2. Rolling disk cache (`offsets_cache*.json`, if aligned)
/// 3. Local live memory discovery on `pid` (always aligned to the exact running PID!)
/// 4. Tiered remote `FFlags.hpp` chain (accepted only if aligned!)
fn ensure_aligned_offsets(pid: u32, running_build: &str, base_addr: usize, mod_size: usize) -> Option<LoadedOffsets> {
    if let Some(cur) = active_offsets().lock().unwrap_or_else(|p| p.into_inner()).clone() {
        if builds_align(Some(running_build), cur.target_build.as_deref()) {
            return Some(cur);
        }
    }
    if let Some(cached) = offset_loader::find_cached_for_build(running_build) {
        index_known_names(&cached);
        *active_offsets().lock().unwrap_or_else(|p| p.into_inner()) = Some(cached.clone());
        return Some(cached);
    }
    // Instant local reuse of FFM's read-only offsets_cache*.json if it matches the exact running build.
    if let Some(ffm_cached) = crate::ffm_bridge::ffm_dir()
        .and_then(|d| offset_loader::load_from_ffm_cache_for_build(&d, running_build))
    {
        log::line(
            LOG_CAT,
            &format!(
                "Reusing {} FFlag offset(s) from FFM local cache for {running_build}.",
                ffm_cached.flags.len()
            ),
        );
        index_known_names(&ffm_cached);
        *active_offsets().lock().unwrap_or_else(|p| p.into_inner()) = Some(ffm_cached.clone());
        return Some(ffm_cached);
    }

    // Try local live discovery straight from the running client (works on patch day!).
    if let Ok(proc_r) = ProcessHandle::open_read(pid) {
        let cancel = AtomicBool::new(false);
        log::line(LOG_CAT, &format!("Running local live FFlag discovery on {running_build} (PID {pid})..."));
        if let Some((mut flags, structs)) =
            offset_discovery::discover_offsets(&proc_r, base_addr, mod_size, None, DISCOVERY_TIMEOUT, &cancel, true)
        {
            let read_cnt = offset_discovery::read_all_values(&proc_r, base_addr, &mut flags);
            let _ = flag_defaults::capture_untouched_for_build(&flag_defaults::default_path(), running_build, &flags);
            let loaded = LoadedOffsets {
                source_id: "live_discovery".into(),
                target_build: Some(running_build.to_owned()),
                generated_at: unix_now(),
                structs,
                flags,
            };
            let _ = offset_loader::save_cache(&loaded);
            index_known_names(&loaded);
            *active_offsets().lock().unwrap_or_else(|p| p.into_inner()) = Some(loaded.clone());
            log::line(
                LOG_CAT,
                &format!(
                    "Local live discovery found {} flags ({read_cnt} defaults captured) for {running_build}.",
                    loaded.flags.len()
                ),
            );
            return Some(loaded);
        }
    }

    // Fallback: tiered remote FFlags.hpp chain (only accepted if its target_build matches!).
    if let Some(remote) = offset_loader::fetch_remote_offsets_for_build(Some(running_build)) {
        index_known_names(&remote);
        if builds_align(Some(running_build), remote.target_build.as_deref()) {
            *active_offsets().lock().unwrap_or_else(|p| p.into_inner()) = Some(remote.clone());
            return Some(remote);
        }
    }
    None
}

/// Runs on-demand offset discovery (or remote refresh when Roblox is closed) from Console.
pub fn discover_live_now() -> Result<String, String> {
    let _guard = live_lock().lock().unwrap_or_else(|p| p.into_inner());
    let pids = prioritized_player_pids();
    if let Some(pid) = pids.into_iter().next() {
        let build = mem::extract_build_version_from_pid(pid)
            .ok_or_else(|| format!("Could not resolve Roblox build version for PID {pid}"))?;
        let (base, size) = mem::module_info(pid, roblox::PLAYER_EXE)
            .ok_or_else(|| format!("Could not read module base for PID {pid}"))?;
        let proc_r = ProcessHandle::open_read(pid)?;
        let cancel = AtomicBool::new(false);
        if let Some((mut flags, structs)) =
            offset_discovery::discover_offsets(&proc_r, base, size, None, DISCOVERY_TIMEOUT, &cancel, true)
        {
            let defaults_read = offset_discovery::read_all_values(&proc_r, base, &mut flags);
            let _ = flag_defaults::capture_untouched_for_build(&flag_defaults::default_path(), &build, &flags);
            let count = flags.len();
            let loaded = LoadedOffsets {
                source_id: "live_discovery".into(),
                target_build: Some(build.clone()),
                generated_at: unix_now(),
                structs,
                flags,
            };
            let _ = offset_loader::save_cache(&loaded);
            index_known_names(&loaded);
            *active_offsets().lock().unwrap_or_else(|p| p.into_inner()) = Some(loaded);
            return Ok(format!(
                "Discovered {count} live FFlags ({defaults_read} defaults captured) for {build}."
            ));
        }
        return Err(format!("Local live discovery did not find the FFlag map in {build}."));
    }

    // Roblox closed -> refresh remote catalog
    if let Some(remote) = offset_loader::fetch_remote_offsets() {
        let count = remote.flags.len();
        let ver = remote.target_build.clone().unwrap_or_else(|| "untagged".into());
        let src = remote.source_id.clone();
        index_known_names(&remote);
        *active_offsets().lock().unwrap_or_else(|p| p.into_inner()) = Some(remote);
        Ok(format!("Fetched {count} offsets from {src} (target {ver})."))
    } else {
        Err("Roblox is not running and all remote offset sources were unreachable.".into())
    }
}

/// Applies `flags` into every running `RobloxPlayerBeta.exe` whose build strictly aligns with loaded offsets.
pub fn apply_live_to_running(store: &Settings, flags: &Flags) -> LiveApplyReport {
    let ffm_st = crate::ffm_bridge::status(store);
    if crate::ffm_bridge::should_yield_live_memory(store, &ffm_st) {
        let mode = if ffm_st.settings.enforcement_mode.is_empty() {
            "active"
        } else {
            ffm_st.settings.enforcement_mode.as_str()
        };
        let msg = format!("FFM active (mode: {mode}) — yielding live memory writes to FFM.");
        log::line(LOG_CAT, &msg);
        return LiveApplyReport { message: msg, ..Default::default() };
    }
    if !is_enabled(store) {
        return LiveApplyReport {
            message: "Live FastFlag Injection is disabled (Layer 1 JSON only).".into(),
            ..Default::default()
        };
    }
    let _guard = live_lock().lock().unwrap_or_else(|p| p.into_inner());
    let pids = prioritized_player_pids();
    if pids.is_empty() {
        return LiveApplyReport {
            message: "No running RobloxPlayerBeta.exe — flags written to Layer 1 JSON for next launch.".into(),
            ..Default::default()
        };
    }

    let mut report = LiveApplyReport::default();
    for pid in pids {
        let Some(running_build) = mem::extract_build_version_from_pid(pid) else {
            continue;
        };
        let Some((base, size)) = mem::module_info(pid, roblox::PLAYER_EXE) else {
            continue;
        };
        let Some(offsets) = ensure_aligned_offsets(pid, &running_build, base, size) else {
            report.build_mismatch = true;
            log::line(
                LOG_CAT,
                &format!("Build mismatch for PID {pid} ({running_build}): skipping live memory write (safe Layer 1 JSON fallback)."),
            );
            continue;
        };
        let Ok(proc_rw) = ProcessHandle::open_read_write(pid) else {
            log::line(LOG_CAT, &format!("OpenProcess(RW) denied for PID {pid}; falling back to JSON."));
            continue;
        };

        // Ensure untouched defaults exist for this build before our first live write.
        let def_path = flag_defaults::default_path();
        let existing_defs = flag_defaults::load(&def_path);
        if !existing_defs.build_version.eq_ignore_ascii_case(&running_build) {
            let mut snapshot_flags = offsets.flags.clone();
            fill_inferred_flag_types(&mut snapshot_flags);
            let _ = offset_discovery::read_all_values(&proc_rw, base, &mut snapshot_flags);
            let _ = flag_defaults::capture_untouched_for_build(&def_path, &running_build, &snapshot_flags);
        }

        for (raw_name, raw_val) in flags.values() {
            let Some(info) = find_flag_info(&offsets.flags, raw_name) else {
                report.skipped_unknown += 1;
                continue;
            };
            let ftype = if info.flag_type != FlagValueType::Unknown {
                info.flag_type
            } else {
                FlagValueType::from_name(raw_name)
            };
            match encode_flag_value(ftype, raw_val) {
                Ok(bytes) => {
                    let abs_addr = base.saturating_add(info.rva);
                    if write_with_readback(&proc_rw, abs_addr, &bytes) {
                        report.applied += 1;
                    }
                }
                Err("sso_limit") => {
                    report.skipped_long_string += 1;
                }
                Err(_) => {
                    report.skipped_unknown += 1;
                }
            }
        }
    }

    report.message = if report.build_mismatch && report.applied == 0 {
        "Build mismatch — skipped live memory writes safely (Layer 1 JSON still applied).".into()
    } else if report.skipped_long_string > 0 {
        format!(
            "Applied {} live FastFlag(s) in memory ({} string flag(s) >15B queued via Layer 1 JSON).",
            report.applied, report.skipped_long_string
        )
    } else {
        format!("Applied {} live FastFlag(s) directly to Roblox memory.", report.applied)
    };
    log::line(LOG_CAT, &report.message);
    report
}

/// Restores untouched Roblox shipped defaults from `flag_defaults.json` (or FFM's read-only v2 defaults)
/// into running Roblox memory. Yields cleanly when FFM Companion Mode owns live memory.
pub fn revert_live_defaults(store: &Settings) -> Result<usize, String> {
    let ffm_st = crate::ffm_bridge::status(store);
    if crate::ffm_bridge::should_yield_live_memory(store, &ffm_st) {
        let msg = "FFM active — yielding live memory revert to FFM.";
        log::line(LOG_CAT, msg);
        return Err(msg.into());
    }
    let _guard = live_lock().lock().unwrap_or_else(|p| p.into_inner());
    let pids = prioritized_player_pids();
    let Some(pid) = pids.into_iter().next() else {
        return Err("No running RobloxPlayerBeta.exe to revert.".into());
    };
    let running_build = mem::extract_build_version_from_pid(pid)
        .ok_or_else(|| "Could not determine running Roblox build.".to_owned())?;
    let (base, size) = mem::module_info(pid, roblox::PLAYER_EXE)
        .ok_or_else(|| "Could not resolve Roblox module base.".to_owned())?;
    let offsets = ensure_aligned_offsets(pid, &running_build, base, size)
        .ok_or_else(|| format!("No aligned offsets available for {running_build}."))?;
    let mut defs = flag_defaults::load(&flag_defaults::default_path());
    if !defs.build_version.eq_ignore_ascii_case(&running_build) || defs.flags.is_empty() {
        if let Some(ffm_defs) = crate::ffm_bridge::ffm_dir()
            .and_then(|d| flag_defaults::load_ffm_defaults_for_build(&d, &running_build))
        {
            log::line(
                LOG_CAT,
                &format!("Using {} shipped default(s) from FFM read-only flag_defaults.json.", ffm_defs.flags.len()),
            );
            defs = ffm_defs;
        }
    }
    if !defs.build_version.eq_ignore_ascii_case(&running_build) || defs.flags.is_empty() {
        return Err(format!("No captured shipped defaults recorded for {running_build}."));
    }

    let proc_rw = ProcessHandle::open_read_write(pid)?;
    let mut restored = 0usize;
    for (clean, def) in &defs.flags {
        let Some(info) = find_flag_info(&offsets.flags, clean) else { continue };
        let val_str = match &def.value {
            Value::Bool(b) => if *b { "True".to_owned() } else { "False".to_owned() },
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            _ => continue,
        };
        let ftype = if info.flag_type != FlagValueType::Unknown {
            info.flag_type
        } else {
            def.flag_type
        };
        if let Ok(bytes) = encode_flag_value(ftype, &val_str) {
            if proc_rw.write_bytes(base.saturating_add(info.rva), &bytes).is_ok() {
                restored += 1;
            }
        }
    }
    log::line(LOG_CAT, &format!("Reverted {restored} live FastFlag(s) to untouched shipped defaults."));
    Ok(restored)
}

/// Post-launch hook called from `roblox.rs` right after Roblox opens when live injection is ON.
/// Runs readiness detection (up to 45s) and short reinforcement pulses so server dynamic flag fetches
/// on game startup cannot overwrite configured flags before the watcher/watchdog takes over.
pub fn on_roblox_launched(store: &Arc<Settings>, flags: Flags) {
    let ffm_st = crate::ffm_bridge::status(store);
    if crate::ffm_bridge::should_yield_live_memory(store, &ffm_st) {
        log::line(LOG_CAT, "FFM active — skipping post-launch Layer 2 live apply.");
        return;
    }
    if !is_enabled(store) || flags.is_empty() {
        return;
    }
    let store_bg = store.clone();
    let handle = thread::spawn(move || {
        let seen_pid = AtomicBool::new(false);
        let mut zero_apply_retries = 0u8;
        let ok = run_readiness_loop(
            Duration::from_secs(45),
            Duration::from_millis(350),
            &WATCHDOG_STOP,
            || {
                let st = crate::ffm_bridge::status(&store_bg);
                crate::ffm_bridge::should_yield_live_memory(&store_bg, &st)
            },
            || {
                let alive = !win::pids_named(&[roblox::PLAYER_EXE]).is_empty();
                if alive {
                    seen_pid.store(true, Ordering::SeqCst);
                    true
                } else {
                    !seen_pid.load(Ordering::SeqCst)
                }
            },
            || {
                let Some(pid) = prioritized_player_pids().into_iter().next() else {
                    return false;
                };
                mem::module_info(pid, roblox::PLAYER_EXE).is_some()
                    && mem::extract_build_version_from_pid(pid).is_some()
            },
            || {
                let rep = apply_live_to_running(&store_bg, &flags);
                if rep.applied > 0 {
                    return true;
                }
                zero_apply_retries = zero_apply_retries.saturating_add(1);
                zero_apply_retries >= 4
            },
        );
        if !ok {
            return;
        }
        // Reinforce shortly after window creation so FlagFetchingStarterModule / initial join
        // cannot silently reset dynamic flags in memory even if activity tracking is off.
        for delay in [Duration::from_secs(2), Duration::from_secs(4), Duration::from_secs(6)] {
            if !sleep_while_active(&store_bg, delay) {
                break;
            }
            if reapply_active_for_running(&store_bg) == 0 {
                let _ = apply_live_to_running(&store_bg, &flags);
            }
        }
    });
    if let Some(prev) = pending_launch_apply().lock().unwrap_or_else(|p| p.into_inner()).replace(handle) {
        let _ = prev.join();
    }
}

fn sleep_while_active(store: &Settings, dur: Duration) -> bool {
    let deadline = std::time::Instant::now() + dur;
    while std::time::Instant::now() < deadline {
        if WATCHDOG_STOP.load(Ordering::SeqCst) || win::pids_named(&[roblox::PLAYER_EXE]).is_empty() {
            return false;
        }
        let st = crate::ffm_bridge::status(store);
        if crate::ffm_bridge::should_yield_live_memory(store, &st) {
            return false;
        }
        thread::sleep(Duration::from_millis(250));
    }
    true
}

/// Joins any active post-launch live apply/reinforcement pass (prevents headless exit from aborting it).
pub fn wait_for_pending_launch_apply() {
    if let Some(h) = pending_launch_apply().lock().unwrap_or_else(|p| p.into_inner()).take() {
        let _ = h.join();
    }
}

/// True when live injection needs a headless/closed-window host process kept alive while Roblox runs
/// (for Watchdog auto-reapply or global hotkey when neither tray nor macro engine holds the loop).
pub fn needs_background_hold(store: &Settings) -> bool {
    if !is_enabled(store) {
        return false;
    }
    let has_hotkey = !store
        .get_str(crate::settings::LIVE_REAPPLY_HOTKEY_KEY, "")
        .trim()
        .is_empty();
    if !store.switch(crate::settings::LIVE_WATCHDOG) && !has_hotkey {
        return false;
    }
    let st = crate::ffm_bridge::status(store);
    !crate::ffm_bridge::should_yield_live_memory(store, &st)
}

/// Keeps headless launch alive while the launched Roblox client runs if standalone live enforcement
/// (Watchdog or hotkey) is active and not yielded to FFM.
pub fn hold_until_roblox_exits_if_needed(store: &Settings) {
    if !needs_background_hold(store) {
        return;
    }
    let target_pid = roblox::last_launched_pid();
    let mut misses = 0u8;
    while !WATCHDOG_STOP.load(Ordering::SeqCst) && misses < 3 {
        let pids = win::pids_named(&[roblox::PLAYER_EXE]);
        let alive = match target_pid {
            Some(p) => pids.contains(&p),
            None => !pids.is_empty(),
        };
        misses = if alive { 0 } else { misses + 1 };
        if misses < 3 {
            thread::sleep(Duration::from_millis(1500));
        }
    }
}

/// Recomputes active profile + presets + per-game overrides and applies live flags in memory.
pub fn reapply_active_for_running(store: &Settings) -> usize {
    if !is_enabled(store) {
        return 0;
    }
    let ffm_st = crate::ffm_bridge::status(store);
    if crate::ffm_bridge::should_yield_live_memory(store, &ffm_st) {
        return 0;
    }
    if win::pids_named(&[roblox::PLAYER_EXE]).is_empty() {
        return 0;
    }
    let app_dir = crate::settings::app_dir();
    let active_id =
        crate::version_profiles::ProfilesState::load(&crate::version_profiles::state_path(&app_dir))
            .active_profile_id;
    let user_json = crate::version_profiles::load_profile_flags(&app_dir, &active_id);
    let mut computed = crate::fastflags::compute(store, &user_json);
    crate::game_profiles::overlay_active_flags(&mut computed);
    if computed.is_empty() {
        return 0;
    }
    apply_live_to_running(store, &computed).applied
}

/// Writes `bytes` to `abs_addr` and verifies via `read_bytes` that memory matches.
fn write_with_readback(proc_rw: &ProcessHandle, abs_addr: usize, bytes: &[u8]) -> bool {
    if proc_rw.write_bytes(abs_addr, bytes).is_err() {
        return false;
    }
    proc_rw
        .read_bytes(abs_addr, bytes.len(), false)
        .is_some_and(|rb| rb == bytes)
}

/// Clamped live watchdog interval (`2..=30` seconds, default `5`).
pub fn watchdog_interval_secs(store: &Settings) -> u64 {
    let raw = store.get_i32(crate::settings::LIVE_WATCHDOG_INTERVAL_KEY, 5);
    raw.clamp(2, 30) as u64
}

/// Cancellable readiness loop polling every `poll` up to `max_wait`, aborting early on cancel,
/// process exit (`still_alive() == false`), or FFM yield, and retrying transient pre-init applies.
pub fn run_readiness_loop<FAlive, FCheck, FApply>(
    max_wait: Duration,
    poll: Duration,
    cancel: &AtomicBool,
    ffm_yields: impl Fn() -> bool,
    still_alive: FAlive,
    is_ready: FCheck,
    mut apply: FApply,
) -> bool
where
    FAlive: Fn() -> bool,
    FCheck: Fn() -> bool,
    FApply: FnMut() -> bool,
{
    let started = std::time::Instant::now();
    loop {
        if cancel.load(std::sync::atomic::Ordering::SeqCst) || ffm_yields() || !still_alive() {
            return false;
        }
        if is_ready() && apply() {
            return true;
        }
        if started.elapsed() >= max_wait {
            return false;
        }
        thread::sleep(poll);
    }
}

static WATCHDOG_STOP: AtomicBool = AtomicBool::new(false);
static WATCHDOG_STARTED: AtomicBool = AtomicBool::new(false);

fn parse_hotkey_vk(raw: &str) -> Option<u16> {
    let up = raw.trim().to_ascii_uppercase();
    if up.is_empty() {
        return None;
    }
    if let Some(num) = up.strip_prefix('F').and_then(|s| s.parse::<u16>().ok()) {
        if (1..=12).contains(&num) {
            return Some(0x6F + num); // VK_F1..VK_F12
        }
    }
    if up.len() == 1 {
        let b = up.as_bytes()[0];
        if b.is_ascii_alphanumeric() {
            return Some(u16::from(b));
        }
    }
    None
}

/// Starts the optional background Live Watchdog + Global Reapply Hotkey thread.
/// Automatically yields whenever FFM Companion Mode owns live memory writes.
pub fn start_watchdog(store: Arc<Settings>) {
    if cfg!(test) || WATCHDOG_STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    WATCHDOG_STOP.store(false, std::sync::atomic::Ordering::SeqCst);
    thread::spawn(move || {
        let mut last_tick = std::time::Instant::now();
        let mut hotkey_was_down = false;
        while !WATCHDOG_STOP.load(std::sync::atomic::Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(250));
            if WATCHDOG_STOP.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            let hotkey_vk = parse_hotkey_vk(&store.get_str(crate::settings::LIVE_REAPPLY_HOTKEY_KEY, ""));
            let mut manual_trigger = false;
            if let Some(vk) = hotkey_vk {
                // SAFETY: read-only Win32 key state check; zero input injection or hooking.
                let down = unsafe {
                    (windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(i32::from(vk)) as u16 & 0x8000) != 0
                };
                if down && !hotkey_was_down {
                    manual_trigger = true;
                }
                hotkey_was_down = down;
            } else {
                hotkey_was_down = false;
            }

            let wd_on = store.switch(crate::settings::LIVE_WATCHDOG);
            let interval = Duration::from_secs(watchdog_interval_secs(&store));
            let due = wd_on && last_tick.elapsed() >= interval;
            if !manual_trigger && !due {
                continue;
            }
            last_tick = std::time::Instant::now();
            if !is_enabled(&store) {
                if manual_trigger {
                    log::line(LOG_CAT, "Live Reapply Hotkey pressed, but Live FastFlag Injection is OFF.");
                }
                continue;
            }
            let _ = reapply_active_for_running(&store);
        }
    });
}

pub fn stop_watchdog() {
    WATCHDOG_STOP.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Exports the currently loaded/discovered Layer 2 offsets into `%APPDATA%\Muttstrap\exports\offsets.<fmt>`.
pub fn export_active_offsets(fmt: &str) -> Result<std::path::PathBuf, String> {
    let loaded = active_offsets()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .ok_or_else(|| "No offsets loaded yet — run DISCOVER OFFSETS first.".to_owned())?;
    let body = offset_loader::export_offsets(&loaded, fmt)?;
    let ext = fmt.trim().to_ascii_lowercase();
    let out_path = crate::settings::app_dir()
        .join("exports")
        .join(format!("offsets.{ext}"));
    crate::settings::write_atomic(&out_path, body.as_bytes()).map_err(|e| e.to_string())?;
    log::line(LOG_CAT, &format!("Exported {} offset(s) to {}", loaded.flags.len(), out_path.display()));
    Ok(out_path)
}

/// Reads current live in-memory values for `names` from an aligned running `RobloxPlayerBeta.exe`.
pub fn read_live_values(names: &[String]) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    if cfg!(test) || names.is_empty() {
        return out;
    }
    let Some(pid) = win::pids_named(&[roblox::PLAYER_EXE]).into_iter().next() else {
        return out;
    };
    let Some(running_build) = mem::extract_build_version_from_pid(pid) else {
        return out;
    };
    let Some((base, _)) = mem::module_info(pid, roblox::PLAYER_EXE) else {
        return out;
    };
    let Some(loaded) = active_offsets().lock().unwrap_or_else(|p| p.into_inner()).clone() else {
        return out;
    };
    if !builds_align(Some(&running_build), loaded.target_build.as_deref()) {
        return out;
    }
    let Ok(proc_r) = ProcessHandle::open_read(pid) else {
        return out;
    };
    for raw in names {
        let Some(info) = find_flag_info(&loaded.flags, raw) else { continue };
        let ftype = if info.flag_type != FlagValueType::Unknown {
            info.flag_type
        } else {
            FlagValueType::from_name(raw)
        };
        if let Some(val) = offset_discovery::read_typed_value(&proc_r, base.saturating_add(info.rva), ftype) {
            let txt = match val {
                Value::String(s) => s,
                Value::Bool(b) => if b { "True".into() } else { "False".into() },
                other => other.to_string(),
            };
            out.insert(raw.to_ascii_uppercase(), txt);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_and_watchdog_abort_on_cancel_exit_or_ffm_yield() {
        let store = Settings::open(std::env::temp_dir().join("muttstrap_wd_nonexistent.json"));
        store.set("liveWatchdogIntervalSecs", Value::from(0));
        assert_eq!(watchdog_interval_secs(&store), 2);
        store.set("liveWatchdogIntervalSecs", Value::from(999));
        assert_eq!(watchdog_interval_secs(&store), 30);

        // Aborts immediately when cancel is set
        let cancel = AtomicBool::new(true);
        let ran = run_readiness_loop(
            Duration::from_millis(200),
            Duration::from_millis(5),
            &cancel,
            || false,
            || true,
            || true,
            || true,
        );
        assert!(!ran);

        // Aborts immediately when FFM yields
        let no_cancel = AtomicBool::new(false);
        let ran_ffm = run_readiness_loop(
            Duration::from_millis(200),
            Duration::from_millis(5),
            &no_cancel,
            || true,
            || true,
            || true,
            || true,
        );
        assert!(!ran_ffm);

        // Aborts immediately when Roblox exits (still_alive returns false)
        let ran_dead = run_readiness_loop(
            Duration::from_millis(200),
            Duration::from_millis(5),
            &no_cancel,
            || false,
            || false,
            || false,
            || true,
        );
        assert!(!ran_dead);

        // Retries transient pre-init apply failure and succeeds on second attempt
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let ok = run_readiness_loop(
            Duration::from_millis(200),
            Duration::from_millis(5),
            &no_cancel,
            || false,
            || true,
            || true,
            || attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 1,
        );
        assert!(ok);
        assert!(attempts.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    }

    #[test]
    fn build_alignment_guard_and_typed_encoding_behave_strictly() {
        assert!(builds_align(Some("version-11223344aabbccdd"), Some("VERSION-11223344AABBCCDD")));
        assert!(!builds_align(Some("version-11223344aabbccdd"), Some("version-99999999ffffffff")));
        assert!(!builds_align(Some("version-11223344aabbccdd"), None));
        assert!(!builds_align(None, Some("version-11223344aabbccdd")));

        assert_eq!(encode_flag_value(FlagValueType::Bool, "True"), Ok(vec![1]));
        assert_eq!(encode_flag_value(FlagValueType::Bool, "false"), Ok(vec![0]));
        assert_eq!(encode_flag_value(FlagValueType::Int, "240"), Ok(240i32.to_le_bytes().to_vec()));
        assert_eq!(encode_flag_value(FlagValueType::Float, "1.5"), Ok(1.5f32.to_le_bytes().to_vec()));

        // SSO string <= 15 bytes succeeds; > 15 bytes returns Err("sso_limit")
        let sso = encode_flag_value(FlagValueType::String, "hello").unwrap();
        assert_eq!(sso.len(), 32);
        assert_eq!(&sso[..6], b"hello\0");
        assert_eq!(u64::from_le_bytes(sso[16..24].try_into().unwrap()), 5);
        assert_eq!(u64::from_le_bytes(sso[24..32].try_into().unwrap()), 15);
        assert_eq!(
            encode_flag_value(FlagValueType::String, "sixteen_byte_str"),
            Err("sso_limit")
        );
        assert_eq!(encode_flag_value(FlagValueType::Unknown, "1"), Err("unknown_type"));
    }

    #[test]
    fn standalone_defaults_case_insensitive_lookup_and_type_inference() {
        let store = Settings::open(std::env::temp_dir().join("muttstrap_live_defaults_nonexistent.json"));
        assert!(is_enabled(&store), "liveFastFlagInjectionEnabled must default ON for standalone use");
        assert!(store.switch(crate::settings::LIVE_WATCHDOG), "LIVE_WATCHDOG must default ON");

        let mut flags = HashMap::new();
        flags.insert(
            "DebugDisplayFPS".to_owned(),
            offset_discovery::DiscoveredFlag {
                rva: 0x200000,
                full_name: "FFlagDebugDisplayFPS".to_owned(),
                flag_type: FlagValueType::Unknown,
                value: None,
            },
        );
        assert!(find_flag_info(&flags, "FFlagDebugDisplayFPS").is_some());
        assert!(find_flag_info(&flags, "fflagdebugdisplayfps").is_some());
        assert!(find_flag_info(&flags, "debugdisplayfps").is_some());

        fill_inferred_flag_types(&mut flags);
        assert_eq!(flags["DebugDisplayFPS"].flag_type, FlagValueType::Bool);
    }
}
