//! Layer 2 Live FastFlag Engine (FFM + Masterstrap hybrid).
//!
//! Wires `liveFastFlagInjectionEnabled` (100% free, zero paywalls) to apply extra / non-JSON FastFlags
//! directly into a running `RobloxPlayerBeta.exe` process memory behind a strict PID-build alignment
//! guard (`running_pid_build == offsets.target_build`). On mismatch or missing offsets, falls back
//! safely to Layer 1 JSON-only without risking corrupted memory writes.
use crate::fastflags::{self, Flags};
use crate::offset_discovery::{self, FlagValueType};
use crate::offset_loader::{self, LoadedOffsets};
use crate::settings::Settings;
use crate::win::mem::{self, ProcessHandle};
use crate::{flag_defaults, install, known_flags, log, roblox, settings, version_profiles, win};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const LOG_CAT: &str = "LiveFlags";
const SSO_MAX_BYTES: usize = 15;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);
const SETTLE_MIN_FLAGS: usize = 1_500;
const SETTLE_FULL_TARGET: usize = 8_000;
const SETTLE_STABLE_WINDOW: Duration = Duration::from_millis(2_200);
const SETTLE_MAX_WAIT: Duration = Duration::from_secs(24);
const CLEAN_BOOT_WAIT: Duration = Duration::from_secs(16);

/// Serializes all live discovery, memory apply, and revert operations.
static LIVE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
/// Serializes full Update -> Hidden Self-Dump pipelines so startup & manual triggers never collide.
static SYNC_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
/// True while a temporary clean Roblox session is running solely for untouched default capture.
static CLEAN_DUMP_ACTIVE: AtomicBool = AtomicBool::new(false);
/// In-memory loaded offset table (strictly local Self-Dumper / disk cache — zero external offset APIs).
static ACTIVE_OFFSETS: OnceLock<Mutex<Option<LoadedOffsets>>> = OnceLock::new();
/// Cached lowercase set of known live flag names (bare + full) for FastFlag Editor 3-tier badges.
static KNOWN_LIVE_NAMES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
/// Pending post-launch discovery/apply thread handle so headless / quick-close waits cleanly before exit.
static PENDING_LAUNCH_APPLY: OnceLock<Mutex<Option<JoinHandle<()>>>> = OnceLock::new();

fn live_lock() -> &'static Mutex<()> {
    LIVE_LOCK.get_or_init(|| Mutex::new(()))
}

fn sync_lock() -> &'static Mutex<()> {
    SYNC_LOCK.get_or_init(|| Mutex::new(()))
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

/// RAII guard restoring `ClientAppSettings.json` files after a temporary clean Self-Dump.
struct ClientSettingsBackup {
    entries: Vec<(PathBuf, Option<Vec<u8>>)>,
}

impl ClientSettingsBackup {
    fn capture_and_clear(paths: Vec<PathBuf>) -> Self {
        let entries: Vec<(PathBuf, Option<Vec<u8>>)> = paths
            .into_iter()
            .map(|p| {
                let prev = fs::read(&p).ok();
                (p, prev)
            })
            .collect();
        let clean_guard = Self { entries };
        let paths_ref: Vec<PathBuf> = clean_guard.entries.iter().map(|(p, _)| p.clone()).collect();
        let _ = fastflags::write_targets(&paths_ref, b"{}");
        clean_guard
    }
}

impl Drop for ClientSettingsBackup {
    fn drop(&mut self) {
        for (p, prev) in &self.entries {
            match prev {
                Some(bytes) => {
                    let _ = settings::write_atomic(p, bytes);
                }
                None => {
                    let _ = fs::remove_file(p);
                }
            }
        }
    }
}

/// RAII guard suppressing live-memory writes during a temporary clean Self-Dump launch.
struct CleanDumpGuard;

impl CleanDumpGuard {
    fn enter() -> Self {
        CLEAN_DUMP_ACTIVE.store(true, Ordering::SeqCst);
        Self
    }
}

impl Drop for CleanDumpGuard {
    fn drop(&mut self) {
        CLEAN_DUMP_ACTIVE.store(false, Ordering::SeqCst);
    }
}

/// Keeps temporary hidden Roblox windows suppressed on a 40 ms cadence while `discover_offsets` runs.
struct HiddenWindowKeeper {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HiddenWindowKeeper {
    fn start(pids: Arc<Mutex<Vec<u32>>>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                let snap = pids.lock().unwrap_or_else(|p| p.into_inner()).clone();
                for pid in snap {
                    win::tiler_win::hide_windows_for_pid(pid);
                }
                thread::sleep(Duration::from_millis(40));
            }
        });
        Self { stop, handle: Some(handle) }
    }
}

impl Drop for HiddenWindowKeeper {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn has_non_empty_client_settings(paths: &[PathBuf]) -> bool {
    paths.iter().any(|p| {
        fs::read(p)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b)).ok())
            .and_then(|v| v.as_object().map(|m| !m.is_empty()))
            .unwrap_or(false)
    })
}

fn discover_with_settle_for_pid(
    pid: u32,
    base: usize,
    size: usize,
    build: &str,
    capture_defaults: bool,
    abort_if: &dyn Fn() -> bool,
    on_status: &dyn Fn(&str),
) -> Option<(LoadedOffsets, usize)> {
    let proc_r = ProcessHandle::open_read(pid).ok()?;
    let cancel = AtomicBool::new(false);
    let deadline = Instant::now() + SETTLE_MAX_WAIT;
    let mut best_flags: HashMap<String, offset_discovery::DiscoveredFlag> = HashMap::new();
    let mut best_structs = offset_discovery::StructOffsets::default();
    let mut last_growth = Instant::now();

    loop {
        if abort_if() {
            return None;
        }
        if let Some((flags, structs)) =
            offset_discovery::discover_offsets(&proc_r, base, size, None, Duration::from_secs(12), &cancel, true)
        {
            if flags.len() > best_flags.len() && structs.pointer != 0 {
                best_flags = flags;
                best_structs = structs;
                last_growth = Instant::now();
            }
        }
        if abort_if() {
            return None;
        }
        let best_count = best_flags.len();
        if best_count >= SETTLE_FULL_TARGET && best_structs.pointer != 0 {
            break;
        }
        if best_count >= SETTLE_MIN_FLAGS
            && best_structs.pointer != 0
            && last_growth.elapsed() >= SETTLE_STABLE_WINDOW
        {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        on_status(&format!("Scanning Roblox memory ({best_count} flags found)…"));
        thread::sleep(Duration::from_millis(450));
    }

    if best_flags.is_empty() || best_structs.pointer == 0 {
        return None;
    }

    on_status(&format!("Capturing types & values ({} flags)…", best_flags.len()));
    let read_cnt = offset_discovery::read_all_values(&proc_r, base, &mut best_flags);
    if capture_defaults {
        let _ = flag_defaults::capture_untouched_for_build(&flag_defaults::default_path(), build, &best_flags);
    }
    let loaded = LoadedOffsets {
        source_id: "live_discovery".into(),
        target_build: Some(build.to_owned()),
        generated_at: offset_loader::unix_now(),
        structs: best_structs,
        flags: best_flags,
    };
    let _ = offset_loader::save_cache(&loaded);
    set_active_offsets(loaded.clone());
    let _ = known_flags::adopt_loaded_offsets(&loaded);
    Some((loaded, read_cnt))
}

/// Resolves matching offsets for `(pid, running_build)`:
/// 1. In-memory session cache (if aligned)
/// 2. Rolling disk cache (`offsets_cache*.json`, if aligned)
/// 3. FFM local read-only cache (`offsets_cache*.json`, if aligned)
/// 4. Local live Self-Dumper on `pid` (always aligned to the exact running PID!)
fn ensure_aligned_offsets(pid: u32, running_build: &str, base_addr: usize, mod_size: usize) -> Option<LoadedOffsets> {
    if let Some(cur) = active_offsets().lock().unwrap_or_else(|p| p.into_inner()).clone() {
        if builds_align(Some(running_build), cur.target_build.as_deref()) {
            return Some(cur);
        }
    }
    if let Some(cached) = offset_loader::find_cached_for_build(running_build) {
        set_active_offsets(cached.clone());
        let _ = known_flags::adopt_loaded_offsets(&cached);
        return Some(cached);
    }
    // Instant local reuse of FFM's read-only offsets_cache*.json if it matches the exact running build.
    if let Some(ffm_cached) = crate::ffm_bridge::ffm_dir()
        .and_then(|d| offset_loader::load_from_ffm_cache_for_build(&d, running_build))
    {
        log::line(
            LOG_CAT,
            &format!(
                "Reusing {} FFlag offset(s) from local cache for {running_build}.",
                ffm_cached.flags.len()
            ),
        );
        set_active_offsets(ffm_cached.clone());
        let _ = known_flags::adopt_loaded_offsets(&ffm_cached);
        return Some(ffm_cached);
    }

    // Local live discovery straight from the running client (works offline on patch day).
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
                generated_at: offset_loader::unix_now(),
                structs,
                flags,
            };
            let _ = offset_loader::save_cache(&loaded);
            set_active_offsets(loaded.clone());
            let _ = known_flags::adopt_loaded_offsets(&loaded);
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
    None
}

fn load_local_offsets_for_build(build: &str) -> Option<LoadedOffsets> {
    if let Some(cur) = active_offsets().lock().unwrap_or_else(|p| p.into_inner()).clone() {
        if builds_align(Some(build), cur.target_build.as_deref()) && !cur.flags.is_empty() {
            return Some(cur);
        }
    }
    if let Some(cached) = offset_loader::find_cached_for_build(build) {
        set_active_offsets(cached.clone());
        let _ = known_flags::adopt_loaded_offsets(&cached);
        return Some(cached);
    }
    if let Some(ffm_cached) = crate::ffm_bridge::ffm_dir()
        .and_then(|d| offset_loader::load_from_ffm_cache_for_build(&d, build))
    {
        set_active_offsets(ffm_cached.clone());
        let _ = known_flags::adopt_loaded_offsets(&ffm_cached);
        return Some(ffm_cached);
    }
    None
}

/// Checks active profile channel, installs/updates Roblox first if closed & outdated, then ensures
/// matching local Self-Dumper offsets exist (running a hidden clean temporary Roblox session when closed).
/// When `force_redump` is true, re-extracts fresh offsets even if a cache for the active build already exists.
pub fn sync_update_and_self_dump(
    store: &Settings,
    force_redump: bool,
    on_status: &dyn Fn(&str),
) -> Result<String, String> {
    if cfg!(test) {
        return Ok("Self-Dumper skipped in test build.".into());
    }
    let _sync = sync_lock().lock().unwrap_or_else(|p| p.into_inner());
    let app_dir = settings::app_dir();
    let state_path = version_profiles::state_path(&app_dir);
    let mut profiles_state = version_profiles::ProfilesState::load(&state_path);
    profiles_state.ensure_builtin();
    let force_live = store.switch(settings::FORCE_LIVE_CHANNEL);
    let profile = profiles_state.resolve_profile(None)?.clone();
    let channel = if force_live {
        "LIVE".to_owned()
    } else {
        install::normalize_channel(&profile.channel)
    };

    // Branch 1: Roblox is already running -> NEVER interrupt active game; scan running session read-only.
    let running = prioritized_player_pids();
    if let Some(pid) = running.into_iter().next() {
        on_status("Roblox is running — inspecting active session…");
        let build = mem::extract_build_version_from_pid(pid)
            .ok_or_else(|| format!("Could not resolve Roblox build version for PID {pid}"))?;
        let (base, size) = mem::module_info(pid, roblox::PLAYER_EXE)
            .ok_or_else(|| format!("Could not read module base for PID {pid}"))?;
        let latest = profile
            .pinned_version_guid
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| install::latest_version_for_channel(&channel));
        let update_note = latest
            .as_deref()
            .filter(|lv| !lv.eq_ignore_ascii_case(&build))
            .map(|lv| format!(" (Update {lv} queued until Roblox closes)"))
            .unwrap_or_default();

        if !force_redump {
            if let Some(cached) = load_local_offsets_for_build(&build) {
                let msg = format!(
                    "Self-Dumper ready: {} offsets for {}{}",
                    cached.flags.len(),
                    build,
                    update_note
                );
                return Ok(msg);
            }
        }
        on_status(&format!("Self-Dumping running Roblox ({build})…"));
        let proc_exe = win::process_image(pid);
        let capture_defaults = !has_non_empty_client_settings(&fastflags::targets(proc_exe.as_deref()));
        let (loaded, read_cnt) =
            discover_with_settle_for_pid(pid, base, size, &build, capture_defaults, &|| false, on_status)
                .ok_or_else(|| format!("Self-Dumper could not locate FFlagList in running {build}."))?;
        let msg = format!(
            "Self-Dumped {} FFlags ({read_cnt} values) for {}{}.",
            loaded.flags.len(),
            build,
            update_note
        );
        log::line(LOG_CAT, &msg);
        return Ok(msg);
    }

    // Branch 2: Roblox is closed -> install/update first on tracked channel, then hidden clean Self-Dump if uncached.
    on_status(&format!("Checking Roblox ({channel}) for updates…"));
    let root = roblox::versions_root().ok_or("LOCALAPPDATA is not set")?;
    let parked = version_profiles::parked_root().ok_or("LOCALAPPDATA is not set")?;
    let plan = install::plan_for_profile(&root, &parked, &mut profiles_state, None, force_live)?;
    let _ = profiles_state.save(&state_path);

    let exe = if plan.needs_install {
        let cancel = AtomicBool::new(false);
        crate::bg_update::wait_if_running(&cancel, &|p| {
            if !p.message.is_empty() {
                on_status(&p.message);
            }
        });
        log::line(
            LOG_CAT,
            &format!("Installing Roblox ({}) {} before Self-Dumping FastFlags...", plan.channel, plan.version),
        );
        on_status(&format!("Updating Roblox ({}) before dumping flags…", plan.channel));
        let installed_exe = install::ensure_with_progress(&plan, &cancel, &|p| {
            if p.fraction > 0.0 {
                on_status(&format!("Updating Roblox ({:.0}%)…", p.fraction * 100.0));
            } else if !p.message.is_empty() {
                on_status(&p.message);
            }
        })?;
        if let Some(p) = profiles_state.find_profile_mut(&profile.id) {
            p.installed_version_guid = Some(plan.version.clone());
            let _ = profiles_state.save(&state_path);
        }
        installed_exe
    } else {
        plan.dir.join(roblox::PLAYER_EXE)
    };

    if !exe.is_file() {
        return Err("Installed RobloxPlayerBeta.exe was not found.".into());
    }

    if !force_redump {
        if let Some(cached) = load_local_offsets_for_build(&plan.version) {
            return Ok(format!(
                "Self-Dumper ready: {} offsets for {}.",
                cached.flags.len(),
                plan.version
            ));
        }
    }

    // Re-check before mutating ClientAppSettings.json: if the user launched Roblox while we updated,
    // never touch their ClientAppSettings.json or spawn a competing hidden session.
    let before_pids: HashSet<u32> = win::pids_named(&[roblox::PLAYER_EXE]).into_iter().collect();
    if !before_pids.is_empty() {
        return Err("Roblox opened during update — skipped hidden Self-Dump to avoid interrupting your game.".into());
    }

    // Launch a clean temporary hidden Roblox session to extract offsets & authentic shipped defaults.
    on_status(&format!("Launching clean Roblox (hidden) to Self-Dump {}…", plan.version));
    let pre_launch_pid = roblox::last_launched_pid();
    let _clean_guard = CleanDumpGuard::enter();
    let _cfg_backup = ClientSettingsBackup::capture_and_clear(fastflags::targets(Some(&exe)));

    let spawn_pid = win::tiler_win::spawn_hidden_gui(&exe, &["-app"], &plan.dir)
        .map_err(|e| format!("Could not launch hidden Roblox for Self-Dump: {e}"))?;

    let temp_pids = Arc::new(Mutex::new(vec![spawn_pid]));
    let _window_keeper = HiddenWindowKeeper::start(temp_pids.clone());
    let mut target: Option<(u32, usize, usize, String)> = None;
    let boot_deadline = Instant::now() + CLEAN_BOOT_WAIT;
    let user_launched = || roblox::last_launched_pid() != pre_launch_pid;

    while Instant::now() < boot_deadline {
        if user_launched() {
            break;
        }
        let current_pids = win::pids_named(&[roblox::PLAYER_EXE]);
        let user_pid = roblox::last_launched_pid();
        {
            let mut g = temp_pids.lock().unwrap_or_else(|p| p.into_inner());
            for pid in &current_pids {
                if !before_pids.contains(pid) && Some(*pid) != user_pid && !g.contains(pid) {
                    g.push(*pid);
                }
            }
            for &pid in g.iter().rev() {
                if let (Some((base, size)), Some(bver)) = (
                    mem::module_info(pid, roblox::PLAYER_EXE),
                    mem::extract_build_version_from_pid(pid),
                ) {
                    target = Some((pid, base, size, bver));
                    break;
                }
            }
        }
        if target.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(80));
    }

    let result = if user_launched() {
        Err("Cancelled hidden Self-Dump because Roblox was launched.".into())
    } else if let Some((tpid, base, size, _bver)) = target {
        discover_with_settle_for_pid(tpid, base, size, &plan.version, true, &user_launched, on_status)
            .ok_or_else(|| format!("Self-Dumper could not find FFlagList in {}.", plan.version))
    } else {
        Err("Timed out waiting for hidden Roblox session to initialize FFlagList.".into())
    };

    // Stop window keeper and clean up temporary hidden Roblox process(es) BEFORE dropping _cfg_backup!
    drop(_window_keeper);
    let kill_list = temp_pids.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let user_pid_now = roblox::last_launched_pid();
    for pid in kill_list {
        if Some(pid) != user_pid_now {
            win::kill_pid(pid);
        }
    }
    drop(_cfg_backup);
    drop(_clean_guard);

    let (loaded, read_cnt) = result?;
    let msg = format!(
        "Self-Dumped {} FFlags ({read_cnt} defaults captured) for {}.",
        loaded.flags.len(),
        plan.version
    );
    log::line(LOG_CAT, &msg);
    Ok(msg)
}

/// On-demand entrypoint used by Console (`DISCOVER OFFSETS`) and Editor Refresh.
pub fn discover_live_with_store(store: &Settings, on_status: &dyn Fn(&str)) -> Result<String, String> {
    sync_update_and_self_dump(store, true, on_status)
}

/// Runs on-demand Self-Dumper discovery (live attach when Roblox is open, or update -> clean hidden launch when closed).
#[allow(dead_code)]
pub fn discover_live_now() -> Result<String, String> {
    let store = Settings::open(settings::Settings::default_path());
    sync_update_and_self_dump(&store, true, &|_| {})
}

/// Applies `flags` into every running `RobloxPlayerBeta.exe` whose build strictly aligns with loaded offsets.
pub fn apply_live_to_running(store: &Settings, flags: &Flags) -> LiveApplyReport {
    if CLEAN_DUMP_ACTIVE.load(Ordering::SeqCst) {
        return LiveApplyReport {
            message: "Clean Self-Dump active — skipping live memory writes.".into(),
            ..Default::default()
        };
    }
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
    if CLEAN_DUMP_ACTIVE.load(Ordering::SeqCst) {
        return Err("Clean Self-Dump active — waiting before reverting defaults.".into());
    }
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

    #[test]
    fn clean_dump_backup_and_guard_restore_clientapp_settings() {
        let dir = std::env::temp_dir().join(format!("muttstrap-cs-bak-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("existing.json");
        let missing = dir.join("missing.json");
        fs::write(&existing, br#"{"FFlagTest":"True"}"#).unwrap();

        {
            let _guard = CleanDumpGuard::enter();
            assert!(CLEAN_DUMP_ACTIVE.load(Ordering::SeqCst));
            let _bak = ClientSettingsBackup::capture_and_clear(vec![existing.clone(), missing.clone()]);
            assert_eq!(fs::read(&existing).unwrap(), b"{}");
            assert_eq!(fs::read(&missing).unwrap(), b"{}");
        }

        assert!(!CLEAN_DUMP_ACTIVE.load(Ordering::SeqCst));
        assert_eq!(fs::read(&existing).unwrap(), br#"{"FFlagTest":"True"}"#);
        assert!(!missing.exists(), "initially absent file must be removed on drop");
        let _ = fs::remove_dir_all(&dir);
    }
}
