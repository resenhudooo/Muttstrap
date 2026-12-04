//! Roblox public/authenticated Home page APIs, disk-cached PNG thumbnails, Continue Playing MRU,
//! and Slint UI wiring for `HomePage` (`AccountsCard`, `FriendsCard`, `JoinGameCard`, Sub Places,
//! `GamesCard`, Account Manager / Cross-Device Login modal, and on-demand Server Browser).
use crate::accounts::{
    self, AccountStore, DeviceLoginPoll, LaunchTarget, StoredAccount, CROSS_DEVICE_URL,
};
use crate::datacenters;
use crate::links;
use crate::log::{self, LAUNCH};
use crate::roblox;
use crate::server_browser::{self, RegionPref, ServerSizePref};
use crate::settings::{self, Settings};
use crate::win;
use crate::{
    AppWindow, HomeAccountItem, HomeFriendItem, HomeGameTile, HomeServerItem, HomeState,
    HomeSubPlace,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use slint::{Color, ComponentHandle, Image, Model, ModelRc, SharedPixelBuffer, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub const MAX_PLAYED_GAMES: usize = 20;
const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const GAME_DEBOUNCE_MS: u64 = 450;
/// Exponential backoff intervals (in seconds) for Home Friends HTTP 429 retries: 5s -> 15s -> 30s.
pub const FRIENDS_429_BACKOFF_SECS: [u64; 3] = [5, 15, 30];
/// Periodic background refresh interval (in seconds) for Home Friends while idle.
pub const FRIENDS_PERIODIC_REFRESH_SECS: u64 = 180;

/// Built-in 10 popular game tiles matching the bundled assets in `ui/pages/home.slint`.
pub const BUILTIN_GAMES: [(&str, i64, i32); 10] = [
    ("Blade Ball", 13_772_394_625, 0),
    ("Blox Fruits", 2_753_915_549, 1),
    ("Rivals", 17_625_359_962, 2),
    ("Forsaken", 18_687_417_158, 3),
    ("Jailbreak", 606_849_621, 4),
    ("Murder Mystery 2", 142_823_291, 5),
    ("Evade", 9_872_472_334, 6),
    ("The Strongest Battlegrounds", 10_449_761_463, 7),
    ("Blue Lock Rivals", 18_668_065_416, 8),
    ("Basketball Legends", 14_259_168_147, 9),
];

// ---- Shared background decode & HTTP helpers ----

/// Thread-safe decoded RGBA8 bitmap converted into `slint::Image` on the UI thread.
#[derive(Clone)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl DecodedImage {
    pub fn from_png_bytes(bytes: &[u8]) -> Option<Self> {
        let img = image::load_from_memory(bytes).ok()?.to_rgba8();
        let (width, height) = img.dimensions();
        if width == 0 || height == 0 {
            return None;
        }
        Some(Self { width, height, pixels: img.into_raw() })
    }

    pub fn to_slint(&self) -> Image {
        Image::from_rgba8(SharedPixelBuffer::clone_from_slice(&self.pixels, self.width, self.height))
    }
}

const HOME_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Muttstrap/1.0";

fn public_agent() -> ureq::Agent {
    crate::http::build_agent(
        "https://games.roblox.com",
        HOME_USER_AGENT,
        Duration::from_secs(12),
        Duration::from_secs(15),
    )
}

fn direct_public_agent() -> ureq::Agent {
    crate::http::build_direct_agent(HOME_USER_AGENT, Duration::from_secs(12), Duration::from_secs(15))
}

/// Returns `true` when an error represents an HTTP 429 rate-limit response.
pub fn is_rate_limit_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("http 429") || lower.contains("too many requests") || lower.contains("rate-limited")
}

/// Returns the next 429 retry delay in seconds (`0 => 5s`, `1 => 15s`, `2 => 30s`, `>= 3 => None`).
pub fn next_429_backoff_secs(attempt: u32) -> Option<u64> {
    FRIENDS_429_BACKOFF_SECS.get(attempt as usize).copied()
}

/// Formats the live Friends HTTP 429 countdown status message.
pub fn format_429_countdown(secs_remaining: u64) -> String {
    format!("Roblox API rate-limited (HTTP 429) — retrying in {secs_remaining}s...")
}

/// Only transport errors warrant trying `direct_public_agent`; HTTP status replies (especially 429)
/// must never immediately re-hit the endpoint without backoff.
pub fn should_fallback_direct(err: &ureq::Error) -> bool {
    matches!(err, ureq::Error::Transport(_))
}

pub fn format_public_ureq_error(err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(429, _) => "Roblox API rate-limited (HTTP 429)".to_owned(),
        ureq::Error::Status(code, _) => format!("Roblox API error (HTTP {code})"),
        ureq::Error::Transport(t) => format!("Network error: {}", t.kind()),
    }
}

fn get_public_json(url: &str) -> Result<Value, String> {
    let call_res = match public_agent().get(url).call() {
        Ok(resp) => Ok(resp),
        Err(err) if should_fallback_direct(&err) => direct_public_agent().get(url).call(),
        Err(err) => Err(err),
    };
    let resp = call_res.map_err(format_public_ureq_error)?;
    resp.into_json::<Value>()
        .map_err(|e| format!("Invalid JSON response: {e}"))
}

/// Only allow Roblox CDN / Roblox domains for thumbnail image downloads (never sends cookies).
pub fn is_allowed_image_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = authority.strip_suffix(":443").unwrap_or(authority);
    host.eq_ignore_ascii_case("rbxcdn.com")
        || (host.len() > 11 && host[host.len() - 11..].eq_ignore_ascii_case(".rbxcdn.com"))
        || host.eq_ignore_ascii_case("roblox.com")
        || (host.len() > 11 && host[host.len() - 11..].eq_ignore_ascii_case(".roblox.com"))
}

fn image_cache_dir(kind: &str) -> PathBuf {
    roblox::local_dir()
        .unwrap_or_else(settings::app_dir)
        .join("image-cache")
        .join(kind)
}

fn load_or_fetch_png(kind: &str, key: &str, url: Option<&str>) -> Option<DecodedImage> {
    let path = image_cache_dir(kind).join(format!("{key}.png"));
    if let Ok(bytes) = fs::read(&path) {
        if let Some(decoded) = DecodedImage::from_png_bytes(&bytes) {
            return Some(decoded);
        }
    }
    let url = url.filter(|u| is_allowed_image_url(u))?;
    let resp = match public_agent().get(url).call() {
        Ok(r) => r,
        Err(_) => direct_public_agent().get(url).call().ok()?,
    };
    let mut buf = Vec::new();
    resp.into_reader()
        .take((MAX_IMAGE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.is_empty() || buf.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let decoded = DecodedImage::from_png_bytes(&buf)?;
    let _ = settings::write_atomic(&path, &buf);
    Some(decoded)
}

/// Formats numbers like `1_240_000` -> `"1.2M"`, `34_300` -> `"34.3K"`, `542` -> `"542"`.
pub fn format_compact_count(n: i64) -> String {
    let n = n.max(0);
    if n >= 1_000_000_000 {
        format!("{:.1}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

// ---- Account profile & Friends API ----

pub struct AccountProfileData {
    pub display: String,
    pub name: String,
    pub friends: i64,
    pub followers: i64,
    pub following: i64,
    pub joined: String,
    pub avatar: Option<DecodedImage>,
}

pub fn fetch_account_profile(user_id: i64, fallback_name: &str, fallback_display: &str) -> AccountProfileData {
    let mut name = fallback_name.to_owned();
    let mut display = fallback_display.to_owned();
    let mut joined = "—".to_owned();

    if let Ok(u) = get_public_json(&format!("https://users.roblox.com/v1/users/{user_id}")) {
        if let Some(n) = u.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            name = n.to_owned();
        }
        if let Some(d) = u.get("displayName").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            display = d.to_owned();
        }
        if let Some(created) = u.get("created").and_then(Value::as_str) {
            if let Some(yr) = created.get(..4).filter(|y| y.bytes().all(|b| b.is_ascii_digit())) {
                joined = yr.to_owned();
            }
        }
    }

    let count_of = |url: &str| -> i64 {
        get_public_json(url)
            .ok()
            .and_then(|v| v.get("count").and_then(Value::as_i64))
            .unwrap_or(0)
    };
    let friends = count_of(&format!("https://friends.roblox.com/v1/users/{user_id}/friends/count"));
    let followers = count_of(&format!("https://friends.roblox.com/v1/users/{user_id}/followers/count"));
    let following = count_of(&format!("https://friends.roblox.com/v1/users/{user_id}/followings/count"));

    let avatar_url = get_public_json(&format!(
        "https://thumbnails.roblox.com/v1/users/avatar-headshot?userIds={user_id}&size=150x150&format=Png&isCircular=false"
    ))
    .ok()
    .and_then(|v| {
        v.get("data")?
            .as_array()?
            .first()?
            .get("imageUrl")?
            .as_str()
            .map(str::to_owned)
    });
    let avatar = load_or_fetch_png("avatars", &user_id.to_string(), avatar_url.as_deref());

    AccountProfileData { display, name, friends, followers, following, joined, avatar }
}

/// Maps Roblox `userPresenceType` to `(sort_rank, rgb, subtitle, in_game)`.
/// Colors match SPEC 2 § 5: InGame `#22c55e`, Online `#00a2ff`, InStudio `#f59e0b`, Offline `#6b6b70`.
pub fn presence_meta(presence_type: i32, last_location: &str) -> (u8, [u8; 3], String, bool) {
    match presence_type {
        2 => {
            let sub = if last_location.trim().is_empty() {
                "In Game".to_owned()
            } else {
                last_location.trim().to_owned()
            };
            (0, [0x22, 0xc5, 0x5e], sub, true)
        }
        1 => (1, [0x00, 0xa2, 0xff], "Online".to_owned(), false),
        3 => (2, [0xf5, 0x9e, 0x0b], "Studio".to_owned(), false),
        _ => (3, [0x6b, 0x6b, 0x70], "Offline".to_owned(), false),
    }
}

#[derive(Clone)]
pub struct FriendData {
    pub id: i64,
    pub name: String,
    pub subtitle: String,
    pub rgb: [u8; 3],
    pub rank: u8,
    pub in_game: bool,
    pub place_id: Option<i64>,
    pub game_id: Option<String>,
    pub avatar: Option<DecodedImage>,
}

pub fn fetch_friends_with_presence(user_id: i64, cookie: Option<&str>) -> Result<Vec<FriendData>, String> {
    let friends_url = format!("https://friends.roblox.com/v1/users/{user_id}/friends");
    let friends_val = match cookie {
        Some(c) => match accounts::get_authed_roblox(&friends_url, c)
            .and_then(|r| r.into_json::<Value>().map_err(|e| e.to_string()))
        {
            Ok(v) => v,
            Err(e) if is_rate_limit_error(&e) => return Err(e),
            Err(_) => get_public_json(&friends_url)?,
        },
        None => get_public_json(&friends_url)?,
    };

    let raw_friends = friends_val
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if raw_friends.is_empty() {
        return Ok(Vec::new());
    }

    let mut entries: Vec<(i64, String)> = Vec::new();
    for item in raw_friends.iter().take(50) {
        let Some(id) = item.get("id").and_then(Value::as_i64).filter(|&i| i > 0) else {
            continue;
        };
        let label = item
            .get("displayName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| item.get("name").and_then(Value::as_str))
            .unwrap_or("Friend")
            .to_owned();
        entries.push((id, label));
    }

    let ids: Vec<i64> = entries.iter().map(|(id, _)| *id).collect();
    let presence_body = json!({ "userIds": ids }).to_string();
    let presence_url = "https://presence.roblox.com/v1/presence/users";
    let presence_val = match cookie {
        Some(c) => accounts::post_authed_roblox(presence_url, c, &presence_body)
            .and_then(|r| r.into_json::<Value>().map_err(|e| e.to_string()))
            .ok(),
        None => accounts::post_roblox_csrf(presence_url, &presence_body)
            .and_then(|r| r.into_json::<Value>().map_err(|e| e.to_string()))
            .ok(),
    };

    let mut pres_map: HashMap<i64, (i32, String, Option<i64>, Option<String>)> = HashMap::new();
    if let Some(arr) = presence_val.and_then(|v| v.get("userPresences").and_then(Value::as_array).cloned()) {
        for p in arr {
            let Some(uid) = p.get("userId").and_then(Value::as_i64) else { continue };
            let ptype = p.get("userPresenceType").and_then(Value::as_i64).unwrap_or(0) as i32;
            let loc = p.get("lastLocation").and_then(Value::as_str).unwrap_or("").to_owned();
            let place = p
                .get("placeId")
                .and_then(Value::as_i64)
                .or_else(|| p.get("rootPlaceId").and_then(Value::as_i64))
                .filter(|&id| id > 0);
            let game = p
                .get("gameId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            pres_map.insert(uid, (ptype, loc, place, game));
        }
    }

    let mut list: Vec<FriendData> = entries
        .into_iter()
        .map(|(id, name)| {
            let (ptype, loc, place_id, game_id) = pres_map.remove(&id).unwrap_or((0, String::new(), None, None));
            let (rank, rgb, subtitle, in_game) = presence_meta(ptype, &loc);
            FriendData { id, name, subtitle, rgb, rank, in_game, place_id, game_id, avatar: None }
        })
        .collect();

    list.sort_by(|a, b| a.rank.cmp(&b.rank).then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase())));

    // Fetch avatar headshots for the top 24 visible friends in one batch call
    let visible_ids: Vec<String> = list.iter().take(24).map(|f| f.id.to_string()).collect();
    if !visible_ids.is_empty() {
        let thumb_url = format!(
            "https://thumbnails.roblox.com/v1/users/avatar-headshot?userIds={}&size=150x150&format=Png&isCircular=false",
            visible_ids.join(",")
        );
        let mut url_map: HashMap<i64, String> = HashMap::new();
        if let Ok(v) = get_public_json(&thumb_url) {
            if let Some(arr) = v.get("data").and_then(Value::as_array) {
                for item in arr {
                    if let (Some(tid), Some(u)) = (
                        item.get("targetId").and_then(Value::as_i64),
                        item.get("imageUrl").and_then(Value::as_str),
                    ) {
                        url_map.insert(tid, u.to_owned());
                    }
                }
            }
        }
        for f in list.iter_mut().take(24) {
            let u = url_map.get(&f.id).map(String::as_str);
            f.avatar = load_or_fetch_png("avatars", &f.id.to_string(), u);
        }
    }

    Ok(list)
}

// ---- Join Game, Omni-Search & Sub Places ----

#[derive(Clone)]
pub struct SubPlaceData {
    pub place_id: i64,
    pub name: String,
    pub icon: Option<DecodedImage>,
}

pub struct GameDetails {
    pub place_id: i64,
    pub universe_id: i64,
    pub title: String,
    pub creator: String,
    pub playing: i64,
    pub likes: i64,
    pub icon_url: Option<String>,
    pub icon: Option<DecodedImage>,
    pub sub_places: Vec<SubPlaceData>,
}

/// Extracts `(root_place_id, universe_id, name)` of the top experience from Roblox's omni-search JSON.
pub fn parse_omni_search_top_game(val: &Value) -> Option<(i64, i64, String)> {
    let results = val.get("searchResults")?.as_array()?;
    for group in results {
        let Some(contents) = group.get("contents").and_then(Value::as_array) else {
            continue;
        };
        for item in contents {
            let root_place = item.get("rootPlaceId").and_then(Value::as_i64).filter(|&id| id > 0);
            let universe = item.get("universeId").and_then(Value::as_i64).filter(|&id| id > 0);
            if let (Some(p), Some(u)) = (root_place, universe) {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
                return Some((p, u, name));
            }
        }
    }
    None
}

/// Resolves a numeric place ID, `roblox.com/games/<id>` URL, or keyword query (via omni-search)
/// into full game metadata, votes, cached icon, and Sub Places list.
pub fn resolve_game_query(query: &str) -> Result<GameDetails, String> {
    let q = query.trim();
    if q.is_empty() {
        return Err("Enter a Place ID, game link, or game name.".into());
    }

    let (place_id, universe_id, fallback_name) = if let Some((pid, _, _)) = links::parse_place_target(q, "") {
        let u_val = get_public_json(&format!(
            "https://apis.roblox.com/universes/v1/places/{pid}/universe"
        ))?;
        let uid = u_val
            .get("universeId")
            .and_then(Value::as_i64)
            .filter(|&id| id > 0)
            .ok_or_else(|| format!("Could not find Roblox universe for place {pid}."))?;
        (pid, uid, String::new())
    } else {
        let search_url = format!(
            "https://apis.roblox.com/search-api/omni-search?searchQuery={}&pageType=all&sessionId=muttstrap",
            links::encode(q)
        );
        let s_val = get_public_json(&search_url)?;
        parse_omni_search_top_game(&s_val)
            .ok_or_else(|| format!("No Roblox experience found for \"{q}\"."))?
    };

    let mut title = if fallback_name.is_empty() { "[TITLE UNAVAILABLE]".to_owned() } else { fallback_name };
    let mut creator = "[UNKNOWN]".to_owned();
    let mut playing = 0i64;
    let mut resolved_place = place_id;

    if let Ok(g_val) = get_public_json(&format!("https://games.roblox.com/v1/games?universeIds={universe_id}")) {
        if let Some(g) = g_val.get("data").and_then(Value::as_array).and_then(|a| a.first()) {
            if let Some(n) = g.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                title = n.to_owned();
            }
            if let Some(c) = g.get("creator").and_then(|cr| cr.get("name")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                creator = c.to_owned();
            }
            playing = g.get("playing").and_then(Value::as_i64).unwrap_or(0);
            if resolved_place <= 0 {
                if let Some(rp) = g.get("rootPlaceId").and_then(Value::as_i64).filter(|&id| id > 0) {
                    resolved_place = rp;
                }
            }
        }
    }

    let likes = get_public_json(&format!("https://games.roblox.com/v1/games/votes?universeIds={universe_id}"))
        .ok()
        .and_then(|v| v.get("data")?.as_array()?.first()?.get("upVotes")?.as_i64())
        .unwrap_or(0);

    let icon_url = get_public_json(&format!(
        "https://thumbnails.roblox.com/v1/games/icons?universeIds={universe_id}&size=256x256&format=Png&isCircular=false"
    ))
    .ok()
    .and_then(|v| {
        v.get("data")?
            .as_array()?
            .first()?
            .get("imageUrl")?
            .as_str()
            .map(str::to_owned)
    });
    let icon = load_or_fetch_png("games", &format!("u_{universe_id}"), icon_url.as_deref());

    // Sub Places for this universe
    let mut sub_places: Vec<SubPlaceData> = Vec::new();
    if let Ok(sp_val) = get_public_json(&format!(
        "https://develop.roblox.com/v1/universes/{universe_id}/places?isUniverseCreation=false&limit=25&sortOrder=Asc"
    )) {
        if let Some(arr) = sp_val.get("data").and_then(Value::as_array) {
            for item in arr {
                let Some(sp_id) = item.get("id").and_then(Value::as_i64).filter(|&id| id > 0) else {
                    continue;
                };
                let sp_name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&title)
                    .to_owned();
                sub_places.push(SubPlaceData { place_id: sp_id, name: sp_name, icon: None });
            }
        }
    }

    if !sub_places.is_empty() {
        let sp_ids: Vec<String> = sub_places.iter().take(25).map(|s| s.place_id.to_string()).collect();
        let mut sp_urls: HashMap<i64, String> = HashMap::new();
        if let Ok(v) = get_public_json(&format!(
            "https://thumbnails.roblox.com/v1/places/gameicons?placeIds={}&size=150x150&format=Png&isCircular=false",
            sp_ids.join(",")
        )) {
            if let Some(arr) = v.get("data").and_then(Value::as_array) {
                for item in arr {
                    if let (Some(tid), Some(u)) = (
                        item.get("targetId").and_then(Value::as_i64),
                        item.get("imageUrl").and_then(Value::as_str),
                    ) {
                        sp_urls.insert(tid, u.to_owned());
                    }
                }
            }
        }
        for sp in &mut sub_places {
            let u = sp_urls.get(&sp.place_id).map(String::as_str);
            sp.icon = load_or_fetch_png("games", &format!("p_{}", sp.place_id), u);
        }
    }

    Ok(GameDetails {
        place_id: resolved_place,
        universe_id,
        title,
        creator,
        playing,
        likes,
        icon_url,
        icon,
        sub_places,
    })
}

/// Game picture for one place: disk cache first, then Roblox's thumbnail API (Home "Recent servers").
pub(crate) fn place_icon(place_id: i64) -> Option<DecodedImage> {
    let key = format!("p_{place_id}");
    if let Some(img) = load_or_fetch_png("games", &key, None) {
        return Some(img);
    }
    let v = get_public_json(&format!(
        "https://thumbnails.roblox.com/v1/places/gameicons?placeIds={place_id}&size=150x150&format=Png&isCircular=false"
    ))
    .ok()?;
    let url = v.get("data")?.as_array()?.first()?.get("imageUrl")?.as_str()?.to_owned();
    load_or_fetch_png("games", &key, Some(&url))
}

// ---- Continue Playing MRU & Popular Games Cache ----

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PlayedGame {
    pub place_id: i64,
    #[serde(default)]
    pub universe_id: Option<i64>,
    pub name: String,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub last_played_ms: u64,
}

pub fn played_games_path() -> PathBuf {
    settings::app_dir().join("played-games.json")
}

pub fn popular_games_cache_path() -> PathBuf {
    settings::app_dir().join("popular-games-cache.json")
}

pub fn load_played_games(path: &Path) -> Vec<PlayedGame> {
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let mut list = serde_json::from_slice::<Vec<PlayedGame>>(body).unwrap_or_default();
    list.truncate(MAX_PLAYED_GAMES);
    list
}

/// Inserts or promotes `place_id` to the front of `played-games.json` (cap 20, written atomically).
pub fn record_played_game(
    path: &Path,
    place_id: i64,
    universe_id: Option<i64>,
    name: &str,
    icon_url: Option<String>,
) {
    if place_id <= 0 {
        return;
    }
    let mut list = load_played_games(path);
    let prev = list.iter().find(|g| g.place_id == place_id).cloned();
    list.retain(|g| g.place_id != place_id);

    let clean_name = if !name.trim().is_empty() && name != "[TITLE UNAVAILABLE]" {
        name.trim().to_owned()
    } else if let Some(p) = &prev {
        p.name.clone()
    } else {
        BUILTIN_GAMES
            .iter()
            .find(|(_, id, _)| *id == place_id)
            .map(|(n, _, _)| (*n).to_owned())
            .unwrap_or_else(|| format!("Place {place_id}"))
    };

    let entry = PlayedGame {
        place_id,
        universe_id: universe_id.or_else(|| prev.as_ref().and_then(|p| p.universe_id)),
        name: clean_name,
        icon_url: icon_url.or_else(|| prev.and_then(|p| p.icon_url)),
        last_played_ms: accounts::now_unix_ms(),
    };
    list.insert(0, entry);
    list.truncate(MAX_PLAYED_GAMES);
    if let Ok(bytes) = serde_json::to_vec_pretty(&list) {
        let _ = settings::write_atomic(path, &bytes);
    }
}

fn save_popular_cache(path: &Path, entries: &[PlayedGame]) {
    if let Ok(bytes) = serde_json::to_vec_pretty(entries) {
        let _ = settings::write_atomic(path, &bytes);
    }
}

fn builtin_fallback_games() -> Vec<PlayedGame> {
    BUILTIN_GAMES
        .iter()
        .map(|(name, place_id, _)| PlayedGame {
            place_id: *place_id,
            universe_id: None,
            name: (*name).to_owned(),
            icon_url: None,
            last_played_ms: 0,
        })
        .collect()
}

fn asset_index_for_place(place_id: i64, fallback_idx: usize) -> i32 {
    BUILTIN_GAMES
        .iter()
        .find(|(_, id, _)| *id == place_id)
        .map(|(_, _, idx)| *idx)
        .unwrap_or((fallback_idx % BUILTIN_GAMES.len()) as i32)
}

fn load_tile_models(played_path: &Path, popular_path: &Path) -> Vec<HomeGameTile> {
    let mru = load_played_games(played_path);
    let source = if !mru.is_empty() {
        mru
    } else {
        let cached = load_played_games(popular_path);
        if cached.is_empty() { builtin_fallback_games() } else { cached }
    };

    source
        .into_iter()
        .enumerate()
        .map(|(i, g)| {
            let cached_img = load_or_fetch_png("games", &format!("p_{}", g.place_id), None)
                .or_else(|| g.universe_id.and_then(|u| load_or_fetch_png("games", &format!("u_{u}"), None)));
            let (icon, has_icon) = match cached_img {
                Some(d) => (d.to_slint(), true),
                None => (Image::default(), false),
            };
            HomeGameTile {
                place_id: g.place_id.to_string().into(),
                name: g.name.into(),
                icon,
                has_icon,
                asset_index: asset_index_for_place(g.place_id, i),
            }
        })
        .collect()
}

// ---- Home Page UI Wiring ----

struct HomeRuntime {
    accounts_path: PathBuf,
    played_path: PathBuf,
    popular_path: PathBuf,
    game_req_gen: AtomicU64,
    friends_req_gen: AtomicU64,
    friends_retry_attempt: AtomicU32,
    friends_busy: AtomicBool,
    login_cancel: Mutex<Arc<AtomicBool>>,
    server_browser_place_id: Mutex<i64>,
    server_browser_cursor: Mutex<Option<String>>,
}

thread_local! {
    static GAME_DEBOUNCE_TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    static FRIENDS_BACKOFF_TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    static FRIENDS_PERIODIC_TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
}

/// Production Home page wiring invoked from `src/main.rs` via `accounts::wire(&app, &store)`.
/// Settings key: the place Join Game opens with.
const DEFAULT_GAME_KEY: &str = "homeDefaultGame";
/// The Strongest Battlegrounds, until the user picks their own default.
const DEFAULT_GAME: &str = "10449761463";

pub fn wire_home(app: &AppWindow, store: &Arc<Settings>) {
    let auto_fetch = std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none();
    // Join Game opens on the saved default game (set before wiring: the first resolve reads game-id)
    let hs = app.global::<HomeState>();
    let default_game = store.get_str(DEFAULT_GAME_KEY, DEFAULT_GAME);
    let default_game = if default_game.trim().parse::<i64>().is_ok_and(|id| id > 0) { default_game.trim().to_owned() } else { DEFAULT_GAME.to_owned() };
    hs.set_default_game(default_game.as_str().into());
    hs.set_game_id(default_game.as_str().into());
    hs.set_resolved_place_id(default_game.as_str().into());
    let (weak, st) = (app.as_weak(), store.clone());
    hs.on_set_default_game(move || {
        let Some(a) = weak.upgrade() else { return };
        let hs = a.global::<HomeState>();
        let place = hs.get_resolved_place_id().trim().to_owned();
        if place.parse::<i64>().is_ok_and(|id| id > 0) {
            st.set(DEFAULT_GAME_KEY, Value::from(place.as_str()));
            let _ = st.save();
            hs.set_default_game(place.into());
        }
    });
    wire_home_inner(
        app,
        AccountStore::default_path(),
        played_games_path(),
        popular_games_cache_path(),
        auto_fetch,
    );
}

fn wire_home_inner(
    app: &AppWindow,
    accounts_path: PathBuf,
    played_path: PathBuf,
    popular_path: PathBuf,
    auto_fetch: bool,
) {
    let rt = Arc::new(HomeRuntime {
        accounts_path,
        played_path,
        popular_path,
        game_req_gen: AtomicU64::new(0),
        friends_req_gen: AtomicU64::new(0),
        friends_retry_attempt: AtomicU32::new(0),
        friends_busy: AtomicBool::new(false),
        login_cancel: Mutex::new(Arc::new(AtomicBool::new(false))),
        server_browser_place_id: Mutex::new(0),
        server_browser_cursor: Mutex::new(None),
    });

    // Populate initial offline state (saved accounts + Continue Playing tiles)
    sync_accounts_ui(app, &rt.accounts_path);
    let initial_tiles = load_tile_models(&rt.played_path, &rt.popular_path);
    app.global::<HomeState>()
        .set_game_tiles(ModelRc::new(VecModel::from(initial_tiles)));

    let hs = app.global::<HomeState>();

    // 1. Refresh Account (+ Friends)
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_refresh_account(move || {
            let Some(a) = weak.upgrade() else { return };
            sync_accounts_ui(&a, &rt.accounts_path);
            spawn_refresh_account_and_friends(&weak, &rt);
        });
    }

    // 2. Refresh Friends only
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_refresh_friends(move || {
            spawn_refresh_friends(&weak, &rt);
        });
    }

    // 3. Click Friend tile
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_click_friend(move |idx| {
            let Some(a) = weak.upgrade() else { return };
            let hs = a.global::<HomeState>();
            let Some(friend) = hs.get_friends().row_data(idx as usize) else { return };
            if friend.in_game && !friend.place_id.is_empty() {
                hs.set_game_id(friend.place_id.clone());
                hs.set_server_id(friend.game_id.clone());
                hs.set_resolved_place_id(friend.place_id.clone());
                hs.set_server_status(format!("Selected {}'s server — click PLAY to join", friend.name).into());
                hs.set_server_status_error(false);
                hs.set_server_searching(false);
                spawn_resolve_game(&weak, &rt, friend.place_id.to_string());
            } else {
                hs.set_friends_status(format!("{} is currently {}.", friend.name, friend.subtitle).into());
                hs.set_friends_status_error(false);
            }
        });
    }

    // 4. Debounced Game Search edit
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_game_query_edited(move |query| {
            let q = query.trim().to_owned();
            if q.is_empty() {
                return;
            }
            let weak = weak.clone();
            let rt = rt.clone();
            let timer = slint::Timer::default();
            timer.start(slint::TimerMode::SingleShot, Duration::from_millis(GAME_DEBOUNCE_MS), move || {
                spawn_resolve_game(&weak, &rt, q.clone());
            });
            GAME_DEBOUNCE_TIMER.with(|slot| *slot.borrow_mut() = Some(timer));
        });
    }

    // 5. Explicit Resolve Game (Enter)
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_resolve_game(move |query| {
            spawn_resolve_game(&weak, &rt, query.to_string());
        });
    }

    // 6. Join Game PLAY button
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_play_game(move || {
            let Some(a) = weak.upgrade() else { return };
            let hs = a.global::<HomeState>();
            let game_input = hs.get_game_id().trim().to_owned();
            let server_input = hs.get_server_id().trim().to_owned();
            let title = hs.get_game_title().to_string();
            if game_input.is_empty() {
                hs.set_server_status(links::JOIN_INVALID.into());
                hs.set_server_status_error(true);
                return;
            }
            let store = AccountStore::load(rt.accounts_path.clone());
            if let Some(account) = store.current().cloned() {
                hs.set_server_status(format!("Minting ticket for {}...", account.display).into());
                hs.set_server_status_error(false);
                hs.set_server_searching(true);
                let weak = weak.clone();
                let rt = rt.clone();
                thread::spawn(move || {
                    let result = launch_with_saved_account(&account, &game_input, &server_input, &title, &rt);
                    let _ = weak.upgrade_in_event_loop(move |a| {
                        let hs = a.global::<HomeState>();
                        hs.set_server_searching(false);
                        match result {
                            Ok(msg) => {
                                hs.set_server_status(msg.into());
                                hs.set_server_status_error(false);
                                let tiles = load_tile_models(&rt.played_path, &rt.popular_path);
                                hs.set_game_tiles(ModelRc::new(VecModel::from(tiles)));
                            }
                            Err(err) => {
                                hs.set_server_status(err.into());
                                hs.set_server_status_error(true);
                            }
                        }
                    });
                });
            } else if let Some((pid, _, _)) = links::parse_place_target(&game_input, &server_input) {
                record_played_game(&rt.played_path, pid, None, &title, None);
                let tiles = load_tile_models(&rt.played_path, &rt.popular_path);
                hs.set_game_tiles(ModelRc::new(VecModel::from(tiles)));
                a.invoke_join_game(game_input.into(), server_input.into());
            } else if links::parse_roblox_web_link(&game_input).is_some() {
                a.invoke_join_game(game_input.into(), server_input.into());
            } else {
                // Keyword Play without saved account: resolve via omni-search then hand placeId to main::join_handler
                hs.set_server_status("Searching Roblox...".into());
                hs.set_server_status_error(false);
                hs.set_server_searching(true);
                let weak = weak.clone();
                let rt = rt.clone();
                thread::spawn(move || {
                    let res = resolve_game_query(&game_input);
                    let _ = weak.upgrade_in_event_loop(move |a| {
                        let hs = a.global::<HomeState>();
                        hs.set_server_searching(false);
                        match res {
                            Ok(details) => {
                                record_played_game(
                                    &rt.played_path,
                                    details.place_id,
                                    Some(details.universe_id),
                                    &details.title,
                                    details.icon_url.clone(),
                                );
                                apply_game_details(&a, &details);
                                let tiles = load_tile_models(&rt.played_path, &rt.popular_path);
                                hs.set_game_tiles(ModelRc::new(VecModel::from(tiles)));
                                a.invoke_join_game(details.place_id.to_string().into(), server_input.into());
                            }
                            Err(e) => {
                                hs.set_server_status(e.into());
                                hs.set_server_status_error(true);
                            }
                        }
                    });
                });
            }
        });
    }

    // 7. Earth button -> ServerBrowserClient::find_best_server
    {
        let weak = app.as_weak();
        hs.on_find_best_server(move || {
            let Some(a) = weak.upgrade() else { return };
            let hs = a.global::<HomeState>();
            let place_id = parse_active_place_id(&hs);
            let Some(place_id) = place_id else {
                hs.set_server_status("Select or resolve a valid game before searching servers.".into());
                hs.set_server_status_error(true);
                return;
            };
            if hs.get_ping_searching() {
                return;
            }
            let region_pref = RegionPref::from_label(&hs.get_region_pref());
            // its own busy flag: Play / friend joins clear server-searching and must not end this search
            hs.set_ping_searching(true);
            hs.set_server_status_error(false);
            hs.set_server_status("Finding the lowest-ping server...".into());
            hs.set_search_progress(0.0);
            hs.set_search_detail("Starting...".into());
            hs.set_search_eta("".into());
            let weak = weak.clone();
            thread::spawn(move || {
                let weak_p = weak.clone();
                let progress = move |frac: f32, text: &str, eta: Option<u64>| {
                    let text = text.to_owned();
                    let _ = weak_p.upgrade_in_event_loop(move |a| {
                        let hs = a.global::<HomeState>();
                        if frac >= 0.0 {
                            hs.set_search_progress(frac);
                        }
                        hs.set_search_detail(text.into());
                        let eta = eta.map_or(String::new(), |s| if s >= 60 { format!("~{} min {} s left", s / 60, s % 60) } else { format!("~{s} s left") });
                        hs.set_search_eta(eta.into());
                    });
                };
                let res = crate::lowest_ping::find_lowest(place_id, region_pref, &progress);
                let _ = weak.upgrade_in_event_loop(move |a| {
                    let hs = a.global::<HomeState>();
                    hs.set_ping_searching(false);
                    // the user switched game meanwhile: this server belongs to the old one
                    if parse_active_place_id(&hs) != Some(place_id) {
                        return;
                    }
                    match res {
                        Ok(best) => {
                            let status = server_browser::format_best_server_status(&best);
                            hs.set_server_id(best.id.into());
                            hs.set_server_status(status.into());
                            hs.set_server_status_error(false);
                        }
                        Err(e) => {
                            hs.set_server_status(e.into());
                            hs.set_server_status_error(true);
                        }
                    }
                });
            });
        });
    }

    // 8. Sub Place Play button
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_play_sub_place(move |sub_place_id| {
            let Some(a) = weak.upgrade() else { return };
            let Ok(pid) = sub_place_id.trim().parse::<i64>() else { return };
            if pid <= 0 {
                return;
            }
            let hs = a.global::<HomeState>();
            let sub_name = (0..hs.get_sub_places().row_count())
                .filter_map(|i| hs.get_sub_places().row_data(i))
                .find(|s| s.place_id == sub_place_id)
                .map(|s| s.name.to_string())
                .unwrap_or_default();
            record_played_game(&rt.played_path, pid, None, &sub_name, None);
            let tiles = load_tile_models(&rt.played_path, &rt.popular_path);
            hs.set_game_tiles(ModelRc::new(VecModel::from(tiles)));

            let store = AccountStore::load(rt.accounts_path.clone());
            if let Some(account) = store.current().cloned() {
                hs.set_server_status(format!("Launching sub place {pid} as {}...", account.display).into());
                hs.set_server_status_error(false);
                hs.set_server_searching(true);
                let weak = weak.clone();
                thread::spawn(move || {
                    let target = LaunchTarget::Play { place_id: pid, job_id: None, link_code: None };
                    let res = accounts::launch_account(&account, &target);
                    let _ = weak.upgrade_in_event_loop(move |a| {
                        let hs = a.global::<HomeState>();
                        hs.set_server_searching(false);
                        match res {
                            Ok(()) => {
                                hs.set_server_status(format!("Launched sub place {pid}").into());
                                hs.set_server_status_error(false);
                            }
                            Err(e) => {
                                hs.set_server_status(e.into());
                                hs.set_server_status_error(true);
                            }
                        }
                    });
                });
            } else {
                // Uses links::place_url(pid, None, None) through main's join handler
                let _url = links::place_url(pid, None, None);
                a.invoke_join_game(pid.to_string().into(), "".into());
            }
        });
    }

    // 9. Select a Continue Playing tile
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_select_game_tile(move |place_id| {
            let Some(a) = weak.upgrade() else { return };
            let hs = a.global::<HomeState>();
            hs.set_game_id(place_id.clone());
            hs.set_resolved_place_id(place_id.clone());
            hs.set_server_id("".into());
            hs.set_server_status("".into());
            hs.set_server_status_error(false);
            spawn_resolve_game(&weak, &rt, place_id.to_string());
        });
    }

    // 9b. 1-click Play on a Continue Playing / Popular game tile (works without Muttstrap login!)
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_play_game_tile(move |place_id| {
            let Some(a) = weak.upgrade() else { return };
            let Ok(pid) = place_id.trim().parse::<i64>() else { return };
            if pid <= 0 {
                return;
            }
            let hs = a.global::<HomeState>();
            hs.set_game_id(place_id.clone());
            hs.set_resolved_place_id(place_id.clone());
            hs.set_server_id("".into());
            let tile_name = (0..hs.get_game_tiles().row_count())
                .filter_map(|i| hs.get_game_tiles().row_data(i))
                .find(|t| t.place_id == place_id)
                .map(|t| t.name.to_string())
                .unwrap_or_default();
            if !tile_name.is_empty() {
                record_played_game(&rt.played_path, pid, None, &tile_name, None);
            }
            let store = AccountStore::load(rt.accounts_path.clone());
            if let Some(account) = store.current().cloned() {
                hs.set_server_searching(true);
                hs.set_server_status(format!("Launching as {}...", account.display).into());
                hs.set_server_status_error(false);
                let weak = weak.clone();
                thread::spawn(move || {
                    let target = LaunchTarget::Play { place_id: pid, job_id: None, link_code: None };
                    let res = accounts::launch_account(&account, &target);
                    let _ = weak.upgrade_in_event_loop(move |a| {
                        let hs = a.global::<HomeState>();
                        hs.set_server_searching(false);
                        match res {
                            Ok(()) => {
                                hs.set_server_status(format!("Launched {pid}").into());
                                hs.set_server_status_error(false);
                            }
                            Err(e) => {
                                hs.set_server_status(e.into());
                                hs.set_server_status_error(true);
                            }
                        }
                    });
                });
            } else {
                // Launches via standard roblox://experiences/start?placeId=<pid> without requiring Muttstrap login
                hs.set_server_status(format!("Launching place {pid}...").into());
                hs.set_server_status_error(false);
                a.invoke_join_game(pid.to_string().into(), "".into());
            }
        });
    }

    // 10. Refresh Continue Playing / Popular games cache
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_refresh_games(move || {
            let weak = weak.clone();
            let rt = rt.clone();
            thread::spawn(move || {
                let mut mru = load_played_games(&rt.played_path);
                let use_mru = !mru.is_empty();
                let mut games = if use_mru { mru.clone() } else { builtin_fallback_games() };
                let pids: Vec<String> = games.iter().map(|g| g.place_id.to_string()).collect();
                let mut url_map: HashMap<i64, String> = HashMap::new();
                if let Ok(v) = get_public_json(&format!(
                    "https://thumbnails.roblox.com/v1/places/gameicons?placeIds={}&size=150x150&format=Png&isCircular=false",
                    pids.join(",")
                )) {
                    if let Some(arr) = v.get("data").and_then(Value::as_array) {
                        for item in arr {
                            if let (Some(tid), Some(u)) = (
                                item.get("targetId").and_then(Value::as_i64),
                                item.get("imageUrl").and_then(Value::as_str),
                            ) {
                                url_map.insert(tid, u.to_owned());
                            }
                        }
                    }
                }
                let mut decoded: Vec<(PlayedGame, Option<DecodedImage>)> = Vec::with_capacity(games.len());
                for g in &mut games {
                    if let Some(u) = url_map.get(&g.place_id) {
                        g.icon_url = Some(u.clone());
                    }
                    let img = load_or_fetch_png("games", &format!("p_{}", g.place_id), g.icon_url.as_deref());
                    decoded.push((g.clone(), img));
                }
                if use_mru {
                    mru = games;
                    if let Ok(bytes) = serde_json::to_vec_pretty(&mru) {
                        let _ = settings::write_atomic(&rt.played_path, &bytes);
                    }
                } else {
                    save_popular_cache(&rt.popular_path, &games);
                }
                let _ = weak.upgrade_in_event_loop(move |a| {
                    let tiles: Vec<HomeGameTile> = decoded
                        .into_iter()
                        .enumerate()
                        .map(|(i, (g, img))| {
                            let (icon, has_icon) = match img {
                                Some(d) => (d.to_slint(), true),
                                None => (Image::default(), false),
                            };
                            HomeGameTile {
                                place_id: g.place_id.to_string().into(),
                                name: g.name.into(),
                                icon,
                                has_icon,
                                asset_index: asset_index_for_place(g.place_id, i),
                            }
                        })
                        .collect();
                    a.global::<HomeState>()
                        .set_game_tiles(ModelRc::new(VecModel::from(tiles)));
                });
            });
        });
    }

    // 11. Region & Server Size dropdown changes
    {
        let weak = app.as_weak();
        hs.on_region_changed(move |val| {
            if let Some(a) = weak.upgrade() {
                let pref = RegionPref::from_label(&val);
                a.global::<HomeState>().set_region_pref(pref.display_label().into());
            }
        });
    }
    {
        let weak = app.as_weak();
        hs.on_server_size_changed(move |val| {
            if let Some(a) = weak.upgrade() {
                a.global::<HomeState>().set_server_size_pref(val);
            }
        });
    }

    // 12. Open Account Manager modal
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_open_accounts_dialog(move || {
            let Some(a) = weak.upgrade() else { return };
            sync_accounts_ui(&a, &rt.accounts_path);
            let hs = a.global::<HomeState>();
            hs.set_confirm_remove_id("".into());
            hs.set_account_action_status("".into());
            hs.set_dialog("accounts".into());
        });
    }

    // 13. Close any dialog
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_close_dialog(move || {
            rt.login_cancel.lock().unwrap().store(true, Ordering::SeqCst);
            if let Some(a) = weak.upgrade() {
                let hs = a.global::<HomeState>();
                hs.set_login_busy(false);
                hs.set_confirm_remove_id("".into());
                hs.set_dialog("".into());
            }
        });
    }

    // 14. Select account
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_select_account(move |id_str| {
            let Ok(id) = id_str.trim().parse::<i64>() else { return };
            let mut store = AccountStore::load(rt.accounts_path.clone());
            let Some(a) = weak.upgrade() else { return };
            match store.select(id) {
                Ok(()) => {
                    sync_accounts_ui(&a, &rt.accounts_path);
                    a.global::<HomeState>().set_account_action_status("Switched active account.".into());
                    spawn_refresh_account_and_friends(&weak, &rt);
                }
                Err(e) => a.global::<HomeState>().set_account_action_status(e.into()),
            }
        });
    }

    // 15. Remove account
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_remove_account(move |id_str| {
            let Ok(id) = id_str.trim().parse::<i64>() else { return };
            let mut store = AccountStore::load(rt.accounts_path.clone());
            let Some(a) = weak.upgrade() else { return };
            match store.remove(id) {
                Ok(()) => {
                    sync_accounts_ui(&a, &rt.accounts_path);
                    let hs = a.global::<HomeState>();
                    hs.set_account_action_status("Removed account.".into());
                    if hs.get_has_account() {
                        spawn_refresh_account_and_friends(&weak, &rt);
                    } else {
                        hs.set_friends(ModelRc::new(VecModel::default()));
                        hs.set_account_has_avatar(false);
                    }
                }
                Err(e) => a.global::<HomeState>().set_account_action_status(e.into()),
            }
        });
    }

    // 16. Launch account to Roblox Home
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_launch_account_home(move |id_str| {
            let Ok(id) = id_str.trim().parse::<i64>() else { return };
            let store = AccountStore::load(rt.accounts_path.clone());
            let Some(acct) = store.all().iter().find(|a| a.id == id).cloned() else { return };
            if let Some(a) = weak.upgrade() {
                a.global::<HomeState>()
                    .set_account_action_status(format!("Launching {} to Roblox Home...", acct.display).into());
            }
            let weak = weak.clone();
            thread::spawn(move || {
                let res = accounts::launch_account(&acct, &LaunchTarget::Home);
                let _ = weak.upgrade_in_event_loop(move |a| {
                    let msg = match res {
                        Ok(()) => format!("Launched {} to Roblox Home.", acct.display),
                        Err(e) => e,
                    };
                    a.global::<HomeState>().set_account_action_status(msg.into());
                });
            });
        });
    }

    // 17. Update per-account Version Profile ID
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_update_account_profile(move |id_str, profile_id| {
            let Ok(id) = id_str.trim().parse::<i64>() else { return };
            let mut store = AccountStore::load(rt.accounts_path.clone());
            let Some(a) = weak.upgrade() else { return };
            match store.set_version_profile(id, Some(profile_id.to_string())) {
                Ok(()) => {
                    sync_accounts_ui(&a, &rt.accounts_path);
                    a.global::<HomeState>().set_account_action_status("Saved account version profile.".into());
                }
                Err(e) => a.global::<HomeState>().set_account_action_status(e.into()),
            }
        });
    }

    // 18. Bulk Launch All saved accounts (>= 2s delay)
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_bulk_launch_all(move || {
            let Some(a) = weak.upgrade() else { return };
            let store = AccountStore::load(rt.accounts_path.clone());
            let all = store.all().to_vec();
            if all.is_empty() {
                return;
            }
            let hs = a.global::<HomeState>();
            let target = match parse_active_place_id(&hs) {
                Some(place_id) => LaunchTarget::Play {
                    place_id,
                    job_id: Some(hs.get_server_id().trim().to_owned()).filter(|s| !s.is_empty()),
                    link_code: None,
                },
                None => LaunchTarget::Home,
            };
            hs.set_account_action_status(format!("Starting bulk launch for {} accounts...", all.len()).into());
            let weak = weak.clone();
            thread::spawn(move || {
                accounts::bulk_launch_accounts(&all, &target, 2, |msg| {
                    let msg = msg.to_owned();
                    let _ = weak.upgrade_in_event_loop(move |a| {
                        a.global::<HomeState>().set_account_action_status(msg.into());
                    });
                });
            });
        });
    }

    // 19. Explicit Reset for unreadable/corrupt accounts.json
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_reset_unreadable_accounts(move || {
            let mut store = AccountStore::load(rt.accounts_path.clone());
            let Some(a) = weak.upgrade() else { return };
            match store.force_reset_and_save() {
                Ok(()) => {
                    sync_accounts_ui(&a, &rt.accounts_path);
                    a.global::<HomeState>()
                        .set_account_action_status("Reset accounts.json. You can now add an account.".into());
                }
                Err(e) => a.global::<HomeState>().set_account_action_status(e.into()),
            }
        });
    }

    // 20. Start Roblox Cross-Device Login flow (worker-thread poll every 3s with cancel flag)
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_start_device_login(move || {
            let cancel = Arc::new(AtomicBool::new(false));
            {
                let mut guard = rt.login_cancel.lock().unwrap();
                guard.store(true, Ordering::SeqCst);
                *guard = cancel.clone();
            }
            if let Some(a) = weak.upgrade() {
                let hs = a.global::<HomeState>();
                hs.set_dialog("login".into());
                hs.set_login_code("".into());
                hs.set_login_status("Requesting Cross-Device Login code from Roblox...".into());
                hs.set_login_error(false);
                hs.set_login_busy(true);
            }
            let weak = weak.clone();
            let rt = rt.clone();
            thread::spawn(move || {
                let challenge = match accounts::start_cross_device_login() {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = weak.upgrade_in_event_loop(move |a| {
                            let hs = a.global::<HomeState>();
                            hs.set_login_busy(false);
                            hs.set_login_error(true);
                            hs.set_login_status(e.into());
                        });
                        return;
                    }
                };

                let code_display = challenge.code.clone();
                let _ = weak.upgrade_in_event_loop(move |a| {
                    let hs = a.global::<HomeState>();
                    hs.set_login_code(code_display.into());
                    hs.set_login_status("Waiting for approval on roblox.com/crossdevicelogin/ConfirmCode...".into());
                    hs.set_login_error(false);
                });

                // Poll every 3 s until Validated / Cancelled / Expired / user cancels (max ~10 minutes)
                for _ in 0..200 {
                    for _ in 0..30 {
                        if cancel.load(Ordering::SeqCst) {
                            return;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                    if cancel.load(Ordering::SeqCst) {
                        return;
                    }
                    match accounts::poll_cross_device_login(&challenge.code, &challenge.private_key) {
                        Ok(DeviceLoginPoll::Pending) => continue,
                        Ok(DeviceLoginPoll::Validated) => {
                            let allow_overwrite = AccountStore::load(rt.accounts_path.clone()).is_unreadable();
                            let completed = if !allow_overwrite && rt.accounts_path == AccountStore::default_path() {
                                accounts::complete_cross_device_login(&challenge.code, &challenge.private_key)
                            } else {
                                accounts::complete_cross_device_login_into(
                                    &challenge.code,
                                    &challenge.private_key,
                                    &rt.accounts_path,
                                    allow_overwrite,
                                )
                            };
                            let weak2 = weak.clone();
                            let rt2 = rt.clone();
                            let _ = weak.upgrade_in_event_loop(move |a| {
                                let hs = a.global::<HomeState>();
                                hs.set_login_busy(false);
                                match completed {
                                    Ok(summary) => {
                                        sync_accounts_ui(&a, &rt2.accounts_path);
                                        hs.set_login_status(format!("Signed in as {}!", summary.display).into());
                                        hs.set_login_error(false);
                                        hs.set_dialog("".into());
                                        spawn_refresh_account_and_friends(&weak2, &rt2);
                                    }
                                    Err(e) => {
                                        hs.set_login_error(true);
                                        hs.set_login_status(e.into());
                                    }
                                }
                            });
                            return;
                        }
                        Ok(DeviceLoginPoll::Cancelled) => {
                            let _ = weak.upgrade_in_event_loop(move |a| {
                                let hs = a.global::<HomeState>();
                                hs.set_login_busy(false);
                                hs.set_login_error(true);
                                hs.set_login_status("Sign-in was cancelled on the approving device.".into());
                            });
                            return;
                        }
                        Ok(DeviceLoginPoll::Expired) => {
                            let _ = weak.upgrade_in_event_loop(move |a| {
                                let hs = a.global::<HomeState>();
                                hs.set_login_busy(false);
                                hs.set_login_error(true);
                                hs.set_login_status("Code expired. Click New Code to try again.".into());
                            });
                            return;
                        }
                        Err(e) => {
                            let _ = weak.upgrade_in_event_loop(move |a| {
                                let hs = a.global::<HomeState>();
                                hs.set_login_busy(false);
                                hs.set_login_error(true);
                                hs.set_login_status(e.into());
                            });
                            return;
                        }
                    }
                }
            });
        });
    }

    // 21. Cancel Cross-Device Login
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_cancel_device_login(move || {
            rt.login_cancel.lock().unwrap().store(true, Ordering::SeqCst);
            if let Some(a) = weak.upgrade() {
                let hs = a.global::<HomeState>();
                hs.set_login_busy(false);
                hs.set_dialog("accounts".into());
            }
        });
    }

    // 22. Open Roblox Cross-Device Login page in system browser
    hs.on_open_cross_device_url(|| {
        win::open_in_browser(CROSS_DEVICE_URL);
    });

    // 23. Open Public Server Browser modal
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_open_server_browser(move || {
            let Some(a) = weak.upgrade() else { return };
            let hs = a.global::<HomeState>();
            let Some(place_id) = parse_active_place_id(&hs) else {
                hs.set_server_status("Select or resolve a valid game first.".into());
                hs.set_server_status_error(true);
                return;
            };
            let sort_order = match ServerSizePref::from_label(&hs.get_server_size_pref()) {
                ServerSizePref::SmallServer => 1,
                _ => 2,
            };
            *rt.server_browser_place_id.lock().unwrap() = place_id;
            *rt.server_browser_cursor.lock().unwrap() = None;
            hs.set_resolved_place_id(place_id.to_string().into());
            hs.set_servers(ModelRc::new(VecModel::default()));
            hs.set_servers_has_more(false);
            hs.set_servers_loading(true);
            hs.set_servers_status("Loading public servers...".into());
            hs.set_dialog("servers".into());
            spawn_fetch_server_page(&weak, &rt, place_id, sort_order, None, false);
        });
    }

    // 24. Load more servers (pagination)
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_load_more_servers(move || {
            let Some(a) = weak.upgrade() else { return };
            let hs = a.global::<HomeState>();
            if hs.get_servers_loading() {
                return;
            }
            let place_id = *rt.server_browser_place_id.lock().unwrap();
            let cursor = rt.server_browser_cursor.lock().unwrap().clone();
            let Some(cursor) = cursor else { return };
            let sort_order = match ServerSizePref::from_label(&hs.get_server_size_pref()) {
                ServerSizePref::SmallServer => 1,
                _ => 2,
            };
            hs.set_servers_loading(true);
            spawn_fetch_server_page(&weak, &rt, place_id, sort_order, Some(cursor), true);
        });
    }

    // 25. On-demand SINGLE server IP/datacenter/ipinfo lookup (strictly 1 server on click!)
    {
        let weak = app.as_weak();
        let rt = rt.clone();
        hs.on_locate_server(move |idx| {
            let Some(a) = weak.upgrade() else { return };
            let hs = a.global::<HomeState>();
            let model = hs.get_servers();
            let Some(mut item) = model.row_data(idx as usize) else { return };
            if item.locating {
                return;
            }
            let place_id = *rt.server_browser_place_id.lock().unwrap();
            let job_id = item.id.to_string();
            let store = AccountStore::load(rt.accounts_path.clone());
            let Some(acct) = store.current().or_else(|| store.all().first()).cloned() else {
                hs.set_servers_status("Sign in via Accounts (···) to resolve a server's datacenter region.".into());
                return;
            };
            item.locating = true;
            model.set_row_data(idx as usize, item);

            let weak = weak.clone();
            let opt_in = datacenters::ipinfo_opted_in();
            let use_default_store = rt.accounts_path == AccountStore::default_path();
            thread::spawn(move || {
                let resolved = if use_default_store {
                    match server_browser::resolve_server_region(place_id, &job_id, opt_in) {
                        Ok(Some(reg)) => reg,
                        Ok(None) => "Unavailable".into(),
                        Err(_) => "Rate-limited / unavailable".into(),
                    }
                } else {
                    match server_browser::resolve_server_ip_with_cookie(place_id, &job_id, &acct.cookie) {
                        Ok(Some(ip)) => datacenters::resolve_region(&ip, opt_in).unwrap_or(ip),
                        Ok(None) => "Unavailable".into(),
                        Err(_) => "Rate-limited / unavailable".into(),
                    }
                };
                let _ = weak.upgrade_in_event_loop(move |a| {
                    let model = a.global::<HomeState>().get_servers();
                    if let Some(mut row) = model.row_data(idx as usize) {
                        if row.id.as_str() == job_id {
                            row.locating = false;
                            row.region = resolved.into();
                            model.set_row_data(idx as usize, row);
                        }
                    }
                });
            });
        });
    }

    // 26. Pick server from Server Browser modal
    {
        let weak = app.as_weak();
        hs.on_pick_server(move |job_id| {
            let Some(a) = weak.upgrade() else { return };
            let hs = a.global::<HomeState>();
            hs.set_server_id(job_id.clone());
            let short: String = job_id.chars().take(8).collect();
            hs.set_server_status(format!("Selected server {short}... — click PLAY to join").into());
            hs.set_server_status_error(false);
            hs.set_dialog("".into());
        });
    }

    if auto_fetch {
        let weak_p = app.as_weak();
        let rt_p = rt.clone();
        let periodic = slint::Timer::default();
        periodic.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(FRIENDS_PERIODIC_REFRESH_SECS),
            move || {
                let Some(a) = weak_p.upgrade() else { return };
                let backing_off = FRIENDS_BACKOFF_TIMER.with(|slot| slot.borrow().is_some());
                if a.global::<HomeState>().get_has_account()
                    && !rt_p.friends_busy.load(Ordering::SeqCst)
                    && !backing_off
                {
                    spawn_refresh_friends_with(&weak_p, &rt_p, true, true);
                }
            },
        );
        FRIENDS_PERIODIC_TIMER.with(|slot| *slot.borrow_mut() = Some(periodic));

        let weak = app.as_weak();
        let hs = app.global::<HomeState>();
        let initial_game = hs.get_game_id().to_string();
        if !initial_game.trim().is_empty() {
            spawn_resolve_game(&weak, &rt, initial_game);
        }
        hs.invoke_refresh_games();
        if hs.get_has_account() {
            spawn_refresh_account_and_friends(&weak, &rt);
        }
    }
}

fn parse_active_place_id(hs: &HomeState) -> Option<i64> {
    let raw = hs.get_game_id();
    if let Some((pid, _, _)) = links::parse_place_target(&raw, "") {
        return Some(pid);
    }
    hs.get_resolved_place_id().trim().parse::<i64>().ok().filter(|&id| id > 0)
}

fn sync_accounts_ui(app: &AppWindow, accounts_path: &Path) {
    let store = AccountStore::load(accounts_path.to_path_buf());
    let hs = app.global::<HomeState>();
    hs.set_accounts_unreadable(store.is_unreadable());

    let selected_id = store.selected_id();
    let items: Vec<HomeAccountItem> = store
        .summaries()
        .into_iter()
        .map(|s| HomeAccountItem {
            id: s.id.to_string().into(),
            name: s.name.into(),
            display: s.display.into(),
            selected: selected_id == Some(s.id),
            version_profile_id: s.version_profile_id.unwrap_or_default().into(),
            note: s.note.into(),
        })
        .collect();
    hs.set_accounts(ModelRc::new(VecModel::from(items)));

    if let Some(cur) = store.current() {
        hs.set_has_account(true);
        hs.set_account_display(cur.display.clone().into());
        hs.set_account_handle(format!("@{}", cur.name).into());
        if let Some(img) = load_or_fetch_png("avatars", &cur.id.to_string(), None) {
            hs.set_account_avatar(img.to_slint());
            hs.set_account_has_avatar(true);
        }
    } else {
        hs.set_has_account(false);
        hs.set_account_display("Player".into());
        hs.set_account_handle("@not_signed_in".into());
        hs.set_account_friends("0".into());
        hs.set_account_followers("0".into());
        hs.set_account_following("0".into());
        hs.set_account_joined("—".into());
        hs.set_account_has_avatar(false);
    }
}

fn spawn_refresh_account_and_friends(weak: &slint::Weak<AppWindow>, rt: &Arc<HomeRuntime>) {
    let store = AccountStore::load(rt.accounts_path.clone());
    let Some(cur) = store.current().cloned() else {
        return;
    };
    let weak_profile = weak.clone();
    let cur_clone = cur.clone();
    thread::spawn(move || {
        let profile = fetch_account_profile(cur_clone.id, &cur_clone.name, &cur_clone.display);
        let _ = weak_profile.upgrade_in_event_loop(move |a| {
            let hs = a.global::<HomeState>();
            hs.set_account_display(profile.display.into());
            hs.set_account_handle(format!("@{}", profile.name).into());
            hs.set_account_friends(format_compact_count(profile.friends).into());
            hs.set_account_followers(format_compact_count(profile.followers).into());
            hs.set_account_following(format_compact_count(profile.following).into());
            hs.set_account_joined(profile.joined.into());
            if let Some(img) = profile.avatar {
                hs.set_account_avatar(img.to_slint());
                hs.set_account_has_avatar(true);
            }
        });
    });
    spawn_refresh_friends(weak, rt);
}

fn spawn_refresh_friends(weak: &slint::Weak<AppWindow>, rt: &Arc<HomeRuntime>) {
    spawn_refresh_friends_with(weak, rt, false, true);
}

fn schedule_friends_429_retry(weak: &slint::Weak<AppWindow>, rt: &Arc<HomeRuntime>, app: &AppWindow) {
    let attempt = rt.friends_retry_attempt.fetch_add(1, Ordering::SeqCst);
    let hs = app.global::<HomeState>();
    hs.set_friends_status_error(true);
    let Some(delay_secs) = next_429_backoff_secs(attempt) else {
        FRIENDS_BACKOFF_TIMER.with(|slot| *slot.borrow_mut() = None);
        hs.set_friends_status("Roblox API rate-limited (HTTP 429) — click ↻ or wait for periodic refresh.".into());
        log::line("Home", "Friends API HTTP 429 persisted after 3 backoff retries (5s -> 15s -> 30s).");
        return;
    };

    hs.set_friends_status(format_429_countdown(delay_secs).into());
    log::line(
        "Home",
        &format!(
            "Friends API rate-limited (HTTP 429); retrying in {delay_secs}s (attempt {}/{}).",
            attempt + 1,
            FRIENDS_429_BACKOFF_SECS.len()
        ),
    );

    let remaining = Rc::new(Cell::new(delay_secs));
    let weak_c = weak.clone();
    let rt_c = rt.clone();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
        let Some(a) = weak_c.upgrade() else {
            FRIENDS_BACKOFF_TIMER.with(|slot| *slot.borrow_mut() = None);
            return;
        };
        let left = remaining.get().saturating_sub(1);
        remaining.set(left);
        if left > 0 {
            let hs = a.global::<HomeState>();
            hs.set_friends_status(format_429_countdown(left).into());
            hs.set_friends_status_error(true);
        } else {
            FRIENDS_BACKOFF_TIMER.with(|slot| *slot.borrow_mut() = None);
            spawn_refresh_friends_with(&weak_c, &rt_c, false, false);
        }
    });
    FRIENDS_BACKOFF_TIMER.with(|slot| *slot.borrow_mut() = Some(timer));
}

fn spawn_refresh_friends_with(
    weak: &slint::Weak<AppWindow>,
    rt: &Arc<HomeRuntime>,
    quiet: bool,
    reset_backoff: bool,
) {
    if reset_backoff {
        rt.friends_retry_attempt.store(0, Ordering::SeqCst);
        FRIENDS_BACKOFF_TIMER.with(|slot| *slot.borrow_mut() = None);
    }
    let store = AccountStore::load(rt.accounts_path.clone());
    let Some(cur) = store.current().cloned() else {
        rt.friends_busy.store(false, Ordering::SeqCst);
        if let Some(a) = weak.upgrade() {
            let hs = a.global::<HomeState>();
            hs.set_friends(ModelRc::new(VecModel::default()));
            hs.set_friends_status("".into());
            hs.set_friends_status_error(false);
        }
        return;
    };
    let req_gen = rt.friends_req_gen.fetch_add(1, Ordering::SeqCst) + 1;
    rt.friends_busy.store(true, Ordering::SeqCst);
    if let Some(a) = weak.upgrade() {
        let hs = a.global::<HomeState>();
        if !quiet || hs.get_friends().row_count() == 0 {
            hs.set_friends_status("Refreshing friends...".into());
            hs.set_friends_status_error(false);
        }
    }
    let weak_cb = weak.clone();
    let rt_cb = rt.clone();
    thread::spawn(move || {
        let res = fetch_friends_with_presence(cur.id, Some(&cur.cookie));
        let weak_inner = weak_cb.clone();
        let _ = weak_cb.upgrade_in_event_loop(move |a| {
            if rt_cb.friends_req_gen.load(Ordering::SeqCst) != req_gen {
                return;
            }
            rt_cb.friends_busy.store(false, Ordering::SeqCst);
            let hs = a.global::<HomeState>();
            match res {
                Ok(friends) => {
                    rt_cb.friends_retry_attempt.store(0, Ordering::SeqCst);
                    FRIENDS_BACKOFF_TIMER.with(|slot| *slot.borrow_mut() = None);
                    hs.set_friends_status("".into());
                    hs.set_friends_status_error(false);
                    let rows: Vec<HomeFriendItem> = friends
                        .into_iter()
                        .map(|f| {
                            let (avatar, has_avatar) = match f.avatar {
                                Some(d) => (d.to_slint(), true),
                                None => (Image::default(), false),
                            };
                            HomeFriendItem {
                                id: f.id.to_string().into(),
                                name: f.name.into(),
                                subtitle: f.subtitle.into(),
                                presence_color: Color::from_rgb_u8(f.rgb[0], f.rgb[1], f.rgb[2]),
                                in_game: f.in_game,
                                place_id: f.place_id.map(|id| id.to_string()).unwrap_or_default().into(),
                                game_id: f.game_id.unwrap_or_default().into(),
                                avatar,
                                has_avatar,
                            }
                        })
                        .collect();
                    hs.set_friends(ModelRc::new(VecModel::from(rows)));
                }
                Err(e) if is_rate_limit_error(&e) => {
                    schedule_friends_429_retry(&weak_inner, &rt_cb, &a);
                }
                Err(e) => {
                    hs.set_friends_status_error(true);
                    hs.set_friends_status(e.into());
                }
            }
        });
    });
}

fn spawn_resolve_game(weak: &slint::Weak<AppWindow>, rt: &Arc<HomeRuntime>, query: String) {
    let q = query.trim().to_owned();
    if q.is_empty() {
        return;
    }
    let req_id = rt.game_req_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let weak = weak.clone();
    let rt = rt.clone();
    thread::spawn(move || {
        let res = resolve_game_query(&q);
        let _ = weak.upgrade_in_event_loop(move |a| {
            if rt.game_req_gen.load(Ordering::SeqCst) != req_id {
                return;
            }
            if let Ok(details) = res {
                apply_game_details(&a, &details);
            }
        });
    });
}

fn apply_game_details(app: &AppWindow, details: &GameDetails) {
    let hs = app.global::<HomeState>();
    hs.set_resolved_place_id(details.place_id.to_string().into());
    hs.set_game_title(details.title.clone().into());
    hs.set_game_creator(format!("By {}", details.creator).into());
    hs.set_game_playing(format_compact_count(details.playing).into());
    hs.set_game_likes(format_compact_count(details.likes).into());
    if let Some(img) = &details.icon {
        hs.set_game_icon(img.to_slint());
        hs.set_game_has_icon(true);
    }
    let subs: Vec<HomeSubPlace> = details
        .sub_places
        .iter()
        .map(|s| {
            let (icon, has_icon) = match &s.icon {
                Some(d) => (d.to_slint(), true),
                None => (Image::default(), false),
            };
            HomeSubPlace {
                place_id: s.place_id.to_string().into(),
                name: s.name.clone().into(),
                icon,
                has_icon,
            }
        })
        .collect();
    hs.set_sub_places(ModelRc::new(VecModel::from(subs)));
}

fn spawn_fetch_server_page(
    weak: &slint::Weak<AppWindow>,
    rt: &Arc<HomeRuntime>,
    place_id: i64,
    sort_order: u8,
    cursor: Option<String>,
    append: bool,
) {
    let weak = weak.clone();
    let rt = rt.clone();
    thread::spawn(move || {
        let res = server_browser::fetch_public_servers(place_id, sort_order, cursor.as_deref());
        let _ = weak.upgrade_in_event_loop(move |a| {
            let hs = a.global::<HomeState>();
            hs.set_servers_loading(false);
            match res {
                Ok(page) => {
                    *rt.server_browser_cursor.lock().unwrap() = page.next_page_cursor.clone();
                    hs.set_servers_has_more(page.next_page_cursor.as_deref().is_some_and(|c| !c.is_empty()));
                    let mut rows: Vec<HomeServerItem> = if append {
                        let existing = hs.get_servers();
                        (0..existing.row_count()).filter_map(|i| existing.row_data(i)).collect()
                    } else {
                        Vec::new()
                    };
                    for s in page.data {
                        if s.id.trim().is_empty() {
                            continue;
                        }
                        rows.push(HomeServerItem {
                            id: s.id.into(),
                            players_text: format!("{} / {}", s.playing, s.max_players).into(),
                            ping_text: match s.ping {
                                Some(p) if p >= 0 => format!("{p} ms").into(),
                                _ => "—".into(),
                            },
                            fps_text: format!("{:.0} FPS", s.fps.max(0.0)).into(),
                            region: "—".into(),
                            locating: false,
                        });
                    }
                    hs.set_servers_status(
                        format!(
                            "Showing {} public server(s). Click Locate on one server to resolve its region.",
                            rows.len()
                        )
                        .into(),
                    );
                    hs.set_servers(ModelRc::new(VecModel::from(rows)));
                }
                Err(e) => {
                    hs.set_servers_status(e.into());
                }
            }
        });
    });
}

fn launch_with_saved_account(
    account: &StoredAccount,
    game_input: &str,
    server_input: &str,
    current_title: &str,
    rt: &HomeRuntime,
) -> Result<String, String> {
    let (target, place_id, universe_id, title, icon_url) =
        if let Some((kind, code)) = links::parse_share_link(game_input) {
            let resolved = links::resolve_share_link(&code, &kind, &account.cookie)?;
            (
                LaunchTarget::Play {
                    place_id: resolved.place_id,
                    job_id: resolved.job_id,
                    link_code: resolved.link_code,
                },
                resolved.place_id,
                None,
                current_title.to_owned(),
                None,
            )
        } else if let Some((pid, job, code)) = links::parse_place_target(game_input, server_input) {
            (
                LaunchTarget::Play { place_id: pid, job_id: job, link_code: code },
                pid,
                None,
                current_title.to_owned(),
                None,
            )
        } else {
            let details = resolve_game_query(game_input)?;
            let job = Some(server_input.trim()).filter(|s| !s.is_empty()).map(str::to_owned);
            (
                LaunchTarget::Play { place_id: details.place_id, job_id: job, link_code: None },
                details.place_id,
                Some(details.universe_id),
                details.title,
                details.icon_url,
            )
        };

    record_played_game(&rt.played_path, place_id, universe_id, &title, icon_url);
    accounts::launch_account(account, &target)?;
    log::line(LAUNCH, &format!("Account launch started for place {place_id}."));
    Ok(format!("Launching as {}...", account.display))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("muttstrap-home-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn compact_counts_and_presence_colors_match_spec() {
        assert_eq!(format_compact_count(0), "0");
        assert_eq!(format_compact_count(542), "542");
        assert_eq!(format_compact_count(34_300), "34.3K");
        assert_eq!(format_compact_count(1_240_000), "1.2M");
        assert_eq!(format_compact_count(2_500_000_000), "2.5B");

        let ingame = presence_meta(2, "Blox Fruits");
        assert_eq!(ingame, (0, [0x22, 0xc5, 0x5e], "Blox Fruits".into(), true));
        let online = presence_meta(1, "");
        assert_eq!(online, (1, [0x00, 0xa2, 0xff], "Online".into(), false));
        let studio = presence_meta(3, "");
        assert_eq!(studio, (2, [0xf5, 0x9e, 0x0b], "Studio".into(), false));
        let offline = presence_meta(0, "");
        assert_eq!(offline, (3, [0x6b, 0x6b, 0x70], "Offline".into(), false));
    }

    #[test]
    fn omni_search_and_image_allowlist() {
        let sample = json!({
            "searchResults": [
                {
                    "contentGroupType": "Game",
                    "contents": [
                        { "universeId": 994732206_i64, "rootPlaceId": 2753915549_i64, "name": "Blox Fruits" }
                    ]
                }
            ]
        });
        assert_eq!(
            parse_omni_search_top_game(&sample),
            Some((2753915549, 994732206, "Blox Fruits".into()))
        );
        assert!(is_allowed_image_url("https://tr.rbxcdn.com/abc/150/150/Image/Png"));
        assert!(!is_allowed_image_url("http://tr.rbxcdn.com/abc.png"));
        assert!(!is_allowed_image_url("https://evil.com/icon.png"));
    }

    #[test]
    fn played_games_mru_deduplicates_and_caps_at_20() {
        let dir = tmp_dir("mru");
        let p = dir.join("played-games.json");
        for i in 1..=25_i64 {
            record_played_game(&p, i, Some(i * 10), &format!("Game {i}"), None);
        }
        let list = load_played_games(&p);
        assert_eq!(list.len(), MAX_PLAYED_GAMES);
        assert_eq!(list[0].place_id, 25);
        assert_eq!(list[19].place_id, 6);

        // Re-playing an existing game promotes it to front without duplicating
        record_played_game(&p, 10, None, "", None);
        let list2 = load_played_games(&p);
        assert_eq!(list2.len(), MAX_PLAYED_GAMES);
        assert_eq!(list2[0].place_id, 10);
        assert_eq!(list2[0].name, "Game 10");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn home_page_ui_wiring_smoke_test() {
        i_slint_backend_testing::init_no_event_loop();
        let dir = tmp_dir("ui");
        let accounts_path = dir.join("accounts.json");
        let played_path = dir.join("played-games.json");
        let popular_path = dir.join("popular-games-cache.json");

        let app = AppWindow::new().unwrap();
        wire_home_inner(&app, accounts_path, played_path, popular_path, false);

        let hs = app.global::<HomeState>();
        assert_eq!(hs.get_game_tiles().row_count(), 10, "10 built-in fallback tiles loaded");
        assert!(!hs.get_has_account());

        hs.invoke_region_changed("Singapore".into());
        assert_eq!(hs.get_region_pref().as_str(), "Singapore");
        hs.invoke_server_size_changed("Small Server".into());
        assert_eq!(hs.get_server_size_pref().as_str(), "Small Server");

        hs.invoke_open_accounts_dialog();
        assert_eq!(hs.get_dialog().as_str(), "accounts");
        hs.invoke_close_dialog();
        assert_eq!(hs.get_dialog().as_str(), "");

        hs.invoke_pick_server("job-12345678-abcd".into());
        assert_eq!(hs.get_server_id().as_str(), "job-12345678-abcd");

        // 1-click Play on a game tile works with zero Muttstrap accounts logged in
        let launched = Arc::new(Mutex::new(None::<(String, String)>));
        let launched_c = launched.clone();
        app.on_join_game(move |place, server| {
            *launched_c.lock().unwrap() = Some((place.to_string(), server.to_string()));
        });
        hs.invoke_play_game_tile("2753915549".into());
        assert_eq!(
            *launched.lock().unwrap(),
            Some(("2753915549".into(), "".into())),
            "play-game-tile must launch directly without requiring Muttstrap login"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rate_limit_detection_no_direct_fallback_on_429_and_5_15_30_backoff() {
        assert!(is_rate_limit_error("Roblox API rate-limited (HTTP 429)"));
        assert!(is_rate_limit_error("Roblox request failed (HTTP 429)"));
        assert!(!is_rate_limit_error("Roblox API error (HTTP 500)"));

        let resp_429 = ureq::Response::new(429, "Too Many Requests", "").unwrap();
        let err_429 = ureq::Error::Status(429, resp_429);
        assert!(!should_fallback_direct(&err_429), "HTTP 429 must never hammer direct_public_agent");
        assert_eq!(format_public_ureq_error(err_429), "Roblox API rate-limited (HTTP 429)");

        assert_eq!(next_429_backoff_secs(0), Some(5));
        assert_eq!(next_429_backoff_secs(1), Some(15));
        assert_eq!(next_429_backoff_secs(2), Some(30));
        assert_eq!(next_429_backoff_secs(3), None);
        assert_eq!(
            format_429_countdown(5),
            "Roblox API rate-limited (HTTP 429) — retrying in 5s..."
        );
        assert_eq!(FRIENDS_PERIODIC_REFRESH_SECS, 180);
    }
}
