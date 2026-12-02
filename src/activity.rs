//! ActivityWatcher: tails `%LOCALAPPDATA%\Roblox\logs\*Player*.log` with shared read/write/delete
//! (`0x7`), parses join/teleport/UDMUX/disconnect/BloxstrapRPC events, drives native Discord Rich
//! Presence, handles `leaveUGCGameInternal` close-on-app, Auto-Rejoin, and server location lookup.
use crate::custom_integrations::RunningIntegrations;
use crate::discord_rpc::{self, PresenceBuildInput, PresencePayload, ServerKind};
use crate::integrations::{self, Integrations};
use crate::settings::Settings;
use crate::{links, log, roblox, stream_mode, tray, win};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::net::Ipv4Addr;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LOG_CAT: &str = "Activity";
/// `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`
const SHARE_ALL: u32 = 0x7;
const LOG_DISCOVERY_TRIES: usize = 60;
const LOG_LOOKBACK_SECS: u64 = 20;
const RPC_RATE_LIMIT: Duration = Duration::from_secs(1);
const MAX_LAUNCH_DATA_LEN: usize = 200;
const MAX_RPC_TEXT_LEN: usize = 128;
const THUMBNAIL_CACHE_CAP: usize = 20;

#[derive(Clone, Debug, PartialEq)]
pub enum RpcCommand {
    SetLaunchData(String),
    SetRichPresence(RichPresencePatch),
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RichPresenceImagePatch {
    pub asset_id: Option<u64>,
    pub hover_text: Option<String>,
    pub clear: bool,
    pub reset: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RichPresencePatch {
    pub details: Option<String>,
    pub state: Option<String>,
    #[serde(rename = "timeStart")]
    pub time_start: Option<u64>,
    #[serde(rename = "timeEnd")]
    pub time_end: Option<u64>,
    pub small_image: Option<RichPresenceImagePatch>,
    pub large_image: Option<RichPresenceImagePatch>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LogEvent {
    Joining {
        job_id: String,
        place_id: i64,
        machine_address: String,
    },
    UniverseLoaded {
        universe_id: i64,
        user_id: i64,
    },
    UdmuxIp {
        udmux_ip: String,
        rcc_ip: String,
    },
    Joined,
    PrivateServer {
        access_code: String,
    },
    ReservedTeleport,
    Teleport,
    LeftToDesktopApp,
    Disconnected {
        reason: String,
    },
    BloxstrapRpc(RpcCommand),
    FlagsLoaded,
}

/// Strips an optional Roblox log timestamp prefix (`2026-... [FLog::...]`) so both full lines
/// and raw `[FLog::...]` fragments parse consistently.
fn strip_log_prefix(line: &str) -> &str {
    let trimmed = line.trim();
    if trimmed.starts_with('[') {
        return trimmed;
    }
    if let Some(idx) = trimmed.find("[FLog::") {
        return &trimmed[idx..];
    }
    if let Some(idx) = trimmed.find(' ') {
        return trimmed[idx + 1..].trim_start();
    }
    trimmed
}

fn extract_digits_after<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    let pos = s.find(key)?;
    let rest = &s[pos + key.len()..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let digits = &rest[..end];
    (!digits.is_empty()).then_some(digits)
}

fn extract_json_string_field<'a>(s: &'a str, field: &str) -> Option<&'a str> {
    let needle = format!("\"{field}\":\"");
    let pos = s.find(&needle)?;
    let rest = &s[pos + needle.len()..];
    let end = rest.find('"')?;
    let val = &rest[..end];
    (!val.is_empty()).then_some(val)
}

/// Pure Roblox Player log line parser (never panics).
pub fn parse_log_line(line: &str) -> Option<LogEvent> {
    let msg = strip_log_prefix(line);
    if msg.is_empty() {
        return None;
    }

    if msg.starts_with("[FLog::SingleSurfaceApp] leaveUGCGameInternal")
        || msg.contains("leaveUGCGameInternal")
    {
        return Some(LogEvent::LeftToDesktopApp);
    }

    if let Some(rest) = msg.strip_prefix("[FLog::Output] ! Joining game '")
        .or_else(|| msg.split_once("! Joining game '").map(|(_, r)| r))
    {
        let (job_id, after_job) = rest.split_once('\'')?;
        let after_place = after_job.trim_start().strip_prefix("place ")?;
        let (place_str, after_id) = after_place.split_once(" at ")?;
        let place_id = place_str.trim().parse::<i64>().ok()?;
        let machine_address = after_id.split_whitespace().next()?.trim().to_owned();
        if job_id.is_empty() || machine_address.is_empty() {
            return None;
        }
        return Some(LogEvent::Joining {
            job_id: job_id.to_owned(),
            place_id,
            machine_address,
        });
    }

    if msg.contains("[FLog::GameJoinLoadTime] Report game_join_loadtime:") {
        let universe_id = extract_digits_after(msg, "universeid:")?.parse::<i64>().ok()?;
        let user_id = extract_digits_after(msg, "userid:")?.parse::<i64>().ok()?;
        return Some(LogEvent::UniverseLoaded { universe_id, user_id });
    }

    if let Some(rest) = msg
        .strip_prefix("[FLog::Network] UDMUX Address = ")
        .or_else(|| msg.split_once("UDMUX Address = ").map(|(_, r)| r))
    {
        let (udmux_part, rhs) = rest.split_once('|')?;
        let udmux_ip = udmux_part
            .split(',')
            .next()?
            .trim()
            .to_owned();
        let rcc_after = rhs.trim_start().strip_prefix("RCC Server Address = ")?;
        let rcc_ip = rcc_after
            .split([',', ' ', '\t'])
            .next()?
            .trim()
            .to_owned();
        if !udmux_ip.is_empty() && !rcc_ip.is_empty() {
            return Some(LogEvent::UdmuxIp { udmux_ip, rcc_ip });
        }
        return None;
    }

    if msg.starts_with("[FLog::Network] Replicator created:")
        || msg.contains("[FLog::Network] Replicator created:")
    {
        return Some(LogEvent::Joined);
    }

    if msg.contains("GameJoinUtil::joinGamePostPrivateServer") {
        let code = extract_json_string_field(msg, "accessCode")?;
        return Some(LogEvent::PrivateServer {
            access_code: code.to_owned(),
        });
    }

    if msg.contains("initiateTeleportToReservedServer") {
        return Some(LogEvent::ReservedTeleport);
    }

    if msg.contains("initiateTeleportToPlace") {
        return Some(LogEvent::Teleport);
    }

    if let Some((_, raw_json)) = msg.split_once("[BloxstrapRPC] ") {
        #[derive(Deserialize)]
        struct RawRpc {
            command: String,
            #[serde(default)]
            data: Value,
        }
        let parsed: RawRpc = serde_json::from_str(raw_json.trim()).ok()?;
        if parsed.command.is_empty() {
            return None;
        }
        let cmd = match parsed.command.as_str() {
            "SetLaunchData" => {
                let s = parsed.data.as_str()?.to_owned();
                RpcCommand::SetLaunchData(s)
            }
            "SetRichPresence" => {
                let patch: RichPresencePatch = serde_json::from_value(parsed.data).ok()?;
                RpcCommand::SetRichPresence(patch)
            }
            other => RpcCommand::Other(other.to_owned()),
        };
        return Some(LogEvent::BloxstrapRpc(cmd));
    }

    if let Some(reason) = match_disconnect(msg) {
        return Some(LogEvent::Disconnected { reason });
    }

    if (msg.contains("FlagFetchingStarterModule") && msg.contains("Successfully loaded flags"))
        || msg.contains("SurfaceController::replaceDataModel")
        || msg.contains("replaceDataModel")
    {
        return Some(LogEvent::FlagsLoaded);
    }

    None
}

fn match_disconnect(msg: &str) -> Option<String> {
    const MARKERS: [&str; 5] = [
        "Time to disconnect replication data:",
        "DisconnectClientInitiated",
        "Disconnect notification received",
        "ID_DISCONNECTION_NOTIFICATION",
        "20 minutes",
    ];
    for m in MARKERS {
        if msg.contains(m) {
            return Some(m.to_owned());
        }
    }
    if let Some((_, tail)) = msg.split_once("Error code:") {
        let code = tail.trim_start().split(|c: char| !c.is_ascii_digit()).next()?;
        if matches!(code, "267" | "268" | "277") {
            return Some(format!("Error code: {code}"));
        }
    }
    None
}

/// Bounded 20-entry asset thumbnail cache (`asset_id -> thumbnail_url`).
#[derive(Default, Debug)]
pub struct ThumbnailCache {
    entries: VecDeque<(u64, String)>,
}

impl ThumbnailCache {
    pub fn get(&self, asset_id: u64) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|(id, _)| *id == asset_id)
            .map(|(_, url)| url.as_str())
    }

    pub fn insert(&mut self, asset_id: u64, url: String) {
        if let Some(pos) = self.entries.iter().position(|(id, _)| *id == asset_id) {
            self.entries.remove(pos);
        } else if self.entries.len() >= THUMBNAIL_CACHE_CAP {
            self.entries.pop_front();
        }
        self.entries.push_back((asset_id, url));
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Current and historical state of a watched Roblox Player session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActivitySession {
    pub in_game: bool,
    pub place_id: i64,
    pub universe_id: i64,
    pub user_id: i64,
    pub job_id: String,
    pub access_code: String,
    pub machine_address: String,
    pub server_kind: ServerKind,
    pub is_teleport: bool,
    pub time_joined_secs: u64,
    pub root_time_joined_secs: u64,
    pub rpc_launch_data: String,
}

#[derive(Clone, Debug, Default)]
struct LastJoinedMeta {
    universe_id: i64,
    root_time_joined_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackerAction {
    None,
    Joining {
        place_id: i64,
        machine_address: String,
    },
    UdmuxUpdated {
        ip: String,
    },
    Joined,
    LeftToDesktop,
    Disconnected {
        reason: String,
        was_teleport: bool,
        snapshot: ActivitySession,
    },
    RpcLaunchData(String),
    RpcPresence(RichPresencePatch),
    RpcRateLimited,
    RpcRejected(&'static str),
    FlagsRefreshed,
}

/// Deterministic state machine driving join/teleport/disconnect/BloxstrapRPC rules.
pub struct ActivityTracker {
    pub current: ActivitySession,
    last_joined: Option<LastJoinedMeta>,
    pending_teleport: bool,
    pending_reserved: bool,
    pending_private_code: Option<String>,
    last_rpc_at: Option<Instant>,
    pub user_left_to_desktop: bool,
}

impl Default for ActivityTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ActivityTracker {
    pub fn new() -> Self {
        Self {
            current: ActivitySession::default(),
            last_joined: None,
            pending_teleport: false,
            pending_reserved: false,
            pending_private_code: None,
            last_rpc_at: None,
            user_left_to_desktop: false,
        }
    }

    pub fn apply_event(&mut self, ev: LogEvent, now: Instant, now_unix_secs: u64) -> TrackerAction {
        match ev {
            LogEvent::LeftToDesktopApp => {
                self.user_left_to_desktop = true;
                self.pending_teleport = false;
                self.pending_reserved = false;
                self.pending_private_code = None;
                self.current = ActivitySession::default();
                TrackerAction::LeftToDesktop
            }
            LogEvent::PrivateServer { access_code } => {
                if !self.current.in_game && self.current.place_id == 0 {
                    self.pending_private_code = Some(access_code);
                }
                TrackerAction::None
            }
            LogEvent::Teleport => {
                self.pending_teleport = true;
                TrackerAction::None
            }
            LogEvent::ReservedTeleport => {
                self.pending_teleport = true;
                self.pending_reserved = true;
                TrackerAction::None
            }
            LogEvent::Joining {
                job_id,
                place_id,
                machine_address,
            } => {
                self.user_left_to_desktop = false;
                let mut sess = ActivitySession {
                    in_game: false,
                    place_id,
                    job_id,
                    machine_address: machine_address.clone(),
                    is_teleport: self.pending_teleport,
                    ..Default::default()
                };
                if let Some(code) = self.pending_private_code.take() {
                    sess.server_kind = ServerKind::Private;
                    sess.access_code = code;
                } else if self.pending_reserved {
                    sess.server_kind = ServerKind::Reserved;
                }
                self.pending_teleport = false;
                self.pending_reserved = false;
                self.current = sess;
                TrackerAction::Joining {
                    place_id,
                    machine_address,
                }
            }
            LogEvent::UniverseLoaded { universe_id, user_id } => {
                if self.current.place_id != 0 {
                    self.current.universe_id = universe_id;
                    self.current.user_id = user_id;
                    if self.current.is_teleport {
                        if let Some(prev) = &self.last_joined {
                            if prev.universe_id == universe_id && prev.root_time_joined_secs > 0 {
                                self.current.root_time_joined_secs = prev.root_time_joined_secs;
                            }
                        }
                    }
                }
                TrackerAction::None
            }
            LogEvent::UdmuxIp { udmux_ip, rcc_ip } => {
                if self.current.place_id != 0
                    && (self.current.machine_address.is_empty()
                        || self.current.machine_address == rcc_ip)
                {
                    self.current.machine_address = udmux_ip.clone();
                    return TrackerAction::UdmuxUpdated { ip: udmux_ip };
                }
                TrackerAction::None
            }
            LogEvent::Joined => {
                if self.current.place_id != 0 && !self.current.in_game {
                    self.current.in_game = true;
                    self.current.time_joined_secs = now_unix_secs;
                    if self.current.root_time_joined_secs == 0 {
                        self.current.root_time_joined_secs = now_unix_secs;
                    }
                    self.last_joined = Some(LastJoinedMeta {
                        universe_id: self.current.universe_id,
                        root_time_joined_secs: self.current.root_time_joined_secs,
                    });
                    return TrackerAction::Joined;
                }
                TrackerAction::None
            }
            LogEvent::Disconnected { reason } => {
                if self.current.place_id != 0 {
                    let snapshot = self.current.clone();
                    let was_teleport = self.pending_teleport;
                    self.current = ActivitySession::default();
                    return TrackerAction::Disconnected {
                        reason,
                        was_teleport,
                        snapshot,
                    };
                }
                TrackerAction::None
            }
            LogEvent::BloxstrapRpc(cmd) => {
                if let Some(prev) = self.last_rpc_at {
                    if now.saturating_duration_since(prev) < RPC_RATE_LIMIT {
                        return TrackerAction::RpcRateLimited;
                    }
                }
                match cmd {
                    RpcCommand::SetLaunchData(data) => {
                        if data.chars().count() > MAX_LAUNCH_DATA_LEN {
                            return TrackerAction::RpcRejected("SetLaunchData exceeds 200 characters");
                        }
                        self.last_rpc_at = Some(now);
                        self.current.rpc_launch_data = data.clone();
                        TrackerAction::RpcLaunchData(data)
                    }
                    RpcCommand::SetRichPresence(patch) => {
                        self.last_rpc_at = Some(now);
                        TrackerAction::RpcPresence(patch)
                    }
                    RpcCommand::Other(_) => TrackerAction::None,
                }
            }
            LogEvent::FlagsLoaded => TrackerAction::FlagsRefreshed,
        }
    }
}

/// Applies a `SetRichPresence` patch onto `current` using `original` for `"<reset>"` / `reset`.
/// Returns `true` if `current` was modified.
pub fn apply_rich_presence_patch(
    current: &mut PresencePayload,
    original: &PresencePayload,
    patch: &RichPresencePatch,
    allow_small_image_override: bool,
    thumb_cache: &mut ThumbnailCache,
    fetch_thumb: &mut dyn FnMut(u64) -> Option<String>,
) -> bool {
    let mut changed = false;

    if let Some(d) = &patch.details {
        if d.chars().count() <= MAX_RPC_TEXT_LEN {
            current.details = if d == "<reset>" {
                original.details.clone()
            } else {
                Some(d.clone())
            };
            changed = true;
        }
    }

    if let Some(s) = &patch.state {
        if s.chars().count() <= MAX_RPC_TEXT_LEN {
            current.state = if s == "<reset>" {
                original.state.clone()
            } else {
                Some(s.clone())
            };
            changed = true;
        }
    }

    match patch.time_start {
        Some(0) => {
            current.start_timestamp = None;
            changed = true;
        }
        Some(ts) => {
            current.start_timestamp = Some(ts);
            changed = true;
        }
        None => {}
    }

    match patch.time_end {
        Some(0) => {
            current.end_timestamp = None;
            changed = true;
        }
        Some(ts) => {
            current.end_timestamp = Some(ts);
            changed = true;
        }
        None => {}
    }

    if allow_small_image_override {
        if let Some(img) = &patch.small_image {
            apply_image_patch(
                &mut current.small_image,
                &mut current.small_text,
                &original.small_image,
                &original.small_text,
                img,
                thumb_cache,
                fetch_thumb,
            );
            changed = true;
        }
    }

    if let Some(img) = &patch.large_image {
        apply_image_patch(
            &mut current.large_image,
            &mut current.large_text,
            &original.large_image,
            &original.large_text,
            img,
            thumb_cache,
            fetch_thumb,
        );
        changed = true;
    }

    changed
}

fn apply_image_patch(
    cur_key: &mut Option<String>,
    cur_text: &mut Option<String>,
    orig_key: &Option<String>,
    orig_text: &Option<String>,
    patch: &RichPresenceImagePatch,
    cache: &mut ThumbnailCache,
    fetch_thumb: &mut dyn FnMut(u64) -> Option<String>,
) {
    if patch.clear {
        *cur_key = Some(String::new());
        return;
    }
    if patch.reset {
        *cur_key = orig_key.clone();
        *cur_text = orig_text.clone();
        return;
    }
    if let Some(id) = patch.asset_id {
        if let Some(cached) = cache.get(id) {
            *cur_key = Some(cached.to_owned());
        } else if let Some(url) = fetch_thumb(id) {
            cache.insert(id, url.clone());
            *cur_key = Some(url);
        }
    }
    if let Some(ht) = &patch.hover_text {
        *cur_text = Some(ht.clone());
    }
}

/// Builds the Auto-Rejoin `roblox://` deeplink for a disconnected session.
pub fn build_rejoin_url(
    place_id: i64,
    job_id: &str,
    server_kind: ServerKind,
    access_code: &str,
    same_server: bool,
) -> Option<String> {
    if place_id <= 0 {
        return None;
    }
    let mut url = format!("roblox://experiences/start?placeId={place_id}");
    if server_kind == ServerKind::Private && !access_code.is_empty() {
        url.push_str("&accessCode=");
        url.push_str(&links::encode(access_code));
    } else if same_server && server_kind == ServerKind::Public && !job_id.is_empty() {
        url.push_str("&gameInstanceId=");
        url.push_str(&links::encode(job_id));
    }
    Some(url)
}

pub fn is_public_ipv4(ip: &str) -> bool {
    let Ok(addr) = ip.trim().parse::<Ipv4Addr>() else {
        return false;
    };
    let [a, b, _, _] = addr.octets();
    !(addr.is_loopback()
        || addr.is_private()
        || addr.is_link_local()
        || addr.is_unspecified()
        || addr.is_broadcast()
        || addr.is_multicast()
        || (a == 100 && (64..=127).contains(&b)))
}

/// Finds the newest `*Player*.log` inside `logs_dir` created/modified at or after `launch_utc - 20s`.
pub fn find_recent_player_log(logs_dir: &Path, launch_utc: SystemTime) -> Option<PathBuf> {
    let cutoff = launch_utc
        .checked_sub(Duration::from_secs(LOG_LOOKBACK_SECS))
        .unwrap_or(UNIX_EPOCH);
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in fs::read_dir(logs_dir).ok()?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !name.contains("player") || !name.ends_with(".log") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let mtime = meta.modified().ok();
        let ctime = meta.created().ok();
        let newest_ts = match (mtime, ctime) {
            (Some(m), Some(c)) => m.max(c),
            (Some(m), None) | (None, Some(m)) => m,
            (None, None) => continue,
        };
        if newest_ts < cutoff {
            continue;
        }
        if best.as_ref().is_none_or(|(t, _)| newest_ts > *t) {
            best = Some((newest_ts, path));
        }
    }
    best.map(|(_, p)| p)
}

/// Opens a Roblox log file with `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` (`0x7`).
pub fn open_shared_read(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).share_mode(SHARE_ALL).open(path)
}

pub fn roblox_logs_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join("Roblox").join("logs"))
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn fetch_json(url: &str) -> Option<Value> {
    let agent = crate::http::build_agent(url, "Roblox/WinInet", Duration::from_secs(5), Duration::from_secs(5));
    agent.get(url).call().ok()?.into_json().ok()
}

#[derive(Clone, Default)]
struct UniverseMeta {
    name: String,
    creator_name: String,
    creator_verified: bool,
    icon_url: Option<String>,
}

#[derive(Clone, Default)]
struct UserMeta {
    name: String,
    display_name: String,
    avatar_url: Option<String>,
}

/// Game name for a place from Roblox's public APIs (cached); empty when offline.
pub fn universe_name(place_id: i64) -> String {
    fetch_universe_meta(place_id, 0).1.name
}

fn fetch_universe_meta(place_id: i64, universe_id_hint: i64) -> (i64, UniverseMeta) {
    static CACHE: OnceLock<Mutex<HashMap<i64, UniverseMeta>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));

    let mut universe_id = universe_id_hint;
    if universe_id <= 0 && place_id > 0 {
        if let Some(v) = fetch_json(&format!(
            "https://apis.roblox.com/universes/v1/places/{place_id}/universe"
        )) {
            universe_id = v["universeId"].as_i64().unwrap_or(0);
        }
    }
    if universe_id <= 0 {
        return (0, UniverseMeta::default());
    }
    if let Some(cached) = cache.lock().unwrap().get(&universe_id).cloned() {
        return (universe_id, cached);
    }

    let mut meta = UniverseMeta::default();
    if let Some(v) = fetch_json(&format!(
        "https://games.roblox.com/v1/games?universeIds={universe_id}"
    )) {
        if let Some(item) = v["data"].as_array().and_then(|a| a.first()) {
            meta.name = item["name"].as_str().unwrap_or("").to_owned();
            meta.creator_name = item["creator"]["name"].as_str().unwrap_or("").to_owned();
            meta.creator_verified = item["creator"]["hasVerifiedBadge"].as_bool().unwrap_or(false);
        }
    }
    if let Some(v) = fetch_json(&format!(
        "https://thumbnails.roblox.com/v1/games/icons?universeIds={universe_id}&returnPolicy=PlaceHolder&size=512x512&format=Png&isCircular=false"
    )) {
        meta.icon_url = v["data"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|x| x["imageUrl"].as_str())
            .map(str::to_owned);
    }
    if !meta.name.is_empty() {
        cache.lock().unwrap().insert(universe_id, meta.clone());
    }
    (universe_id, meta)
}

fn fetch_user_meta(user_id: i64) -> Option<UserMeta> {
    static CACHE: OnceLock<Mutex<HashMap<i64, UserMeta>>> = OnceLock::new();
    if user_id <= 0 {
        return None;
    }
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(cached) = cache.lock().unwrap().get(&user_id).cloned() {
        return Some(cached);
    }

    let user_json = fetch_json(&format!("https://users.roblox.com/v1/users/{user_id}"))?;
    let name = user_json["name"].as_str()?.to_owned();
    let display_name = user_json["displayName"].as_str().unwrap_or(&name).to_owned();
    let avatar_url = fetch_json(&format!(
        "https://thumbnails.roblox.com/v1/users/avatar-headshot?userIds={user_id}&size=180x180&format=Png&isCircular=false"
    ))
    .and_then(|v| {
        v["data"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|x| x["imageUrl"].as_str())
            .map(str::to_owned)
    });

    let meta = UserMeta {
        name,
        display_name,
        avatar_url,
    };
    cache.lock().unwrap().insert(user_id, meta.clone());
    Some(meta)
}

fn fetch_asset_thumbnail(asset_id: u64) -> Option<String> {
    let v = fetch_json(&format!(
        "https://thumbnails.roblox.com/v1/assets?assetIds={asset_id}&returnPolicy=PlaceHolder&size=512x512&format=Png&isCircular=false"
    ))?;
    v["data"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|x| x["imageUrl"].as_str())
        .map(str::to_owned)
}

fn query_server_location(ip: &str) -> Option<String> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    if !is_public_ipv4(ip) {
        return None;
    }
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(loc) = cache.lock().unwrap().get(ip).cloned() {
        return Some(loc);
    }
    let v = fetch_json(&format!("https://ipinfo.io/{ip}/json"))?;
    let city = v["city"].as_str().unwrap_or("").trim();
    let region = v["region"].as_str().unwrap_or("").trim();
    let country = v["country"].as_str().unwrap_or("").trim();
    if city.is_empty() && region.is_empty() && country.is_empty() {
        return None;
    }
    let loc = if city.is_empty() {
        format!("{region}, {country}")
    } else if city == region || region.is_empty() {
        format!("{city}, {country}")
    } else {
        format!("{city}, {region}, {country}")
    };
    cache.lock().unwrap().insert(ip.to_owned(), loc.clone());
    Some(loc)
}

fn active_sessions() -> &'static Mutex<Vec<JoinHandle<()>>> {
    static SESSIONS: OnceLock<Mutex<Vec<JoinHandle<()>>>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Blocks until all background session watchers / auto-close monitors finish before process exit.
pub fn wait_for_active_sessions() {
    let handles = std::mem::take(&mut *active_sessions().lock().unwrap());
    for h in handles {
        let _ = h.join();
    }
}

/// Entrypoint invoked right when Roblox launches. Spawns CustomIntegrations, StreamMode title
/// rewriting, and the shared Roblox log tailer (Discord Rich Presence, BloxstrapRPC, Auto-Rejoin,
/// and `leaveUGCGameInternal` close-on-app).
pub fn on_roblox_launch(store: &Arc<Settings>, launch_utc_secs: u64) {
    let cfg = integrations::load(&integrations::path());
    let stream_active = stream_mode::is_active(store);
    let watched_pid = roblox::last_launched_pid();
    let mut running_integrations = RunningIntegrations::spawn_configured(&cfg.custom_integrations);

    if !cfg.enable_activity_tracking
        && !stream_active
        && running_integrations.auto_close_count() == 0
    {
        return;
    }

    let store = store.clone();
    let launch_utc = UNIX_EPOCH + Duration::from_secs(launch_utc_secs);
    let handle = thread::spawn(move || {
        let stream_stop = Arc::new(AtomicBool::new(false));
        let stream_handle = stream_active.then(|| stream_mode::start_window_title_loop(stream_stop.clone()));

        if cfg.enable_activity_tracking {
            run_watcher_session(&store, &cfg, launch_utc, watched_pid);
        } else {
            wait_for_roblox_exit(watched_pid, None);
        }

        stream_stop.store(true, Ordering::Relaxed);
        if let Some(h) = stream_handle {
            let _ = h.join();
        }
        if cfg.use_discord_rich_presence {
            let _lock = discord_rpc::presence_mutex().lock().unwrap();
            discord_rpc::clear_presence();
        }
        running_integrations.close_auto_close();
    });

    active_sessions().lock().unwrap().push(handle);
}

fn is_roblox_alive(watched_pid: Option<u32>) -> bool {
    let pids = win::pids_named(&[roblox::PLAYER_EXE]);
    match watched_pid {
        Some(pid) => pids.contains(&pid),
        None => !pids.is_empty(),
    }
}

fn wait_for_roblox_exit(watched_pid: Option<u32>, log_path: Option<&Path>) {
    let started = Instant::now();
    loop {
        if is_roblox_alive(watched_pid) {
            thread::sleep(Duration::from_secs(1));
            continue;
        }
        // Multi-instance / tray-mode handoff: if the starter PID exited right away, keep going
        // while the log file continues growing.
        if started.elapsed() < Duration::from_secs(15) {
            if let Some(p) = log_path {
                let before = fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                thread::sleep(Duration::from_secs(3));
                let after = fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                if after > before {
                    continue;
                }
            }
        }
        break;
    }
}

fn run_watcher_session(
    store: &Arc<Settings>,
    cfg: &Integrations,
    launch_utc: SystemTime,
    watched_pid: Option<u32>,
) {
    let Some(logs_dir) = roblox_logs_dir() else {
        wait_for_roblox_exit(watched_pid, None);
        return;
    };

    let mut found_log = None;
    for _ in 0..LOG_DISCOVERY_TRIES {
        if let Some(p) = find_recent_player_log(&logs_dir, launch_utc) {
            found_log = Some(p);
            break;
        }
        if !is_roblox_alive(watched_pid) {
            break;
        }
        thread::sleep(Duration::from_secs(1));
    }

    let Some(log_path) = found_log else {
        log::line(LOG_CAT, "No player log found; activity features skipped.");
        wait_for_roblox_exit(watched_pid, None);
        return;
    };

    let Ok(file) = open_shared_read(&log_path) else {
        log::line(LOG_CAT, "Could not open Roblox player log; activity features skipped.");
        wait_for_roblox_exit(watched_pid, Some(&log_path));
        return;
    };

    let mut reader = BufReader::new(file);
    let mut tracker = ActivityTracker::new();
    let mut thumb_cache = ThumbnailCache::default();
    let mut current_presence: Option<PresencePayload> = None;
    let mut original_presence: Option<PresencePayload> = None;
    let mut queued_rpc: VecDeque<RichPresencePatch> = VecDeque::new();
    let mut last_region: Option<String> = None;
    let mut active_game_name = String::new();
    let mut active_visit_meta: Option<(i64, i64, String, ServerKind, u64)> = None;
    let rejoin_cancel = Arc::new(AtomicBool::new(false));
    let mut pending_rejoin_thread: Option<JoinHandle<()>> = None;

    let mut eof_ticks = 0u32;
    let started = Instant::now();
    let mut pos = 0u64;

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => {
                if !is_roblox_alive(watched_pid) {
                    // Tray-mode handoff grace check within first 15s.
                    if started.elapsed() < Duration::from_secs(15) && eof_ticks < 3 {
                        eof_ticks += 1;
                        thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                    break;
                }
                eof_ticks = 0;
                // Re-seek if file grew past previous read error / truncation
                let _ = reader.seek(SeekFrom::Start(pos));
                thread::sleep(Duration::from_millis(500));
            }
            Ok(n) => {
                pos += n as u64;
                eof_ticks = 0;
                let trimmed = line.trim_end_matches(['\r', '\n']);
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    parse_log_line(trimmed)
                }));
                let Ok(Some(ev)) = res else {
                    if res.is_err() {
                        log::line(LOG_CAT, "Skipped malformed Roblox log line.");
                    }
                    continue;
                };

                let stream_active = stream_mode::is_active(store);
                let action = tracker.apply_event(ev, Instant::now(), unix_now_secs());
                match action {
                    TrackerAction::Joining { place_id, machine_address } => {
                        rejoin_cancel.store(true, Ordering::SeqCst);
                        last_region = None;
                        log::line(LOG_CAT, &stream_mode::mask_joining_status(stream_active, place_id));
                        let _ = crate::live_flags::reapply_active_for_running(store);
                        if cfg.show_server_details && !stream_active && is_public_ipv4(&machine_address) {
                            if let Some(loc) = query_server_location(&machine_address) {
                                log::line(LOG_CAT, &format!("Server location: {loc}"));
                                last_region = Some(loc.clone());
                                tray::update_server_region(&loc);
                            }
                        }
                    }
                    TrackerAction::UdmuxUpdated { ip } => {
                        if cfg.show_server_details && !stream_active && is_public_ipv4(&ip) {
                            if let Some(loc) = query_server_location(&ip) {
                                log::line(LOG_CAT, &format!("Server location (UDMUX): {loc}"));
                                last_region = Some(loc.clone());
                                tray::update_server_region(&loc);
                            }
                        }
                    }
                    TrackerAction::Joined => {
                        rejoin_cancel.store(true, Ordering::SeqCst);
                        let sess = tracker.current.clone();
                        let kind_label = match sess.server_kind {
                            ServerKind::Private => "private",
                            ServerKind::Reserved => "reserved",
                            ServerKind::Public => "public",
                        };
                        let status = stream_mode::mask_place_status(
                            stream_active,
                            &format!("Joined a Roblox {kind_label} server (place {})", sess.place_id),
                        );
                        log::line(LOG_CAT, &status);

                        let need_meta = cfg.use_discord_rich_presence
                            || cfg.show_server_details
                            || store.get_bool("trayIconEnabled", true);
                        let umeta = if need_meta && !stream_active {
                            fetch_universe_meta(sess.place_id, sess.universe_id).1
                        } else {
                            UniverseMeta::default()
                        };

                        active_game_name = umeta.name.clone();
                        if !stream_active {
                            active_visit_meta = Some((
                                sess.place_id,
                                sess.universe_id,
                                sess.job_id.clone(),
                                sess.server_kind,
                                sess.time_joined_secs,
                            ));
                            crate::playtime::record_visit(
                                sess.place_id,
                                sess.universe_id,
                                &umeta.name,
                                &sess.job_id,
                                sess.server_kind,
                                last_region.as_deref().unwrap_or(""),
                                sess.time_joined_secs,
                                0,
                            );
                        }
                        crate::auto_presets::on_joined(sess.place_id, &umeta.name);
                        crate::game_profiles::on_joined(store, sess.place_id);
                        let _ = crate::live_flags::reapply_active_for_running(store);
                        tray::update_session(tray::ActiveSession {
                            place_id: sess.place_id,
                            universe_name: umeta.name.clone(),
                            job_id: sess.job_id.clone(),
                            server_kind: sess.server_kind,
                            access_code: sess.access_code.clone(),
                            region: last_region.clone().unwrap_or_default(),
                            stream_mode: stream_active,
                        });
                        if cfg.show_server_details {
                            tray::notify_server_joined(
                                &umeta.name,
                                sess.server_kind,
                                last_region.as_deref(),
                                stream_active,
                            );
                        }

                        if cfg.use_discord_rich_presence {
                            let _lock = discord_rpc::presence_mutex().lock().unwrap();
                            let user_meta = if cfg.show_account_on_rich_presence && !stream_active {
                                fetch_user_meta(sess.user_id)
                            } else {
                                None
                            };
                            let input = PresenceBuildInput {
                                place_id: sess.place_id,
                                job_id: sess.job_id.clone(),
                                access_code: sess.access_code.clone(),
                                server_kind: sess.server_kind,
                                rpc_launch_data: sess.rpc_launch_data.clone(),
                                universe_name: umeta.name,
                                creator_name: umeta.creator_name,
                                creator_verified: umeta.creator_verified,
                                universe_icon_url: umeta.icon_url,
                                start_unix_secs: sess.root_time_joined_secs,
                                allow_activity_joining: cfg.allow_activity_joining,
                                show_account: cfg.show_account_on_rich_presence,
                                account_name: user_meta.as_ref().map(|u| u.name.clone()),
                                account_display: user_meta.as_ref().map(|u| u.display_name.clone()),
                                account_avatar_url: user_meta.and_then(|u| u.avatar_url),
                                stream_mode: stream_active,
                            };
                            let mut p = discord_rpc::build_game_presence(&input);
                            let orig = p.clone();
                            while let Some(patch) = queued_rpc.pop_front() {
                                apply_rich_presence_patch(
                                    &mut p,
                                    &orig,
                                    &patch,
                                    !cfg.show_account_on_rich_presence && !stream_active,
                                    &mut thumb_cache,
                                    &mut fetch_asset_thumbnail,
                                );
                            }
                            discord_rpc::set_presence(&p);
                            original_presence = Some(orig);
                            current_presence = Some(p);
                        }
                    }
                    TrackerAction::LeftToDesktop => {
                        rejoin_cancel.store(true, Ordering::SeqCst);
                        if let Some((pid, uid, jid, kind, started_ts)) = active_visit_meta.take() {
                            let dur = unix_now_secs().saturating_sub(started_ts);
                            crate::playtime::record_visit(
                                pid,
                                uid,
                                &active_game_name,
                                &jid,
                                kind,
                                last_region.as_deref().unwrap_or(""),
                                started_ts,
                                dur,
                            );
                        }
                        last_region = None;
                        crate::game_profiles::on_left_or_unmatched(store);
                        tray::clear_session();
                        current_presence = None;
                        original_presence = None;
                        queued_rpc.clear();
                        if cfg.use_discord_rich_presence {
                            let _lock = discord_rpc::presence_mutex().lock().unwrap();
                            discord_rpc::clear_presence();
                        }
                        if cfg.use_disable_app_patch {
                            log::line(LOG_CAT, "Returned to desktop app; closing Roblox window.");
                            if let Some(pid) = watched_pid {
                                if !stream_mode::close_pid_windows(pid) {
                                    win::close_processes(&[roblox::PLAYER_EXE], false);
                                }
                            } else {
                                win::close_processes(&[roblox::PLAYER_EXE], false);
                            }
                        }
                    }
                    TrackerAction::Disconnected {
                        reason,
                        was_teleport,
                        snapshot,
                    } => {
                        log::line(LOG_CAT, &format!("Disconnected from game ({reason})"));
                        if let Some((pid, uid, jid, kind, started_ts)) = active_visit_meta.take() {
                            let dur = unix_now_secs().saturating_sub(started_ts);
                            crate::playtime::record_visit(
                                pid,
                                uid,
                                &active_game_name,
                                &jid,
                                kind,
                                last_region.as_deref().unwrap_or(""),
                                started_ts,
                                dur,
                            );
                        }
                        last_region = None;
                        crate::game_profiles::on_left_or_unmatched(store);
                        tray::clear_session();
                        current_presence = None;
                        original_presence = None;
                        queued_rpc.clear();
                        if cfg.use_discord_rich_presence {
                            let _lock = discord_rpc::presence_mutex().lock().unwrap();
                            discord_rpc::clear_presence();
                        }
                        if cfg.enable_auto_rejoin && !was_teleport && !tracker.user_left_to_desktop {
                            if let Some(url) = build_rejoin_url(
                                snapshot.place_id,
                                &snapshot.job_id,
                                snapshot.server_kind,
                                &snapshot.access_code,
                                cfg.auto_rejoin_same_server,
                            ) {
                                let delay = u64::try_from(cfg.auto_rejoin_delay_seconds.max(2)).unwrap_or(2);
                                tray::notify_rejoin(delay);
                                rejoin_cancel.store(false, Ordering::SeqCst);
                                let cancel_flag = rejoin_cancel.clone();
                                let store_c = store.clone();
                                pending_rejoin_thread = Some(thread::spawn(move || {
                                    for _ in 0..(delay * 4) {
                                        if cancel_flag.load(Ordering::SeqCst) {
                                            return;
                                        }
                                        thread::sleep(Duration::from_millis(250));
                                    }
                                    if cancel_flag.load(Ordering::SeqCst) {
                                        return;
                                    }
                                    log::line(LOG_CAT, "Auto-Rejoin: relaunching Roblox...");
                                    if let Some(pid) = watched_pid {
                                        if !stream_mode::close_pid_windows(pid) {
                                            win::kill_pid(pid);
                                        }
                                    }
                                    let args = links::link_to_args(&url);
                                    let _ = roblox::launch(&store_c, &args, &|_| {});
                                }));
                            }
                        }
                    }
                    TrackerAction::RpcLaunchData(_) => {
                        if cfg.use_discord_rich_presence && !stream_active {
                            if let Some(cur) = current_presence.as_mut() {
                                let sess = &tracker.current;
                                cur.buttons = discord_rpc::build_buttons(&PresenceBuildInput {
                                    place_id: sess.place_id,
                                    job_id: sess.job_id.clone(),
                                    access_code: sess.access_code.clone(),
                                    server_kind: sess.server_kind,
                                    rpc_launch_data: sess.rpc_launch_data.clone(),
                                    allow_activity_joining: cfg.allow_activity_joining,
                                    stream_mode: stream_active,
                                    ..Default::default()
                                });
                                let _lock = discord_rpc::presence_mutex().lock().unwrap();
                                discord_rpc::set_presence(cur);
                            }
                        }
                    }
                    TrackerAction::RpcPresence(patch) => {
                        if cfg.use_discord_rich_presence && !stream_active {
                            if let (Some(cur), Some(orig)) =
                                (current_presence.as_mut(), original_presence.as_ref())
                            {
                                if apply_rich_presence_patch(
                                    cur,
                                    orig,
                                    &patch,
                                    !cfg.show_account_on_rich_presence,
                                    &mut thumb_cache,
                                    &mut fetch_asset_thumbnail,
                                ) {
                                    let _lock = discord_rpc::presence_mutex().lock().unwrap();
                                    discord_rpc::set_presence(cur);
                                }
                            } else {
                                queued_rpc.push_back(patch);
                            }
                        }
                    }
                    TrackerAction::FlagsRefreshed => {
                        let _ = crate::live_flags::reapply_active_for_running(store);
                    }
                    TrackerAction::RpcRateLimited | TrackerAction::RpcRejected(_) | TrackerAction::None => {}
                }
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(250));
            }
        }
    }

    if let Some((pid, uid, jid, kind, started_ts)) = active_visit_meta.take() {
        let dur = unix_now_secs().saturating_sub(started_ts);
        crate::playtime::record_visit(
            pid,
            uid,
            &active_game_name,
            &jid,
            kind,
            last_region.as_deref().unwrap_or(""),
            started_ts,
            dur,
        );
    }
    crate::game_profiles::on_left_or_unmatched(store);
    tray::clear_session();
    if let Some(h) = pending_rejoin_thread {
        let _ = h.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_log_line_covers_all_activity_vectors() {
        assert_eq!(
            parse_log_line("2026-11-26T00:00:01Z,0,1,6 [FLog::Output] ! Joining game '11111111-2222-3333-4444-555555555555' place 2753915549 at 128.116.55.9"),
            Some(LogEvent::Joining {
                job_id: "11111111-2222-3333-4444-555555555555".into(),
                place_id: 2753915549,
                machine_address: "128.116.55.9".into(),
            })
        );

        assert_eq!(
            parse_log_line("[FLog::GameJoinLoadTime] Report game_join_loadtime: universeid:994732206 userid:424242"),
            Some(LogEvent::UniverseLoaded {
                universe_id: 994732206,
                user_id: 424242,
            })
        );

        assert_eq!(
            parse_log_line("[FLog::Network] UDMUX Address = 128.116.54.12, Port = 50000 | RCC Server Address = 10.1.2.3, Port = 60000"),
            Some(LogEvent::UdmuxIp {
                udmux_ip: "128.116.54.12".into(),
                rcc_ip: "10.1.2.3".into(),
            })
        );

        assert_eq!(
            parse_log_line("[FLog::Network] Replicator created: serverId: 128.116.54.12|50000"),
            Some(LogEvent::Joined)
        );

        assert_eq!(
            parse_log_line(r#"[FLog::GameJoinUtil] GameJoinUtil::joinGamePostPrivateServer {"accessCode":"priv-abc-123"}"#),
            Some(LogEvent::PrivateServer {
                access_code: "priv-abc-123".into(),
            })
        );

        assert_eq!(
            parse_log_line("[FLog::GameJoinUtil] GameJoinUtil::initiateTeleportToReservedServer"),
            Some(LogEvent::ReservedTeleport)
        );
        assert_eq!(
            parse_log_line("[FLog::GameJoinUtil] GameJoinUtil::initiateTeleportToPlace"),
            Some(LogEvent::Teleport)
        );
        assert_eq!(
            parse_log_line("[FLog::SingleSurfaceApp] leaveUGCGameInternal"),
            Some(LogEvent::LeftToDesktopApp)
        );

        for line in [
            "[FLog::Network] Time to disconnect replication data: 0.123",
            "[FLog::Network] Disconnect notification received",
            "[FLog::Network] ID_DISCONNECTION_NOTIFICATION",
            "[FLog::Output] Error code: 267",
            "[FLog::Output] Error code: 268",
            "[FLog::Output] Error code: 277",
            "[FLog::Output] Kicked due to 20 minutes of inactivity",
        ] {
            assert!(matches!(parse_log_line(line), Some(LogEvent::Disconnected { .. })), "{line}");
        }

        // Malformed lines return None and never panic.
        assert_eq!(parse_log_line(""), None);
        assert_eq!(parse_log_line("[FLog::Output] [BloxstrapRPC] {broken"), None);
    }

    #[test]
    fn tracker_preserves_root_time_on_teleport_and_handles_reserved_private() {
        let mut t = ActivityTracker::new();
        let t0 = Instant::now();

        t.apply_event(
            parse_log_line("[FLog::Output] ! Joining game 'j1' place 100 at 10.0.0.1").unwrap(),
            t0,
            1000,
        );
        t.apply_event(
            parse_log_line("[FLog::GameJoinLoadTime] Report game_join_loadtime: universeid:500 userid:7").unwrap(),
            t0,
            1001,
        );
        t.apply_event(
            parse_log_line("[FLog::Network] UDMUX Address = 128.116.55.9, Port = 123 | RCC Server Address = 10.0.0.1").unwrap(),
            t0,
            1002,
        );
        assert_eq!(t.current.machine_address, "128.116.55.9");
        assert_eq!(t.apply_event(LogEvent::Joined, t0, 1005), TrackerAction::Joined);
        assert_eq!(t.current.root_time_joined_secs, 1005);

        // Teleport within the same universe to a reserved server preserves root_time_joined_secs.
        t.apply_event(LogEvent::ReservedTeleport, t0, 1010);
        let disc = t.apply_event(
            parse_log_line("[FLog::Network] Time to disconnect replication data: 1").unwrap(),
            t0,
            1011,
        );
        assert!(matches!(disc, TrackerAction::Disconnected { was_teleport: true, .. }));
        t.apply_event(
            parse_log_line("[FLog::Output] ! Joining game 'j2' place 101 at 128.116.55.10").unwrap(),
            t0,
            1012,
        );
        assert_eq!(t.current.server_kind, ServerKind::Reserved);
        assert!(t.current.is_teleport);
        t.apply_event(
            parse_log_line("[FLog::GameJoinLoadTime] Report game_join_loadtime: universeid:500 userid:7").unwrap(),
            t0,
            1013,
        );
        t.apply_event(LogEvent::Joined, t0, 1015);
        assert_eq!(t.current.time_joined_secs, 1015);
        assert_eq!(t.current.root_time_joined_secs, 1005);
    }

    #[test]
    fn bloxstrap_rpc_rate_limit_caps_and_reset() {
        let mut t = ActivityTracker::new();
        let t0 = Instant::now();

        let rpc_ok = parse_log_line(
            r#"[FLog::Output] [BloxstrapRPC] {"command":"SetRichPresence","data":{"details":"Lobby","state":"Ready","largeImage":{"assetId":777,"hoverText":"Icon"}}}"#,
        )
        .unwrap();
        let rpc_spam = parse_log_line(
            r#"[FLog::Output] [BloxstrapRPC] {"command":"SetRichPresence","data":{"details":"Spam"}}"#,
        )
        .unwrap();

        let TrackerAction::RpcPresence(patch1) = t.apply_event(rpc_ok, t0, 100) else {
            panic!("expected RpcPresence");
        };
        // Within 1 second -> dropped by rate limiter.
        assert_eq!(
            t.apply_event(rpc_spam.clone(), t0 + Duration::from_millis(400), 100),
            TrackerAction::RpcRateLimited
        );
        // After >= 1 second -> accepted.
        assert!(matches!(
            t.apply_event(rpc_spam, t0 + Duration::from_millis(1100), 101),
            TrackerAction::RpcPresence(_)
        ));

        // Launch data >200 chars rejected, <=200 accepted.
        let long_ld = format!(
            r#"[FLog::Output] [BloxstrapRPC] {{"command":"SetLaunchData","data":"{}"}}"#,
            "a".repeat(201)
        );
        assert!(matches!(
            t.apply_event(parse_log_line(&long_ld).unwrap(), t0 + Duration::from_secs(3), 103),
            TrackerAction::RpcRejected(_)
        ));
        let ok_ld = r#"[FLog::Output] [BloxstrapRPC] {"command":"SetLaunchData","data":"party=9"}"#;
        assert_eq!(
            t.apply_event(parse_log_line(ok_ld).unwrap(), t0 + Duration::from_secs(4), 104),
            TrackerAction::RpcLaunchData("party=9".into())
        );
        assert_eq!(t.current.rpc_launch_data, "party=9");

        // 128-char cap & "<reset>" restore original presence + 20-item thumbnail cache.
        let orig = PresencePayload {
            details: Some("Original Game".into()),
            state: Some("Original State".into()),
            large_image: Some("orig_icon".into()),
            large_text: Some("Original Game".into()),
            ..Default::default()
        };
        let mut cur = orig.clone();
        let mut cache = ThumbnailCache::default();
        let fetches = std::cell::Cell::new(0usize);
        let mut fetcher = |id: u64| {
            fetches.set(fetches.get() + 1);
            Some(format!("https://cdn.example/{id}.png"))
        };
        assert!(apply_rich_presence_patch(&mut cur, &orig, &patch1, true, &mut cache, &mut fetcher));
        assert_eq!(cur.details.as_deref(), Some("Lobby"));
        assert_eq!(cur.large_image.as_deref(), Some("https://cdn.example/777.png"));
        assert_eq!(fetches.get(), 1);

        // Second lookup hits cache without invoking fetcher; >128 chars ignored, "<reset>" restores.
        let patch2 = RichPresencePatch {
            details: Some("x".repeat(129)),
            state: Some("<reset>".into()),
            large_image: Some(RichPresenceImagePatch {
                asset_id: Some(777),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(apply_rich_presence_patch(&mut cur, &orig, &patch2, true, &mut cache, &mut fetcher));
        assert_eq!(cur.details.as_deref(), Some("Lobby"), ">128 chars must not overwrite");
        assert_eq!(cur.state.as_deref(), Some("Original State"), "<reset> restores");
        assert_eq!(fetches.get(), 1, "cache hit");

        // Cache eviction caps at 20 entries.
        for id in 1..=25u64 {
            cache.insert(id, format!("u/{id}"));
        }
        assert_eq!(cache.len(), 20);
        assert!(cache.get(1).is_none());
        assert_eq!(cache.get(25), Some("u/25"));
    }

    #[test]
    fn auto_rejoin_url_and_public_ip_checks() {
        assert_eq!(
            build_rejoin_url(123, "job-1", ServerKind::Public, "", true),
            Some("roblox://experiences/start?placeId=123&gameInstanceId=job-1".into())
        );
        assert_eq!(
            build_rejoin_url(123, "job-1", ServerKind::Public, "", false),
            Some("roblox://experiences/start?placeId=123".into())
        );
        assert_eq!(
            build_rejoin_url(123, "job-1", ServerKind::Private, "code-abc", true),
            Some("roblox://experiences/start?placeId=123&accessCode=code-abc".into())
        );
        assert_eq!(
            build_rejoin_url(123, "job-1", ServerKind::Reserved, "", true),
            Some("roblox://experiences/start?placeId=123".into())
        );
        assert!(!is_public_ipv4("10.0.0.1"));
        assert!(!is_public_ipv4("127.0.0.1"));
        assert!(!is_public_ipv4("192.168.1.5"));
        assert!(is_public_ipv4("128.116.55.9"));
    }

    #[test]
    fn recent_player_log_discovery_and_shared_open() {
        let dir = std::env::temp_dir().join(format!("muttstrap-act-log-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let now = SystemTime::now();
        let log = dir.join("0.1.2_20261126T000000Z_Player_123_last.log");
        fs::write(&log, "[FLog::Output] hello\n").unwrap();
        assert_eq!(find_recent_player_log(&dir, now), Some(log.clone()));
        assert!(open_shared_read(&log).is_ok());
        // A future launch 1 hour ahead treats this file as too old (>20s before launch).
        assert_eq!(find_recent_player_log(&dir, now + Duration::from_secs(3600)), None);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parses_flag_refresh_and_datamodel_events() {
        let mut tracker = ActivityTracker::new();
        let t0 = Instant::now();
        let ev1 = parse_log_line("2026-12-02T00:00:01Z [FLog::FlagFetchingStarterModule] Successfully loaded flags");
        assert_eq!(ev1, Some(LogEvent::FlagsLoaded));
        assert_eq!(tracker.apply_event(ev1.unwrap(), t0, 100), TrackerAction::FlagsRefreshed);

        let ev2 = parse_log_line("[FLog::SurfaceController] SurfaceController::replaceDataModel");
        assert_eq!(ev2, Some(LogEvent::FlagsLoaded));
        assert_eq!(tracker.apply_event(ev2.unwrap(), t0, 101), TrackerAction::FlagsRefreshed);
    }
}
