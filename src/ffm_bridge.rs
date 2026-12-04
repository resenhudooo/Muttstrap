//! Read-only FFM (Roblox FFlag Manager) Companion Bridge.
//!
//! Strictly reads `%USERPROFILE%\.FFlagManager\` (never mutating any FFM file) and publishes a
//! forward-compatible peer heartbeat under `%LOCALAPPDATA%\FFM-Muttstrap-Bridge\muttstrap.json`.
use crate::fastflags::{self, Flags};
use crate::presets::is_stripped_flag;
use crate::settings::{self, Settings};
use crate::{roblox, version_profiles, win, AppWindow, Prefs, SettingsBridge};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use slint::ComponentHandle;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const FFM_MUTEX: &str = "FFlagManager_SingleInstance_Mutex";
pub const FFM_EXE: &str = "FFM.exe";
pub const MAX_META_BYTES: usize = 2 * 1024 * 1024;
/// FFM presets.json holds every saved preset (often 3+ MB); 2 MB made it read as empty.
pub const MAX_PRESETS_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_OFFSETS_BYTES: usize = 16 * 1024 * 1024;
pub const BRIDGE_DIR_NAME: &str = "FFM-Muttstrap-Bridge";
const STATUS_TTL: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlagMergeMode {
    #[default]
    FfmWins,
    MuttstrapWins,
    Off,
}

impl FlagMergeMode {
    pub fn from_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "muttstrap_wins" | "muttstrap" => Self::MuttstrapWins,
            "off" | "none" | "disabled" => Self::Off,
            _ => Self::FfmWins,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::FfmWins => "ffm_wins",
            Self::MuttstrapWins => "muttstrap_wins",
            Self::Off => "off",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlagOrigin {
    Muttstrap,
    Ffm,
    MergedFfmWon,
    MergedMuttstrapWon,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct MergedFlags {
    pub json_flags: Flags,
    pub live_flags: Flags,
    pub origins: HashMap<String, FlagOrigin>,
    pub ffm_merged_count: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct FfmSettingsSnapshot {
    pub auto_apply: bool,
    pub enforcement_mode: String,
    pub watchdog_interval: f64,
    pub enforce_all_flags: bool,
    pub auto_clear_json: bool,
    pub scheduled_apply_delay: u64,
    pub offset_discovery_enabled: bool,
    pub roblox_fix_mode: String,
    pub auto_launch_enabled: bool,
    pub fps_unlocker_enabled: bool,
    pub close_to_tray: bool,
    pub apply_sound_enabled: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FfmFlagEntry {
    pub name: String,
    pub value: String,
    pub flag_type: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FfmPreset {
    pub id: String,
    pub name: String,
    pub color: String,
    pub added_at: u64,
    pub flags: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FfmStatus {
    pub installed: bool,
    pub running: bool,
    pub dir: Option<PathBuf>,
    pub settings: FfmSettingsSnapshot,
    pub enabled_flag_count: usize,
    pub preset_count: usize,
    pub protocol_conflict: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerHeartbeat {
    pub schema_version: u32,
    pub app: String,
    pub version: String,
    pub pid: u32,
    pub running: bool,
    pub updated_at: u64,
    pub capabilities: Vec<String>,
    pub companion_mode: String,
    pub flag_merge_mode: String,
    pub yielding_live_memory: bool,
    pub yielding_fps_lock: bool,
    pub manages_protocol: bool,
    pub active_channel: String,
    pub active_profile_id: String,
    pub active_roblox_build: String,
    pub muttstrap_flags_path: String,
}

struct CachedStatus {
    at: Instant,
    status: FfmStatus,
}

static STATUS_CACHE: OnceLock<Mutex<Option<CachedStatus>>> = OnceLock::new();

fn status_cache() -> &'static Mutex<Option<CachedStatus>> {
    STATUS_CACHE.get_or_init(|| Mutex::new(None))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Real FFM data directory: `%USERPROFILE%\.FFlagManager`.
pub fn ffm_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join(".FFlagManager"))
}

/// Neutral shared bridge folder: `%LOCALAPPDATA%\FFM-Muttstrap-Bridge`.
pub fn bridge_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join(BRIDGE_DIR_NAME))
}

pub fn merge_mode(store: &Settings) -> FlagMergeMode {
    FlagMergeMode::from_str(&store.get_str(settings::FFM_MERGE_MODE_KEY, "ffm_wins"))
}

fn read_capped(path: &Path, cap: usize) -> Option<Vec<u8>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() as usize > cap {
        return None;
    }
    fs::read(path).ok()
}

fn value_to_flag_string(v: &Value) -> Option<String> {
    let s = match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    (!s.trim().is_empty()).then_some(s)
}

fn is_unsafe_sender_rate(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("senderrate") || lower.contains("sendrate")
}

/// Parses FFM's `%USERPROFILE%\.FFlagManager\settings.json` strictly read-only.
pub fn parse_settings(bytes: &[u8]) -> Option<FfmSettingsSnapshot> {
    if bytes.is_empty() || bytes.len() > MAX_META_BYTES {
        return None;
    }
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let val: Value = serde_json::from_slice(body).ok()?;
    if !val.is_object() {
        return None;
    }
    serde_json::from_value::<FfmSettingsSnapshot>(val).ok()
}

/// Parses FFM's `user_flags.json` (array of flag objects OR flat `{name: value}` map defensively).
/// Keeps only `enabled != false`, heals `DFlag*` -> `DFFlag*`, and strips unsafe `*SenderRate*` flags.
pub fn parse_user_flags(bytes: &[u8]) -> Vec<FfmFlagEntry> {
    if bytes.is_empty() || bytes.len() > MAX_META_BYTES {
        return Vec::new();
    }
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let Ok(val) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    match val {
        Value::Array(items) => {
            for item in items {
                let Some(obj) = item.as_object() else { continue };
                let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                if !enabled {
                    continue;
                }
                let Some(raw_name) = obj.get("name").and_then(Value::as_str) else { continue };
                let Some(value) = obj.get("value").and_then(value_to_flag_string) else { continue };
                let name = fastflags::normalize_flag_name(raw_name);
                if name.is_empty() || is_unsafe_sender_rate(&name) {
                    continue;
                }
                let flag_type = obj
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                out.push(FfmFlagEntry { name, value, flag_type, enabled: true });
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                let Some(value) = value_to_flag_string(&v) else { continue };
                let name = fastflags::normalize_flag_name(&k);
                if name.is_empty() || is_unsafe_sender_rate(&name) {
                    continue;
                }
                out.push(FfmFlagEntry {
                    name,
                    value,
                    flag_type: String::new(),
                    enabled: true,
                });
            }
        }
        _ => {}
    }
    out
}

/// Parses FFM's `presets.json` (array of preset objects with `flags` as array OR flat map).
pub fn parse_presets(bytes: &[u8]) -> Vec<FfmPreset> {
    if bytes.is_empty() || bytes.len() > MAX_PRESETS_BYTES {
        return Vec::new();
    }
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let Ok(Value::Array(items)) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (idx, item) in items.into_iter().enumerate() {
        let Some(obj) = item.as_object() else { continue };
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_owned();
        if name.is_empty() {
            continue;
        }
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("ffm-preset-{idx}"));
        let color = obj
            .get("color")
            .and_then(Value::as_str)
            .filter(|s| s.starts_with('#') && (s.len() == 7 || s.len() == 4))
            .unwrap_or("#00d4aa")
            .to_owned();
        let added_at = obj
            .get("added_at")
            .and_then(Value::as_f64)
            .map(|n| n.max(0.0) as u64)
            .unwrap_or(0);
        let mut flags = Vec::new();
        if let Some(raw_flags) = obj.get("flags") {
            match raw_flags {
                Value::Array(arr) => {
                    for entry in arr {
                        let Some(fo) = entry.as_object() else { continue };
                        if !fo.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
                            continue;
                        }
                        let Some(rk) = fo.get("name").and_then(Value::as_str) else { continue };
                        let Some(rv) = fo.get("value").and_then(value_to_flag_string) else { continue };
                        let norm = fastflags::normalize_flag_name(rk);
                        if !norm.is_empty() && !is_stripped_flag(&norm) {
                            flags.push((norm, rv));
                        }
                    }
                }
                Value::Object(map) => {
                    for (rk, rv) in map {
                        let Some(val) = value_to_flag_string(rv) else { continue };
                        let norm = fastflags::normalize_flag_name(rk);
                        if !norm.is_empty() && !is_stripped_flag(&norm) {
                            flags.push((norm, val));
                        }
                    }
                }
                _ => {}
            }
        }
        if !flags.is_empty() {
            out.push(FfmPreset { id, name, color, added_at, flags });
        }
    }
    out
}

pub fn load_enabled_user_flags() -> Vec<FfmFlagEntry> {
    let Some(dir) = ffm_dir() else { return Vec::new() };
    let Some(bytes) = read_capped(&dir.join("user_flags.json"), MAX_META_BYTES) else {
        return Vec::new();
    };
    parse_user_flags(&bytes)
}

pub fn load_live_presets() -> Vec<FfmPreset> {
    let Some(dir) = ffm_dir() else { return Vec::new() };
    let Some(bytes) = read_capped(&dir.join("presets.json"), MAX_PRESETS_BYTES) else {
        return Vec::new();
    };
    parse_presets(&bytes)
}

/// Live detection of FFM via Win32 single-instance mutex + process list fallback.
pub fn is_ffm_running() -> bool {
    if win::mutex_exists(FFM_MUTEX) {
        return true;
    }
    if let Some(bdir) = bridge_dir() {
        if read_peer_ffm_from(&bdir).is_some_and(|p| p.running) {
            return true;
        }
    }
    win::any_running(&[FFM_EXE])
}

pub fn probe_status_in(dir: Option<PathBuf>, running: bool, store: &Settings) -> FfmStatus {
    let installed = dir.as_ref().is_some_and(|d| d.is_dir());
    let settings_snap = dir
        .as_ref()
        .and_then(|d| read_capped(&d.join("settings.json"), MAX_META_BYTES))
        .and_then(|b| parse_settings(&b))
        .unwrap_or_default();
    let enabled_flag_count = dir
        .as_ref()
        .and_then(|d| read_capped(&d.join("user_flags.json"), MAX_META_BYTES))
        .map_or(0, |b| parse_user_flags(&b).len());
    let preset_count = dir
        .as_ref()
        .and_then(|d| read_capped(&d.join("presets.json"), MAX_PRESETS_BYTES))
        .map_or(0, |b| parse_presets(&b).len());
    let ffm_claims_proto = installed
        && (settings_snap.auto_launch_enabled
            || settings_snap.roblox_fix_mode.eq_ignore_ascii_case("bootstrapper"));
    let protocol_conflict = store.switch(settings::FFM_COMPANION)
        && ffm_claims_proto
        && store.switch(settings::PROTOCOL_INTERCEPTION);
    FfmStatus {
        installed,
        running,
        dir: installed.then_some(dir).flatten(),
        settings: settings_snap,
        enabled_flag_count,
        preset_count,
        protocol_conflict,
    }
}

pub fn refresh_status(store: &Settings) -> FfmStatus {
    let st = probe_status_in(ffm_dir(), is_ffm_running(), store);
    *status_cache().lock().unwrap_or_else(|p| p.into_inner()) = Some(CachedStatus {
        at: Instant::now(),
        status: st.clone(),
    });
    st
}

pub fn status(store: &Settings) -> FfmStatus {
    {
        let guard = status_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(c) = guard.as_ref() {
            if c.at.elapsed() < STATUS_TTL {
                return c.status.clone();
            }
        }
    }
    refresh_status(store)
}

pub fn write_peer_file(path: &Path, payload: &PeerHeartbeat) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(payload).map_err(io::Error::other)?;
    settings::write_atomic(path, &bytes)
}

pub fn read_peer_ffm_from(dir: &Path) -> Option<PeerHeartbeat> {
    let bytes = read_capped(&dir.join("ffm.json"), MAX_META_BYTES)?;
    let peer: PeerHeartbeat = serde_json::from_slice(&bytes).ok()?;
    if peer.schema_version < 1 || peer.pid == 0 || !win::is_pid_alive(peer.pid) {
        return None;
    }
    Some(peer)
}

pub fn publish_heartbeat(store: &Settings, running: bool) {
    let Some(dir) = bridge_dir() else { return };
    let st = status(store);
    let app_dir = settings::app_dir();
    let profiles = version_profiles::ProfilesState::load(&version_profiles::state_path(&app_dir));
    let active_channel = profiles
        .resolve_profile(None)
        .map(|p| p.channel.clone())
        .unwrap_or_else(|_| "LIVE".into());
    let active_build = roblox::find_player()
        .and_then(|p| p.parent()?.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let payload = PeerHeartbeat {
        schema_version: 1,
        app: "muttstrap".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        pid: std::process::id(),
        running,
        updated_at: unix_now(),
        capabilities: vec![
            "bootstrapper".into(),
            "mods".into(),
            "discord_rpc".into(),
            "accounts".into(),
            "splash".into(),
            "tray".into(),
            "live_flags_layer2".into(),
            "studio".into(),
        ],
        companion_mode: if store.switch(settings::FFM_COMPANION) {
            "companion_split_merge".into()
        } else {
            "independent".into()
        },
        flag_merge_mode: merge_mode(store).as_str().into(),
        yielding_live_memory: should_yield_live_memory(store, &st),
        yielding_fps_lock: should_yield_gbs(store, &st),
        manages_protocol: store.switch(settings::PROTOCOL_INTERCEPTION),
        active_channel,
        active_profile_id: profiles.active_profile_id,
        active_roblox_build: active_build,
        muttstrap_flags_path: fastflags::user_flags_path().to_string_lossy().into_owned(),
    };
    let _ = write_peer_file(&dir.join("muttstrap.json"), &payload);
}

// ---- Option B Flag Merge & Zero-Conflict Coordination Guards ----

/// Combines Muttstrap's base flag set with enabled FFM `user_flags.json` entries according to `mode`.
/// - Collisions match case-insensitively on `clean_flag_name(key)`.
/// - Bare unprefixed FFM entries keep Muttstrap's valid prefix on collision; standalone bare entries
///   are kept in `live_flags` and dropped from `json_flags` (since `ClientAppSettings.json` needs prefixes).
/// - `FPS_FLAGS` are always stripped from `json_flags`, and also stripped from `live_flags` when `strip_live_fps` is true.
pub fn merge_with_ffm(
    base: &Flags,
    ffm_entries: &[FfmFlagEntry],
    mode: FlagMergeMode,
    strip_live_fps: bool,
) -> MergedFlags {
    let mut json_flags = base.clone();
    let mut live_flags = base.clone();
    let mut origins: HashMap<String, FlagOrigin> = base
        .keys()
        .map(|k| (k.clone(), FlagOrigin::Muttstrap))
        .collect();
    let mut clean_index: HashMap<String, String> = base
        .iter()
        .map(|(upper, (raw, _))| (fastflags::clean_flag_name(raw).to_ascii_uppercase(), upper.clone()))
        .collect();
    let mut ffm_merged_count = 0usize;

    if mode != FlagMergeMode::Off {
        for entry in ffm_entries {
            if !entry.enabled || entry.value.trim().is_empty() {
                continue;
            }
            let norm = fastflags::normalize_flag_name(&entry.name);
            if norm.is_empty() || is_unsafe_sender_rate(&norm) {
                continue;
            }
            let clean_upper = fastflags::clean_flag_name(&norm).to_ascii_uppercase();
            let is_fps = fastflags::is_fps_flag(&norm);

            if let Some(existing_upper) = clean_index.get(&clean_upper).cloned() {
                let existing_raw = base
                    .get(&existing_upper)
                    .map(|(r, _)| r.clone())
                    .unwrap_or_else(|| norm.clone());
                match mode {
                    FlagMergeMode::FfmWins => {
                        let chosen_name = if fastflags::has_valid_prefix(&norm) {
                            norm.clone()
                        } else {
                            existing_raw
                        };
                        let chosen_upper = chosen_name.to_ascii_uppercase();
                        if chosen_upper != existing_upper {
                            json_flags.remove(&existing_upper);
                            live_flags.remove(&existing_upper);
                            origins.remove(&existing_upper);
                            clean_index.insert(clean_upper, chosen_upper.clone());
                        }
                        let added_json = !is_fps && fastflags::has_valid_prefix(&chosen_name);
                        let added_live = !(strip_live_fps && is_fps);
                        if added_json {
                            fastflags::put(&mut json_flags, &chosen_name, entry.value.clone());
                        }
                        if added_live {
                            fastflags::put(&mut live_flags, &chosen_name, entry.value.clone());
                        }
                        if added_json || added_live {
                            origins.insert(chosen_upper, FlagOrigin::MergedFfmWon);
                            ffm_merged_count += 1;
                        }
                    }
                    FlagMergeMode::MuttstrapWins => {
                        origins.insert(existing_upper, FlagOrigin::MergedMuttstrapWon);
                    }
                    FlagMergeMode::Off => {}
                }
            } else {
                let upper = norm.to_ascii_uppercase();
                let added_live = !(strip_live_fps && is_fps);
                let added_json = !is_fps && fastflags::has_valid_prefix(&norm);
                if added_live {
                    fastflags::put(&mut live_flags, &norm, entry.value.clone());
                }
                if added_json {
                    fastflags::put(&mut json_flags, &norm, entry.value.clone());
                }
                if added_live || added_json {
                    clean_index.insert(clean_upper, upper.clone());
                    origins.insert(upper, FlagOrigin::Ffm);
                    ffm_merged_count += 1;
                }
            }
        }
    }

    // Enforce JSON FPS stripping unconditionally and optional live FPS stripping.
    json_flags.retain(|_, (name, _)| !fastflags::is_fps_flag(name));
    if strip_live_fps {
        live_flags.retain(|_, (name, _)| !fastflags::is_fps_flag(name));
    }

    MergedFlags {
        json_flags,
        live_flags,
        origins,
        ffm_merged_count,
    }
}

pub fn ffm_claims_protocol(st: &FfmStatus) -> bool {
    st.installed
        && (st.settings.auto_launch_enabled
            || st.settings.roblox_fix_mode.eq_ignore_ascii_case("bootstrapper"))
}

pub fn should_yield_live_memory(store: &Settings, st: &FfmStatus) -> bool {
    store.switch(settings::PRIMARY_INJECTOR_FFM)
        || (st.running && store.switch(settings::FFM_COMPANION) && !store.switch(settings::FFM_FORCE_LIVE))
}

pub fn should_skip_startup_json(store: &Settings, st: &FfmStatus) -> bool {
    store.switch(settings::PRIMARY_INJECTOR_FFM)
        || (st.running && store.switch(settings::FFM_COMPANION) && st.settings.scheduled_apply_delay > 0)
}

pub fn should_yield_gbs(store: &Settings, st: &FfmStatus) -> bool {
    st.running && store.switch(settings::FFM_COMPANION) && st.settings.fps_unlocker_enabled
}

pub fn has_protocol_conflict(store: &Settings, st: &FfmStatus) -> bool {
    store.switch(settings::FFM_COMPANION)
        && ffm_claims_protocol(st)
        && store.switch(settings::PROTOCOL_INTERCEPTION)
}

// ---- Primary Injector & Background FFM Conflict Popup ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FfmConflictKind {
    /// No popup needed (FFM is not running or user chose "Ignore for this session").
    None,
    /// FFM is running and FFM is set as Primary FastFlag Injector -> remind user to edit/clear in FFM.
    FfmIsPrimary,
    /// FFM is running and Muttstrap is Primary FastFlag Injector -> offer Close FFM / Keep FFM / Ignore.
    MuttstrapIsPrimaryFfmRunning,
}

impl FfmConflictKind {
    pub fn dialog_mode(self) -> i32 {
        match self {
            Self::None => 0,
            Self::FfmIsPrimary => 1,
            Self::MuttstrapIsPrimaryFfmRunning => 2,
        }
    }
}

static CONFLICT_SUPPRESSED: AtomicBool = AtomicBool::new(false);

pub fn is_conflict_suppressed() -> bool {
    CONFLICT_SUPPRESSED.load(Ordering::SeqCst)
}

pub fn set_conflict_suppressed(suppressed: bool) {
    CONFLICT_SUPPRESSED.store(suppressed, Ordering::SeqCst);
}

/// Pure decision matrix for background FFM conflict prompts (`ffm_running x primary_injector_ffm x suppressed`).
pub fn conflict_prompt_kind(
    ffm_running: bool,
    primary_injector_ffm: bool,
    suppressed_for_session: bool,
) -> FfmConflictKind {
    if !ffm_running || suppressed_for_session {
        return FfmConflictKind::None;
    }
    if primary_injector_ffm {
        FfmConflictKind::FfmIsPrimary
    } else {
        FfmConflictKind::MuttstrapIsPrimaryFfmRunning
    }
}

/// Gracefully closes `FFM.exe` first via `win::close_processes`, then force-closes if still alive.
/// Returns `true` when FFM is confirmed exited.
pub fn close_ffm_process() -> bool {
    if !is_ffm_running() {
        return true;
    }
    win::close_processes(&[FFM_EXE], false);
    let grace = Instant::now() + Duration::from_millis(1800);
    while Instant::now() < grace {
        if !is_ffm_running() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    win::close_processes(&[FFM_EXE], true);
    let force_wait = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < force_wait {
        if !is_ffm_running() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    !is_ffm_running()
}

/// Opens the FFM conflict dialog in Slint for an already-computed [`FfmConflictKind`].
pub fn open_conflict_dialog(app: &AppWindow, kind: FfmConflictKind, context: &str) {
    let sb = app.global::<SettingsBridge>();
    sb.set_ffm_conflict_mode(kind.dialog_mode());
    sb.set_ffm_conflict_context(context.into());
    sb.set_ffm_conflict_status("".into());
    sb.set_ffm_conflict_busy(false);
}

/// Evaluates live FFM status against `PRIMARY_INJECTOR_FFM` and opens the conflict popup if needed.
/// Intended for Wave 2 hookups on startup (after onboarding), FastFlag Editor/Presets edits, and pre-launch.
pub fn maybe_prompt_conflict(app: &AppWindow, store: &Settings, context: &str) -> FfmConflictKind {
    let running = if cfg!(test) { false } else { is_ffm_running() };
    let kind = conflict_prompt_kind(
        running,
        store.switch(settings::PRIMARY_INJECTOR_FFM),
        is_conflict_suppressed(),
    );
    if kind != FfmConflictKind::None {
        open_conflict_dialog(app, kind, context);
    }
    kind
}

/// Wires the FFM Conflict Dialog buttons (`OK / Got it`, `Switch primary to Muttstrap`,
/// `Close FFM now`, `Keep FFM as primary`, `Ignore for this session`).
/// Wave 2 calls `ffm_bridge::wire_conflict_dialog(&app, &store)` in `src/main.rs` and mounts
/// `FfmConflictDialog` in `ui/app.slint`.
pub fn wire_conflict_dialog(app: &AppWindow, store: &Arc<Settings>) {
    let sb = app.global::<SettingsBridge>();
    {
        let weak = app.as_weak();
        sb.on_ffm_conflict_dismiss(move || {
            if let Some(a) = weak.upgrade() {
                let sb = a.global::<SettingsBridge>();
                sb.set_ffm_conflict_mode(0);
                sb.set_ffm_conflict_status("".into());
            }
        });
    }
    {
        let weak = app.as_weak();
        let store_s = store.clone();
        sb.on_ffm_conflict_switch_muttstrap(move || {
            let Some(a) = weak.upgrade() else { return };
            a.global::<Prefs>().set_primary_injector_ffm(false);
            store_s.set(settings::PRIMARY_INJECTOR_FFM.0, Value::Bool(false));
            let _ = store_s.save();
            if !cfg!(test) {
                publish_heartbeat(&store_s, true);
            }
            crate::log::line("FFM", "Switched Primary FastFlag Injector to Muttstrap.");
            let sb = a.global::<SettingsBridge>();
            sb.invoke_refresh_ffm_companion();
            if !cfg!(test) && is_ffm_running() {
                sb.set_ffm_conflict_mode(FfmConflictKind::MuttstrapIsPrimaryFfmRunning.dialog_mode());
                sb.set_ffm_conflict_status(
                    "Primary injector switched to Muttstrap. Close FFM now or ignore for this session.".into(),
                );
            } else {
                sb.set_ffm_conflict_mode(0);
                sb.set_ffm_conflict_status("".into());
            }
        });
    }
    {
        let weak = app.as_weak();
        let store_k = store.clone();
        sb.on_ffm_conflict_keep_ffm(move || {
            let Some(a) = weak.upgrade() else { return };
            a.global::<Prefs>().set_primary_injector_ffm(true);
            store_k.set(settings::PRIMARY_INJECTOR_FFM.0, Value::Bool(true));
            let _ = store_k.save();
            if !cfg!(test) {
                publish_heartbeat(&store_k, true);
            }
            crate::log::line("FFM", "Kept FFM as Primary FastFlag Injector.");
            let sb = a.global::<SettingsBridge>();
            sb.set_ffm_conflict_mode(0);
            sb.set_ffm_conflict_status("".into());
            sb.invoke_refresh_ffm_companion();
        });
    }
    {
        let weak = app.as_weak();
        sb.on_ffm_conflict_ignore_session(move || {
            set_conflict_suppressed(true);
            crate::log::line("FFM", "Suppressed background FFM conflict warnings for this session.");
            if let Some(a) = weak.upgrade() {
                let sb = a.global::<SettingsBridge>();
                sb.set_ffm_conflict_mode(0);
                sb.set_ffm_conflict_status("".into());
            }
        });
    }
    {
        let weak = app.as_weak();
        let store_c = store.clone();
        sb.on_ffm_conflict_close_ffm(move || {
            let Some(a) = weak.upgrade() else { return };
            let sb = a.global::<SettingsBridge>();
            if sb.get_ffm_conflict_busy() {
                return;
            }
            sb.set_ffm_conflict_busy(true);
            sb.set_ffm_conflict_status("Closing FFM.exe...".into());
            let weak_bg = weak.clone();
            let store_bg = store_c.clone();
            std::thread::spawn(move || {
                let closed = close_ffm_process();
                let _ = refresh_status(&store_bg);
                let _ = weak_bg.upgrade_in_event_loop(move |a| {
                    let sb = a.global::<SettingsBridge>();
                    sb.set_ffm_conflict_busy(false);
                    sb.invoke_refresh_ffm_companion();
                    if closed {
                        crate::log::line("FFM", "Closed background FFM.exe process.");
                        sb.set_ffm_conflict_mode(0);
                        sb.set_ffm_conflict_status("".into());
                    } else {
                        crate::log::line("FFM", "Failed to close FFM.exe (may be elevated as Administrator).");
                        sb.set_ffm_conflict_status(
                            "Could not close FFM.exe automatically (it may be running as Administrator). Close FFM manually or choose Keep FFM as primary.".into(),
                        );
                    }
                });
            });
        });
    }
}

/// Concise Companion status note appended to Console's live engine banner when FFM is present.
pub fn console_banner_note(store: &Settings) -> Option<String> {
    if !store.switch(settings::FFM_COMPANION) && !store.switch(settings::PRIMARY_INJECTOR_FFM) {
        return None;
    }
    let st = status(store);
    if !st.installed && !store.switch(settings::PRIMARY_INJECTOR_FFM) {
        return None;
    }
    let primary_tag = if store.switch(settings::PRIMARY_INJECTOR_FFM) {
        "Primary: FFM"
    } else {
        "Primary: Muttstrap"
    };
    if st.running {
        let mode = if st.settings.enforcement_mode.is_empty() {
            "active"
        } else {
            st.settings.enforcement_mode.as_str()
        };
        let yield_msg = if should_yield_live_memory(store, &st) {
            "Live Memory Yielded"
        } else {
            "Force Override ON"
        };
        Some(format!(
            "FFM Active ({mode}) • {primary_tag} • {yield_msg} • {} FFM flag(s)",
            st.enabled_flag_count
        ))
    } else {
        Some(format!(
            "FFM Detected (Idle) • {primary_tag} • {} FFM flag(s) • {} preset(s)",
            st.enabled_flag_count, st.preset_count
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_presets_reads_preset_files_over_two_megabytes() {
        // FFM's presets.json is often 3+ MB; the 2 MB metadata cap made every preset disappear
        let pad = "x".repeat(MAX_META_BYTES);
        let raw = format!(r#"[{{"name":"Big","notes":"{pad}","flags":[{{"name":"FFlagX","value":"True","enabled":true}}]}}]"#);
        assert_eq!(parse_presets(raw.as_bytes()).len(), 1);
    }

    #[test]
    fn ffm_parsers_handle_array_and_flat_formats_and_bom() {
        let settings = parse_settings(
            b"\xEF\xBB\xBF{\"enforcement_mode\":\"turbo\",\"fps_unlocker_enabled\":true,\"scheduled_apply_delay\":5,\"auto_launch_enabled\":true}",
        )
        .expect("settings should parse");
        assert_eq!(settings.enforcement_mode, "turbo");
        assert!(settings.fps_unlocker_enabled);
        assert_eq!(settings.scheduled_apply_delay, 5);
        assert!(settings.auto_launch_enabled);

        let flags = parse_user_flags(
            br#"[
            {"name":"DFlagDebugSkyGray","value":"True","type":"bool","enabled":true},
            {"name":"FFlagDisabledOne","value":"True","type":"bool","enabled":false},
            {"name":"DFIntDataSenderRate","value":"1","type":"int","enabled":true}
        ]"#,
        );
        assert_eq!(flags.len(), 1);
        assert_eq!(flags[0].name, "DFFlagDebugSkyGray");
        assert_eq!(flags[0].value, "True");

        let flat_flags = parse_user_flags(br#"{"FFlagDebugDisplayFPS":true,"FIntCustom":42}"#);
        assert_eq!(flat_flags.len(), 2);

        let presets = parse_presets(
            br##"[{"id":"p1","name":"Net","color":"#ff6fb5","added_at":1700000000,"flags":[{"name":"FFlagDebugSkyGray","value":"True","type":"bool"},{"name":"DFIntDataSenderRate","value":"1","type":"int"}]}]"##,
        );
        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].name, "Net");
        assert_eq!(presets[0].flags, vec![("FFlagDebugSkyGray".into(), "True".into())]);
    }

    #[test]
    fn ffm_parsers_reject_oversized_and_malformed_json() {
        assert!(parse_settings(b"{bad json").is_none());
        assert!(parse_settings(&vec![b' '; MAX_META_BYTES + 1]).is_none());
        assert!(parse_user_flags(&vec![b' '; MAX_META_BYTES + 1]).is_empty());
        assert!(parse_presets(b"12345").is_empty());
    }

    #[test]
    fn peer_heartbeat_roundtrip_and_ignores_dead_pid() {
        let tmp = std::env::temp_dir().join(format!("muttstrap_peer_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let dead = PeerHeartbeat {
            schema_version: 1,
            app: "ffm".into(),
            pid: 999_999_999,
            running: true,
            ..Default::default()
        };
        write_peer_file(&tmp.join("ffm.json"), &dead).unwrap();
        assert!(read_peer_ffm_from(&tmp).is_none());

        let live = PeerHeartbeat {
            schema_version: 1,
            app: "ffm".into(),
            pid: std::process::id(),
            running: true,
            ..Default::default()
        };
        write_peer_file(&tmp.join("ffm.json"), &live).unwrap();
        assert_eq!(read_peer_ffm_from(&tmp).unwrap().pid, std::process::id());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn win_liveness_helpers_detect_current_pid_and_named_mutex() {
        assert!(crate::win::is_pid_alive(std::process::id()));
        assert!(!crate::win::is_pid_alive(0));
        assert!(!crate::win::is_pid_alive(999_999_999));

        let m = format!("Local\\muttstrap-ffm-bridge-test-m-{}", std::process::id());
        let e = format!("Local\\muttstrap-ffm-bridge-test-e-{}", std::process::id());
        assert!(!crate::win::mutex_exists(&m));
        let lock = crate::win::hold_named_lock(&m, &e).unwrap();
        assert!(crate::win::mutex_exists(&m));
        drop(lock);
        assert!(!crate::win::mutex_exists(&m));
    }

    #[test]
    fn merge_filters_disabled_sender_rate_and_bare_json_keys() {
        let mut base = Flags::new();
        fastflags::put(&mut base, "FFlagDebugSkyGray", "False");
        fastflags::put(&mut base, "FIntOnlyLocal", "10");

        let entries = vec![
            FfmFlagEntry { name: "DebugSkyGray".into(), value: "True".into(), flag_type: "bool".into(), enabled: true },
            FfmFlagEntry { name: "BareOnlyFlag".into(), value: "1".into(), flag_type: "int".into(), enabled: true },
            FfmFlagEntry { name: "DFIntTaskSchedulerTargetFps".into(), value: "240".into(), flag_type: "int".into(), enabled: true },
            FfmFlagEntry { name: "FFlagFromFfm".into(), value: "True".into(), flag_type: "bool".into(), enabled: true },
        ];
        let merged = merge_with_ffm(&base, &entries, FlagMergeMode::FfmWins, true);
        // Colliding bare FFM name keeps Muttstrap's valid prefix in json_flags with FFM's value
        assert_eq!(merged.json_flags.get("FFLAGDEBUGSKYGRAY").map(|(_, v)| v.as_str()), Some("True"));
        assert_eq!(merged.origins.get("FFLAGDEBUGSKYGRAY"), Some(&FlagOrigin::MergedFfmWon));
        // Purely bare unprefixed FFM key is dropped from json_flags, kept in live_flags
        assert!(!merged.json_flags.contains_key("BAREONLYFLAG"));
        assert!(merged.live_flags.contains_key("BAREONLYFLAG"));
        // FPS flag stripped from json_flags always, and stripped from live_flags when strip_live_fps == true
        assert!(!merged.json_flags.contains_key("DFINTTASKSCHEDULERTARGETFPS"));
        assert!(!merged.live_flags.contains_key("DFINTTASKSCHEDULERTARGETFPS"));
        assert_eq!(merged.json_flags.get("FFLAGFROMFFM").map(|(_, v)| v.as_str()), Some("True"));
        assert_eq!(merged.origins.get("FFLAGFROMFFM"), Some(&FlagOrigin::Ffm));
    }

    #[test]
    fn scheduled_delay_and_gbs_and_live_yield_guards() {
        let store = Settings::open(std::env::temp_dir().join("muttstrap_guard_test_nonexistent.json"));
        let mut st = FfmStatus {
            installed: true,
            running: true,
            settings: FfmSettingsSnapshot {
                scheduled_apply_delay: 5,
                fps_unlocker_enabled: true,
                auto_launch_enabled: true,
                ..Default::default()
            },
            protocol_conflict: true,
            ..Default::default()
        };
        assert!(should_yield_live_memory(&store, &st));
        assert!(should_skip_startup_json(&store, &st));
        assert!(should_yield_gbs(&store, &st));
        assert!(has_protocol_conflict(&store, &st));

        store.set(settings::FFM_FORCE_LIVE.0, Value::Bool(true));
        assert!(!should_yield_live_memory(&store, &st));

        st.running = false;
        assert!(!should_yield_live_memory(&store, &st));
        assert!(!should_skip_startup_json(&store, &st));
        assert!(!should_yield_gbs(&store, &st));
        assert!(has_protocol_conflict(&store, &st));

        // Explicit PRIMARY_INJECTOR_FFM = true yields startup JSON & live memory even when FFM is idle or delay == 0
        store.set(settings::PRIMARY_INJECTOR_FFM.0, Value::Bool(true));
        st.settings.scheduled_apply_delay = 0;
        assert!(should_yield_live_memory(&store, &st));
        assert!(should_skip_startup_json(&store, &st));
    }

    #[test]
    fn conflict_prompt_kind_covers_full_decision_matrix() {
        // FFM not running -> always None
        assert_eq!(conflict_prompt_kind(false, false, false), FfmConflictKind::None);
        assert_eq!(conflict_prompt_kind(false, true, false), FfmConflictKind::None);
        assert_eq!(conflict_prompt_kind(false, false, true), FfmConflictKind::None);
        assert_eq!(conflict_prompt_kind(false, true, true), FfmConflictKind::None);

        // Suppressed for session -> always None
        assert_eq!(conflict_prompt_kind(true, false, true), FfmConflictKind::None);
        assert_eq!(conflict_prompt_kind(true, true, true), FfmConflictKind::None);

        // Running & not suppressed -> FfmIsPrimary vs MuttstrapIsPrimaryFfmRunning
        assert_eq!(conflict_prompt_kind(true, true, false), FfmConflictKind::FfmIsPrimary);
        assert_eq!(conflict_prompt_kind(true, false, false), FfmConflictKind::MuttstrapIsPrimaryFfmRunning);
    }

    #[test]
    fn wire_conflict_dialog_buttons_update_settings_and_suppression() {
        i_slint_backend_testing::init_no_event_loop();
        set_conflict_suppressed(false);
        let p = std::env::temp_dir().join(format!("muttstrap-ffm-conflict-{}.json", std::process::id()));
        let _ = fs::remove_file(&p);
        let store = Arc::new(Settings::open(p.clone()));
        let app = AppWindow::new().unwrap();
        wire_conflict_dialog(&app, &store);

        let sb = app.global::<SettingsBridge>();
        open_conflict_dialog(&app, FfmConflictKind::MuttstrapIsPrimaryFfmRunning, "Startup");
        assert_eq!(sb.get_ffm_conflict_mode(), 2);
        assert_eq!(sb.get_ffm_conflict_context(), "Startup");

        // Keep FFM as primary -> sets PRIMARY_INJECTOR_FFM = true & closes dialog
        sb.invoke_ffm_conflict_keep_ffm();
        assert_eq!(sb.get_ffm_conflict_mode(), 0);
        assert!(store.switch(settings::PRIMARY_INJECTOR_FFM));
        assert!(app.global::<Prefs>().get_primary_injector_ffm());

        // Switch primary back to Muttstrap -> sets PRIMARY_INJECTOR_FFM = false
        open_conflict_dialog(&app, FfmConflictKind::FfmIsPrimary, "Editor");
        assert_eq!(sb.get_ffm_conflict_mode(), 1);
        sb.invoke_ffm_conflict_switch_muttstrap();
        assert!(!store.switch(settings::PRIMARY_INJECTOR_FFM));
        assert!(!app.global::<Prefs>().get_primary_injector_ffm());

        // Ignore for this session -> suppresses further prompts & closes dialog
        open_conflict_dialog(&app, FfmConflictKind::MuttstrapIsPrimaryFfmRunning, "Launch");
        sb.invoke_ffm_conflict_ignore_session();
        assert_eq!(sb.get_ffm_conflict_mode(), 0);
        assert!(is_conflict_suppressed());

        set_conflict_suppressed(false);
        let _ = fs::remove_file(&p);
    }
}
