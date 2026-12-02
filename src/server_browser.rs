//! Public Roblox Server Browser client (`games.roblox.com`) and strictly on-demand single-server
//! IP/region resolution (`gamejoin.roblox.com/v1/join-game-instance` + `datacenters`).
use crate::{accounts, datacenters, links};
use serde::Deserialize;
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const GAMEJOIN_URL: &str = "https://gamejoin.roblox.com/v1/join-game-instance";

static ATTEMPT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerSizePref {
    LowestPing,
    SmallServer,
    LargeServer,
}

impl ServerSizePref {
    pub fn from_label(label: &str) -> Self {
        let lower = label.trim().to_ascii_lowercase();
        if lower.contains("small") || lower.contains("empty") || lower.contains("emptiest") {
            Self::SmallServer
        } else if lower.contains("ping") || lower.contains("lowest") || lower.contains("auto") {
            Self::LowestPing
        } else {
            Self::LargeServer
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionPref {
    AutoBest,
    UnitedStates,
    Singapore,
    Japan,
    Germany,
    UnitedKingdom,
    Netherlands,
    France,
    Australia,
    India,
}

impl RegionPref {
    pub fn from_label(label: &str) -> Self {
        let lower = label.trim().to_ascii_lowercase();
        if lower.contains("singapore") {
            Self::Singapore
        } else if lower.contains("united states") || lower == "us" || lower == "usa" {
            Self::UnitedStates
        } else if lower.contains("japan") || lower.contains("tokyo") {
            Self::Japan
        } else if lower.contains("germany") || lower.contains("frankfurt") {
            Self::Germany
        } else if lower.contains("united kingdom") || lower.contains("london") || lower == "uk" {
            Self::UnitedKingdom
        } else if lower.contains("netherlands") || lower.contains("amsterdam") {
            Self::Netherlands
        } else if lower.contains("france") || lower.contains("paris") {
            Self::France
        } else if lower.contains("australia") || lower.contains("sydney") {
            Self::Australia
        } else if lower.contains("india") || lower.contains("mumbai") {
            Self::India
        } else {
            Self::AutoBest
        }
    }

    /// Does a located server ("Ashburn, Virginia, US", "Frankfurt, DE", ...) belong to this region?
    pub fn matches(self, located: &str) -> bool {
        let l = located.to_ascii_lowercase();
        let tail = l.rsplit(',').next().unwrap_or("").trim().to_owned();
        // whole words only, so "Indianapolis" is not "India"
        let padded: String = format!(" {} ", l.chars().map(|c| if c.is_ascii_alphabetic() { c } else { ' ' }).collect::<String>());
        let padded = padded.split_whitespace().collect::<Vec<_>>().join(" ");
        let padded = format!(" {padded} ");
        let any = |words: &[&str], codes: &[&str]| words.iter().any(|w| padded.contains(&format!(" {w} "))) || codes.contains(&tail.as_str());
        match self {
            Self::AutoBest => true,
            Self::UnitedStates => any(&["united states"], &["us", "usa"]),
            Self::Singapore => any(&["singapore"], &["sg"]),
            Self::Japan => any(&["japan", "tokyo"], &["jp"]),
            Self::Germany => any(&["germany", "frankfurt"], &["de"]),
            Self::UnitedKingdom => any(&["united kingdom", "london"], &["gb", "uk"]),
            Self::Netherlands => any(&["netherlands", "amsterdam"], &["nl"]),
            Self::France => any(&["france", "paris"], &["fr"]),
            Self::Australia => any(&["australia", "sydney"], &["au"]),
            Self::India => any(&["india", "mumbai"], &["in"]),
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::AutoBest => "Auto (Best)",
            Self::UnitedStates => "United States",
            Self::Singapore => "Singapore",
            Self::Japan => "Japan",
            Self::Germany => "Germany",
            Self::UnitedKingdom => "United Kingdom",
            Self::Netherlands => "Netherlands",
            Self::France => "France",
            Self::Australia => "Australia",
            Self::India => "India",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameServer {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub max_players: i32,
    #[serde(default)]
    pub playing: i32,
    #[serde(default)]
    pub fps: f64,
    #[serde(default)]
    pub ping: Option<i32>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ServerPage {
    #[serde(default)]
    pub next_page_cursor: Option<String>,
    #[serde(default)]
    pub previous_page_cursor: Option<String>,
    #[serde(default)]
    pub data: Vec<GameServer>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BestServerMatch {
    pub id: String,
    pub playing: i32,
    pub max_players: i32,
    pub ping: i32,
    pub region: Option<String>,
    /// true: `ping` is this PC's own measured round trip; false: Roblox's average for the players in it
    pub measured: bool,
    /// extra line for the status (e.g. the closest datacenter had no server)
    pub note: String,
}

/// Fetches one page of public servers for `place_id` without authentication (never sends cookies).
/// `sort_order`: `1` = Asc/Emptiest, `2` = Desc/Largest.
pub fn fetch_public_servers(place_id: i64, sort_order: u8, cursor: Option<&str>) -> Result<ServerPage, String> {
    fetch_public_servers_with(place_id, sort_order, cursor, RATE_LIMIT_RETRIES)
}

/// Same, with how many HTTP 429 waits to allow (0 = give up at once: callers that already hold servers).
pub(crate) fn fetch_public_servers_with(place_id: i64, sort_order: u8, cursor: Option<&str>, retries: u32) -> Result<ServerPage, String> {
    if place_id <= 0 {
        return Err("Invalid place ID".into());
    }
    let sort = if sort_order == 1 { 1 } else { 2 };
    let mut url = format!(
        "https://games.roblox.com/v1/games/{place_id}/servers/Public?limit=100&sortOrder={sort}&excludeFullGames=true"
    );
    if let Some(c) = cursor.map(str::trim).filter(|c| !c.is_empty()) {
        url.push_str("&cursor=");
        url.push_str(&links::encode(c));
    }
    let first_page = cursor.is_none_or(|c| c.trim().is_empty());
    if first_page {
        if let Some(page) = cached_page(place_id, sort) {
            return Ok(page);
        }
    }
    let agent = crate::http::build_agent(&url, "Muttstrap/1.0", Duration::from_secs(12), Duration::from_secs(15));
    let mut attempt = 0;
    let resp = loop {
        match agent.get(&url).call() {
            Ok(r) => break r,
            // 429 = Roblox rate limit (several searches in a row): wait as told, then try again
            Err(ureq::Error::Status(429, r)) if attempt < retries => {
                let wait = r.header("retry-after").and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(2 << attempt);
                attempt += 1;
                std::thread::sleep(Duration::from_secs(wait.clamp(1, 10)));
            }
            Err(ureq::Error::Status(429, _)) => {
                return Err("Roblox is limiting server list requests right now. Wait a few seconds and try again.".into())
            }
            Err(ureq::Error::Status(code, _)) => return Err(format!("Server list failed (HTTP {code})")),
            Err(ureq::Error::Transport(t)) => return Err(format!("Network error: {}", t.kind())),
        }
    };
    let page = resp.into_json::<ServerPage>().map_err(|e| format!("Invalid server list response: {e}"))?;
    if first_page {
        *PAGE_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((place_id, sort, Instant::now(), page.clone()));
    }
    Ok(page)
}

/// Retries after an HTTP 429 before giving up.
const RATE_LIMIT_RETRIES: u32 = 3;
/// A first page fetched this recently is reused (repeat searches were what tripped the 429).
const PAGE_CACHE_FOR: Duration = Duration::from_secs(20);
static PAGE_CACHE: std::sync::Mutex<Option<(i64, u8, Instant, ServerPage)>> = std::sync::Mutex::new(None);

fn cached_page(place_id: i64, sort: u8) -> Option<ServerPage> {
    let cache = PAGE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let (p, s, at, page) = cache.as_ref()?;
    (*p == place_id && *s == sort && at.elapsed() < PAGE_CACHE_FOR).then(|| page.clone())
}

fn ping_sort_key(ping: Option<i32>) -> i32 {
    ping.filter(|&p| p >= 0).unwrap_or(i32::MAX)
}

/// Pure ranking function over a page of public servers.
/// Always excludes full (`playing >= max_players`), empty-ID, or invalid-capacity servers.
pub fn pick_best_server(
    servers: &[GameServer],
    size_mode: ServerSizePref,
    _region_pref: RegionPref,
) -> Option<BestServerMatch> {
    let mut joinable: Vec<&GameServer> = servers
        .iter()
        .filter(|s| !s.id.trim().is_empty() && s.max_players > 0 && s.playing < s.max_players)
        .collect();
    if joinable.is_empty() {
        return None;
    }

    match size_mode {
        ServerSizePref::LowestPing => {
            joinable.sort_by_key(|s| (ping_sort_key(s.ping), Reverse(s.playing)));
        }
        ServerSizePref::SmallServer => {
            joinable.sort_by_key(|s| (s.playing, ping_sort_key(s.ping)));
        }
        ServerSizePref::LargeServer => {
            joinable.sort_by_key(|s| (Reverse(s.playing), ping_sort_key(s.ping)));
        }
    }

    let best = joinable[0];
    Some(BestServerMatch {
        id: best.id.clone(),
        playing: best.playing,
        max_players: best.max_players,
        ping: best.ping.filter(|&p| p >= 0).unwrap_or(0),
        region: None,
        measured: false,
        note: String::new(),
    })
}

/// Search progress sink: (0..1 done, or below 0 to keep the bar; what is happening; seconds left if known).
pub type Progress<'a> = &'a dyn Fn(f32, &str, Option<u64>);

/// Formats the green status line shown under `JoinGameCard` after clicking the Earth button.
pub fn format_best_server_status(m: &BestServerMatch) -> String {
    let players = format!("{}/{} players", m.playing, m.max_players);
    let status = match m.region.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
        Some(r) if m.measured => format!(
            "Lowest ping: {r} · {} ms (~{} ms in game) · {players}",
            m.ping,
            m.ping + crate::lowest_ping::GAME_OFFSET_MS as i32
        ),
        Some(r) => format!("Found best server: {r} · {players} · ping unknown"),
        None => format!("Found server: {players} · players' ping {}ms (add an account to measure yours and see where it is)", m.ping),
    };
    if m.note.is_empty() { status } else { format!("{status} ({})", m.note) }
}

pub(crate) fn next_attempt_uuid() -> String {
    let seq = ATTEMPT_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let hi = (nanos as u64) ^ (u64::from(std::process::id()) << 32) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let lo = ((nanos >> 64) as u64).wrapping_add(seq.wrapping_mul(0xBF58_476D_1CE4_E5B9)) ^ 0xA5A5_5A5A_1234_5678;
    let b = hi.to_be_bytes();
    let c = lo.to_be_bytes();
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-4{:01x}{:02x}-{:01x}{:01x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6] & 0x0f,
        b[7],
        0x8 | (c[0] & 0x03),
        c[0] >> 4,
        c[1],
        c[2],
        c[3],
        c[4],
        c[5],
        c[6],
        c[7],
    )
}

/// Extracts a server IPv4 from a `gamejoin.roblox.com/v1/join-game-instance` response.
/// Prefers any Roblox datacenter `128.116.x.y` address first (even over edge UDMUX IPs);
/// falls back to `"MachineAddress"`, `"Address"`, or `"ip"` IPv4 fields.
pub fn extract_server_ip_from_gamejoin(raw: &str) -> Option<String> {
    if let Some(dc) = find_roblox_dc_ip(raw) {
        return Some(dc);
    }
    if let Ok(val) = serde_json::from_str::<Value>(raw) {
        if let Some(ip) = find_address_field_in_json(&val) {
            return Some(ip);
        }
    }
    find_address_field_in_text(raw)
}

fn find_roblox_dc_ip(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let needle = b"128.116.";
    let mut pos = 0;
    while pos + needle.len() <= bytes.len() {
        let Some(rel) = raw[pos..].find("128.116.") else { break };
        let start = pos + rel;
        let prev_ok = start == 0 || !bytes[start - 1].is_ascii_digit() && bytes[start - 1] != b'.';
        if prev_ok {
            let mut end = start + needle.len();
            while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.') {
                end += 1;
            }
            let cand = &raw[start..end];
            if let Ok(addr) = cand.parse::<Ipv4Addr>() {
                let [a, b, _, _] = addr.octets();
                if a == 128 && b == 116 {
                    return Some(addr.to_string());
                }
            }
        }
        pos = start + needle.len();
    }
    None
}

fn find_address_field_in_json(val: &Value) -> Option<String> {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                if k.eq_ignore_ascii_case("MachineAddress")
                    || k.eq_ignore_ascii_case("Address")
                    || k.eq_ignore_ascii_case("ip")
                {
                    if let Some(s) = v.as_str() {
                        if let Ok(addr) = s.trim().parse::<Ipv4Addr>() {
                            return Some(addr.to_string());
                        }
                    }
                }
            }
            for v in map.values() {
                if let Some(found) = find_address_field_in_json(v) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => arr.iter().find_map(find_address_field_in_json),
        Value::String(s) if s.contains("MachineAddress") || s.contains("Address") || s.contains("128.116.") => {
            find_roblox_dc_ip(s).or_else(|| find_address_field_in_text(s))
        }
        _ => None,
    }
}

fn find_address_field_in_text(raw: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    for key in ["\"machineaddress\"", "\"address\"", "\"ip\""] {
        let mut search_from = 0;
        while let Some(rel) = lower[search_from..].find(key) {
            let after_key = search_from + rel + key.len();
            let rest = &raw[after_key..];
            let trimmed = rest.trim_start();
            if let Some(after_colon) = trimmed.strip_prefix(':') {
                let v = after_colon.trim_start();
                let v = v.strip_prefix("\\\"").or_else(|| v.strip_prefix('"'));
                if let Some(quoted) = v {
                    let end = quoted.find(['"', '\\']).unwrap_or(quoted.len());
                    if let Ok(addr) = quoted[..end].trim().parse::<Ipv4Addr>() {
                        return Some(addr.to_string());
                    }
                }
            }
            search_from = after_key;
        }
    }
    None
}

/// Resolves a SINGLE server's IP via `POST https://gamejoin.roblox.com/v1/join-game-instance`
/// using the first saved account's cookie. Strictly 1 server at a time on explicit user click.
pub fn resolve_server_ip(place_id: i64, job_id: &str) -> Result<Option<String>, String> {
    let store = accounts::AccountStore::load(accounts::AccountStore::default_path());
    let Some(acct) = store.current().or_else(|| store.all().first()) else {
        return Ok(None);
    };
    resolve_server_ip_with_cookie(place_id, job_id, &acct.cookie)
}

pub fn resolve_server_ip_with_cookie(place_id: i64, job_id: &str, cookie: &str) -> Result<Option<String>, String> {
    if place_id <= 0 || job_id.trim().is_empty() {
        return Ok(None);
    }
    let body = json!({
        "placeId": place_id,
        "isTeleport": false,
        "gameId": job_id.trim(),
        "gameJoinAttemptId": next_attempt_uuid(),
    })
    .to_string();
    let resp = accounts::post_authed_roblox(GAMEJOIN_URL, cookie, &body)?;
    let raw = resp.into_string().map_err(|e| format!("Could not read gamejoin response: {e}"))?;
    Ok(extract_server_ip_from_gamejoin(&raw))
}

/// On-demand region resolution for a single server: resolves IP via `gamejoin` then looks up
/// offline `128.116.x.0/24` map and (if opted in) `ipinfo.io` persistent cache.
pub fn resolve_server_region(place_id: i64, job_id: &str, opt_in_ipinfo: bool) -> Result<Option<String>, String> {
    let Some(ip) = resolve_server_ip(place_id, job_id)? else {
        return Ok(None);
    };
    Ok(datacenters::resolve_region(&ip, opt_in_ipinfo).or(Some(ip)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn srv(id: &str, playing: i32, max_players: i32, ping: Option<i32>) -> GameServer {
        GameServer { id: id.into(), max_players, playing, fps: 60.0, ping }
    }

    #[test]
    fn pick_best_server_skips_full_and_ranks_modes() {
        let servers = vec![
            srv("full-low-ping", 20, 20, Some(10)),
            srv("overfull", 21, 20, Some(5)),
            srv("small-high-ping", 2, 20, Some(140)),
            srv("mid-low-ping", 9, 20, Some(28)),
            srv("large-med-ping", 18, 20, Some(65)),
            srv("large-low-ping", 18, 20, Some(35)),
        ];

        assert!(RegionPref::Germany.matches("Frankfurt am Main, Hesse, DE"));
        assert!(RegionPref::UnitedStates.matches("Ashburn, Virginia, US"));
        assert!(!RegionPref::UnitedStates.matches("Singapore, SG"));
        assert!(RegionPref::India.matches("Mumbai, Maharashtra, IN") && !RegionPref::India.matches("Indianapolis, Indiana, US"));
        let lowest = pick_best_server(&servers, ServerSizePref::LowestPing, RegionPref::AutoBest).unwrap();
        assert_eq!(lowest.id, "mid-low-ping");
        assert_eq!(lowest.ping, 28);

        let small = pick_best_server(&servers, ServerSizePref::SmallServer, RegionPref::AutoBest).unwrap();
        assert_eq!(small.id, "small-high-ping");
        assert_eq!(small.playing, 2);

        let large = pick_best_server(&servers, ServerSizePref::LargeServer, RegionPref::AutoBest).unwrap();
        assert_eq!(large.id, "large-low-ping");
        assert_eq!(large.playing, 18);
        assert_eq!(large.ping, 35);

        assert_eq!(
            format_best_server_status(&large),
            "Found server: 18/20 players · players' ping 35ms (add an account to measure yours and see where it is)"
        );
        let with_region = BestServerMatch { region: Some("Singapore, SG".into()), measured: true, ..large.clone() };
        assert_eq!(
            format_best_server_status(&with_region),
            "Lowest ping: Singapore, SG · 35 ms (~55 ms in game) · 18/20 players"
        );

        // Only full servers -> None
        assert_eq!(
            pick_best_server(&[srv("full", 10, 10, Some(15))], ServerSizePref::LowestPing, RegionPref::AutoBest),
            None
        );
    }

    #[test]
    fn gamejoin_ip_extraction_prefers_datacenter_ip_over_udmux() {
        let payload = r#"{
            "jobId": "abc",
            "status": 2,
            "joinScript": {
                "UdmuxEndpoints": [{"Address": "203.0.113.5", "Port": 50000}],
                "MachineAddress": "128.116.54.12",
                "ServerPort": 53000
            }
        }"#;
        assert_eq!(extract_server_ip_from_gamejoin(payload).as_deref(), Some("128.116.54.12"));

        // Falls back to UDMUX edge IP when no 128.116.x.x is present
        let edge_only = r#"{"joinScript":{"UdmuxEndpoints":[{"Address":"198.51.100.44"}]}}"#;
        assert_eq!(extract_server_ip_from_gamejoin(edge_only).as_deref(), Some("198.51.100.44"));

        // Ignores bogus 128.116.999.1 and falls back to valid MachineAddress
        let bogus = r#"{"note":"128.116.999.1","MachineAddress":"198.51.100.9"}"#;
        assert_eq!(extract_server_ip_from_gamejoin(bogus).as_deref(), Some("198.51.100.9"));

        // Escaped inner JSON string
        let escaped = r#"{"joinScript":"{\"Address\":\"203.0.113.1\",\"MachineAddress\":\"128.116.55.9\"}"}"#;
        assert_eq!(extract_server_ip_from_gamejoin(escaped).as_deref(), Some("128.116.55.9"));
    }
}
