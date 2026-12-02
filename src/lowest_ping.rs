//! Home "Find lowest ping" (TCP latency probe across Roblox datacenter/cloud cities).
//!
//! 1. Measure your real round trip to every city Roblox runs servers in (its datacenters plus the cloud
//!    regions it rents) by timing a TCP connect to public cloud hosts there. Roblox servers and their
//!    routers drop pings; these answer, and matched in-game ping within ~20 ms (server frame time).
//! 2. Circle: cities within 15 ms of your fastest. It widens (30, 50, 80, 130 ms, anywhere) while
//!    searching finds nothing inside it.
//! 3. Search: the public server list (Roblox allows ~3 quick pages), near-full servers skipped,
//!    full-FPS servers first, servers located in the last 30 min reused, the rest located one by one
//!    (gamejoin, one CSRF token per search) until one is inside the circle. Best mode then keeps
//!    looking a little for a better one, and stops at once on a server in your fastest city.
use crate::accounts::{self, PostError};
use crate::server_browser::{self, BestServerMatch, GameServer, Progress, RegionPref, ServerSizePref};
use crate::{datacenters, settings};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// (city, ISO country, cloud hosts in that city). Ashburn has no Vultr host: New Jersey is ~5 ms off.
const PROBES: &[(&str, &str, &[&str])] = &[
    ("Frankfurt", "DE", &["fra-de-ping.vultr.com", "dynamodb.eu-central-1.amazonaws.com"]),
    ("Amsterdam", "NL", &["ams-nl-ping.vultr.com"]),
    ("Paris", "FR", &["par-fr-ping.vultr.com", "dynamodb.eu-west-3.amazonaws.com"]),
    ("London", "GB", &["lon-gb-ping.vultr.com", "dynamodb.eu-west-2.amazonaws.com"]),
    ("Dublin", "IE", &["dynamodb.eu-west-1.amazonaws.com"]),
    ("Warsaw", "PL", &["waw-pl-ping.vultr.com"]),
    ("Milan", "IT", &["dynamodb.eu-south-1.amazonaws.com"]),
    ("Zurich", "CH", &["dynamodb.eu-central-2.amazonaws.com"]),
    ("Stockholm", "SE", &["sto-se-ping.vultr.com", "dynamodb.eu-north-1.amazonaws.com"]),
    ("Madrid", "ES", &["mad-es-ping.vultr.com", "dynamodb.eu-south-2.amazonaws.com"]),
    ("Tel Aviv", "IL", &["tlv-il-ping.vultr.com", "dynamodb.il-central-1.amazonaws.com"]),
    ("Bahrain", "BH", &["dynamodb.me-south-1.amazonaws.com"]),
    ("UAE", "AE", &["dynamodb.me-central-1.amazonaws.com"]),
    ("South Africa", "ZA", &["jnb-za-ping.vultr.com", "dynamodb.af-south-1.amazonaws.com"]),
    ("Ashburn", "US", &["dynamodb.us-east-1.amazonaws.com", "nj-us-ping.vultr.com"]),
    ("Ohio", "US", &["dynamodb.us-east-2.amazonaws.com"]),
    ("Chicago", "US", &["il-us-ping.vultr.com"]),
    ("Atlanta", "US", &["ga-us-ping.vultr.com"]),
    ("Miami", "US", &["fl-us-ping.vultr.com"]),
    ("Dallas", "US", &["tx-us-ping.vultr.com"]),
    ("Los Angeles", "US", &["lax-ca-us-ping.vultr.com"]),
    ("San Jose", "US", &["sjo-ca-us-ping.vultr.com", "dynamodb.us-west-1.amazonaws.com"]),
    ("Seattle", "US", &["wa-us-ping.vultr.com", "dynamodb.us-west-2.amazonaws.com"]),
    ("Toronto", "CA", &["tor-ca-ping.vultr.com"]),
    ("Montreal", "CA", &["dynamodb.ca-central-1.amazonaws.com"]),
    ("Mexico", "MX", &["mex-mx-ping.vultr.com"]),
    ("Sao Paulo", "BR", &["sao-br-ping.vultr.com", "dynamodb.sa-east-1.amazonaws.com"]),
    ("Santiago", "CL", &["scl-cl-ping.vultr.com"]),
    ("Mumbai", "IN", &["bom-in-ping.vultr.com", "dynamodb.ap-south-1.amazonaws.com"]),
    ("Delhi", "IN", &["del-in-ping.vultr.com"]),
    ("Bangalore", "IN", &["blr-in-ping.vultr.com"]),
    ("Hyderabad", "IN", &["dynamodb.ap-south-2.amazonaws.com"]),
    ("Singapore", "SG", &["sgp-ping.vultr.com", "dynamodb.ap-southeast-1.amazonaws.com"]),
    ("Kuala Lumpur", "MY", &["dynamodb.ap-southeast-5.amazonaws.com"]),
    ("Jakarta", "ID", &["dynamodb.ap-southeast-3.amazonaws.com"]),
    ("Hong Kong", "HK", &["dynamodb.ap-east-1.amazonaws.com"]),
    ("Tokyo", "JP", &["hnd-jp-ping.vultr.com", "dynamodb.ap-northeast-1.amazonaws.com"]),
    ("Osaka", "JP", &["osk-jp-ping.vultr.com", "dynamodb.ap-northeast-3.amazonaws.com"]),
    ("Seoul", "KR", &["sel-kor-ping.vultr.com", "dynamodb.ap-northeast-2.amazonaws.com"]),
    ("Sydney", "AU", &["syd-au-ping.vultr.com", "dynamodb.ap-southeast-2.amazonaws.com"]),
    ("Melbourne", "AU", &["mel-au-ping.vultr.com", "dynamodb.ap-southeast-4.amazonaws.com"]),
];

/// Words in a server's location label -> measured city (ipinfo names suburbs, e.g. Osasco for Sao Paulo).
const CITY_ALIASES: &[(&str, &str)] = &[
    ("frankfurt", "Frankfurt"), ("amsterdam", "Amsterdam"), ("haarlem", "Amsterdam"), ("paris", "Paris"),
    ("london", "London"), ("slough", "London"), ("dublin", "Dublin"), ("warsaw", "Warsaw"), ("milan", "Milan"),
    ("zurich", "Zurich"), ("zürich", "Zurich"), ("stockholm", "Stockholm"), ("madrid", "Madrid"),
    ("zaragoza", "Madrid"), ("aragon", "Madrid"), ("tel aviv", "Tel Aviv"), ("manama", "Bahrain"),
    ("bahrain", "Bahrain"), ("dubai", "UAE"), ("abu dhabi", "UAE"), ("johannesburg", "South Africa"),
    ("cape town", "South Africa"), ("ashburn", "Ashburn"), ("secaucus", "Ashburn"), ("newark", "Ashburn"),
    ("new york", "Ashburn"), ("columbus", "Ohio"), ("ohio", "Ohio"), ("chicago", "Chicago"),
    ("elk grove", "Chicago"), ("atlanta", "Atlanta"), ("miami", "Miami"), ("dallas", "Dallas"),
    ("los angeles", "Los Angeles"), ("el segundo", "Los Angeles"), ("san jose", "San Jose"),
    ("santa clara", "San Jose"), ("milpitas", "San Jose"), ("seattle", "Seattle"), ("toronto", "Toronto"),
    ("montreal", "Montreal"), ("montréal", "Montreal"), ("mexico", "Mexico"), ("querétaro", "Mexico"),
    ("osasco", "Sao Paulo"), ("sao paulo", "Sao Paulo"), ("são paulo", "Sao Paulo"), ("santiago", "Santiago"),
    ("mumbai", "Mumbai"), ("delhi", "Delhi"), ("bangalore", "Bangalore"), ("bengaluru", "Bangalore"),
    ("hyderabad", "Hyderabad"), ("singapore", "Singapore"), ("kuala lumpur", "Kuala Lumpur"),
    ("cyberjaya", "Kuala Lumpur"), ("jakarta", "Jakarta"), ("hong kong", "Hong Kong"), ("tokyo", "Tokyo"),
    ("osaka", "Osaka"), ("seoul", "Seoul"), ("incheon", "Seoul"), ("sydney", "Sydney"), ("melbourne", "Melbourne"),
];

/// Unknown city but known country: that country's measured city (an estimate).
const COUNTRY_CITY: &[(&str, &str)] = &[
    ("DE", "Frankfurt"), ("NL", "Amsterdam"), ("FR", "Paris"), ("GB", "London"), ("UK", "London"),
    ("IE", "Dublin"), ("PL", "Warsaw"), ("IT", "Milan"), ("CH", "Zurich"), ("SE", "Stockholm"),
    ("ES", "Madrid"), ("IL", "Tel Aviv"), ("BH", "Bahrain"), ("AE", "UAE"), ("ZA", "South Africa"),
    ("CA", "Toronto"), ("MX", "Mexico"), ("BR", "Sao Paulo"), ("CL", "Santiago"), ("IN", "Mumbai"),
    ("SG", "Singapore"), ("MY", "Kuala Lumpur"), ("ID", "Jakarta"), ("HK", "Hong Kong"), ("JP", "Tokyo"),
    ("KR", "Seoul"), ("AU", "Sydney"),
];

/// (circle radius in ms above your fastest city, lookups it gets before widening).
const CIRCLE_STEPS: &[(u32, usize)] = &[(15, 12), (30, 12), (50, 12), (80, 12), (130, 12), (u32::MAX, usize::MAX)];
const MAX_LOOKUPS: usize = 80;
/// Best mode: extra lookups after the first server inside the circle, looking for a better one.
const BEST_EXTRA_LOOKUPS: usize = 15;
/// A server this close to your fastest city ends Best mode at once.
const FASTEST_CITY_SLACK_MS: u32 = 3;
const MIN_FREE_SLOTS: i32 = 2;
const LIST_PAGES: usize = 3;
const LIST_PAGE_GAP: Duration = Duration::from_millis(800);
const LIST_CACHE_FOR: Duration = Duration::from_secs(60);
const LOOKUP_GAP: Duration = Duration::from_millis(350);
const MAX_BACKOFF: Duration = Duration::from_secs(8);
const MAX_REFUSALS: usize = 6;
/// A search never runs longer than this; it then uses the best server found.
const SEARCH_TIME_LIMIT: Duration = Duration::from_secs(90);
const PROBE_TRIES: usize = 5;
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const CITY_CACHE_FOR: Duration = Duration::from_secs(10 * 60);
const SERVER_CACHE_FOR_SECS: u64 = 30 * 60;
/// Roblox's in-game ping adds server frame time on top of the network round trip.
pub const GAME_OFFSET_MS: u32 = 20;

/// (city, ISO country, your ping in ms), fastest first.
type CityPings = Vec<(&'static str, &'static str, u32)>;

static CITY_CACHE: Mutex<Option<(Instant, CityPings)>> = Mutex::new(None);
static LIST_CACHE: Mutex<Option<(i64, Instant, Vec<GameServer>)>> = Mutex::new(None);

// ---------------------------------------------------------------- measuring cities

/// Best TCP-connect time to host:443 in ms (one round trip; DNS resolved first, not timed).
fn tcp_rtt_ms(host: &str) -> Option<f64> {
    let addr: SocketAddr = (host, 443).to_socket_addrs().ok()?.find(SocketAddr::is_ipv4)?;
    let (mut best, mut failures): (Option<f64>, u32) = (None, 0);
    for _ in 0..PROBE_TRIES {
        let t = Instant::now();
        match TcpStream::connect_timeout(&addr, PROBE_TIMEOUT) {
            Ok(_) => {
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                best = Some(best.map_or(ms, |b| b.min(ms)));
            }
            // one lost packet is normal; a host that fails twice is skipped
            Err(_) => {
                failures += 1;
                if failures >= 2 {
                    break;
                }
            }
        }
    }
    best
}

/// (city, country, ms) for every city that answered, fastest first. Reused for 10 minutes.
pub fn measure_cities(progress: Progress) -> CityPings {
    if let Some((_, c)) = CITY_CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|(at, _)| at.elapsed() < CITY_CACHE_FOR) {
        return c.clone();
    }
    progress(0.02, "Measuring your ping to every Roblox city...", Some(4));
    let probes: Vec<_> = PROBES
        .iter()
        .flat_map(|&(city, cc, hosts)| hosts.iter().map(move |&h| (city, cc, h)))
        .map(|(city, cc, host)| std::thread::spawn(move || tcp_rtt_ms(host).map(|ms| (city, cc, ms))))
        .collect();
    let mut best: HashMap<&'static str, (&'static str, f64)> = HashMap::new();
    for (city, cc, ms) in probes.into_iter().filter_map(|p| p.join().ok().flatten()) {
        let e = best.entry(city).or_insert((cc, ms));
        e.1 = e.1.min(ms);
    }
    let mut out: CityPings = best.into_iter().map(|(c, (cc, ms))| (c, cc, ms.round() as u32)).collect();
    out.sort_by_key(|r| r.2);
    crate::log::line("LowestPing", &format!("city pings: {}", out.iter().take(8).map(|(c, _, ms)| format!("{c} {ms}")).collect::<Vec<_>>().join(", ")));
    // a measurement taken while the network was down (or mostly failing) is not kept
    if out.len() * 2 >= PROBES.len() {
        *CITY_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), out.clone()));
    }
    out
}

/// Measured city for a server's location label: (city, exact). Unknown city -> its country's city.
pub fn probe_city(label: &str) -> Option<(&'static str, bool)> {
    let low = label.to_lowercase();
    let tail = label.rsplit(',').next().unwrap_or("").trim().to_ascii_uppercase();
    let tail = if tail == "UK" { "GB".to_owned() } else { tail };
    let has_cc = label.contains(',') && tail.len() == 2;
    let country_of = |city: &str| PROBES.iter().find(|p| p.0 == city).map(|p| p.1);
    // "Dublin, Ohio, US" is not Dublin, Ireland: an alias only counts when the country agrees
    if let Some(&(_, city)) = CITY_ALIASES.iter().find(|(w, c)| low.contains(w) && (!has_cc || country_of(c) == Some(tail.as_str()))) {
        return Some((city, true));
    }
    COUNTRY_CITY.iter().find(|(c, _)| *c == tail).map(|&(_, city)| (city, false))
}

fn radius_for(lookups: usize) -> u32 {
    let mut used = 0usize;
    for &(radius, n) in CIRCLE_STEPS {
        used = used.saturating_add(n);
        if lookups < used {
            return radius;
        }
    }
    u32::MAX
}

// ---------------------------------------------------------------- server list

/// Public servers, up to 3 pages (Roblox throttles quicker reads). Reused for 60 s.
fn read_servers(place_id: i64, progress: Progress) -> Result<Vec<GameServer>, String> {
    if let Some((_, _, s)) = LIST_CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|(p, at, _)| *p == place_id && at.elapsed() < LIST_CACHE_FOR) {
        return Ok(s.clone());
    }
    let mut servers: Vec<GameServer> = Vec::new();
    let mut cursor: Option<String> = None;
    for page in 0..LIST_PAGES {
        if page > 0 {
            std::thread::sleep(LIST_PAGE_GAP);
        }
        progress(0.08, &format!("Reading the server list ({} servers so far)...", servers.len()), None);
        // with servers in hand, searching beats waiting out a 429
        match server_browser::fetch_public_servers_with(place_id, 2, cursor.as_deref(), if servers.is_empty() { 3 } else { 0 }) {
            Ok(p) => {
                servers.extend(p.data);
                cursor = p.next_page_cursor.filter(|c| !c.is_empty());
            }
            Err(e) if servers.is_empty() => return Err(e),
            Err(_) => break,
        }
        if cursor.is_none() {
            break;
        }
    }
    *LIST_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((place_id, Instant::now(), servers.clone()));
    Ok(servers)
}

/// Near-full servers dropped (Roblox refuses joins there), full-FPS ones first, random inside each group.
fn order_servers(servers: &[GameServer], seed: u64) -> Vec<GameServer> {
    let mut ok: Vec<GameServer> = servers.iter().filter(|s| !s.id.trim().is_empty() && s.max_players - s.playing >= MIN_FREE_SLOTS).cloned().collect();
    let mut x = seed | 1;
    for i in (1..ok.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        ok.swap(i, (x % (i as u64 + 1)) as usize);
    }
    ok.sort_by_key(|s| s.fps < 55.0);
    ok
}

// ---------------------------------------------------------------- remembered servers + census

fn census_path() -> std::path::PathBuf {
    settings::app_dir().join("server-locations.json")
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn load_census() -> Value {
    let v: Value = std::fs::read(census_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    // indexing a non-object Value panics, so anything of the wrong shape starts fresh
    if v.get("servers").is_some_and(Value::is_object) && v.get("places").is_some_and(Value::is_object) {
        v
    } else {
        json!({"servers": {}, "places": {}})
    }
}

/// Keeps servers seen in the last day and the per-game location counts.
fn save_census(mut census: Value) {
    let now = unix_now();
    if let Some(servers) = census.get_mut("servers").and_then(Value::as_object_mut) {
        servers.retain(|_, v| now.saturating_sub(v.get("seen").and_then(Value::as_u64).unwrap_or(0)) < 24 * 3600);
    }
    if let Ok(bytes) = serde_json::to_vec(&census) {
        let _ = settings::write_atomic(&census_path(), &bytes);
    }
}

/// Remembers where a server is. Only placeable labels: a raw IP stays unknown and gets looked up again.
fn remember(census: &mut Value, place_id: i64, job_id: &str, ip: &str, label: &str) {
    if probe_city(label).is_none() {
        return;
    }
    census["servers"][job_id] = json!({"ip": ip, "label": label, "seen": unix_now()});
    let place = place_id.to_string();
    if !census["places"].get(&place).is_some_and(Value::is_object) {
        census["places"][&place] = json!({});
    }
    let count = census["places"][&place][label].as_u64().unwrap_or(0);
    census["places"][&place][label] = json!(count + 1);
}

fn known_label(census: &Value, job_id: &str) -> Option<String> {
    let s = census.get("servers")?.get(job_id)?;
    let fresh = unix_now().saturating_sub(s.get("seen")?.as_u64()?) < SERVER_CACHE_FOR_SECS;
    let label = s.get("label")?.as_str()?;
    (fresh && probe_city(label).is_some()).then(|| label.to_owned())
}

// ---------------------------------------------------------------- the search

#[derive(Clone, Debug, PartialEq)]
struct Found {
    server: GameServer,
    label: String,
    city: Option<&'static str>,
    ping: Option<u32>,
    exact: bool,
}

fn found(server: &GameServer, label: String, cities: &[(&'static str, &'static str, u32)]) -> Found {
    let (city, exact) = probe_city(&label).map_or((None, true), |(c, e)| (Some(c), e));
    let ping = city.and_then(|c| cities.iter().find(|r| r.0 == c)).map(|r| r.2);
    Found { server: server.clone(), label, city, ping, exact }
}

/// Better = lower ping, then higher FPS, then emptier.
fn better(a: &Found, b: &Found) -> bool {
    (a.ping, -(a.server.fps as i64), a.server.playing) < (b.ping, -(b.server.fps as i64), b.server.playing)
}

fn inside(f: &Found, best_ms: u32, radius: u32) -> bool {
    f.ping.is_some_and(|p| p <= best_ms.saturating_add(radius))
}

enum Lookup {
    Located(String, String),
    NoAddress,
    Refused,
    SignedOut,
}

/// The server's public address: the UDMUX endpoint first (rented cloud servers have no 128.116 address),
/// then a Roblox datacenter address, never a private one.
fn public_server_ip(raw: &str) -> Option<String> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let udmux = v.pointer("/joinScript/UdmuxEndpoints").and_then(Value::as_array).into_iter().flatten();
    let first_public = udmux
        .filter_map(|e| e.get("Address").and_then(Value::as_str))
        .find(|a| datacenters::is_public_ipv4(a))
        .map(str::to_owned);
    first_public.or_else(|| server_browser::extract_server_ip_from_gamejoin(raw).filter(|ip| datacenters::is_public_ipv4(ip)))
}

/// Where one server is: its location label, no address (full / not joinable), or refused (back off).
fn locate(place_id: i64, job_id: &str, cookie: &str, csrf: &mut Option<String>, opt_in: bool, progress: Progress) -> Lookup {
    for attempt in 0..3u32 {
        let body = json!({"placeId": place_id, "isTeleport": false, "gameId": job_id, "gameJoinAttemptId": server_browser::next_attempt_uuid()}).to_string();
        match accounts::post_authed_roblox_keep_csrf(server_browser::GAMEJOIN_URL, cookie, &body, csrf) {
            Ok(raw) => {
                if let Some(ip) = public_server_ip(&raw) {
                    let label = datacenters::resolve_region(&ip, opt_in).unwrap_or_else(|| ip.clone());
                    return Lookup::Located(ip, label);
                }
                let status = serde_json::from_str::<Value>(&raw).ok().and_then(|v| v.get("status").and_then(Value::as_i64));
                // 0/1 = Roblox is still preparing the address; anything else (22 = full) won't change
                if attempt == 0 && matches!(status, Some(0 | 1)) {
                    std::thread::sleep(Duration::from_millis(700));
                    continue;
                }
                return Lookup::NoAddress;
            }
            Err(PostError::RateLimited(after)) => {
                let wait = Duration::from_secs(after.unwrap_or(2u64 << attempt)).min(MAX_BACKOFF);
                progress(-1.0, &format!("Roblox is slowing lookups down, waiting {} s...", wait.as_secs().max(1)), None);
                std::thread::sleep(wait);
            }
            Err(PostError::Auth) => return Lookup::SignedOut,
            Err(PostError::Other(e)) => {
                crate::log::line("LowestPing", &format!("lookup failed: {e}"));
                return Lookup::Refused;
            }
        }
    }
    Lookup::Refused
}

/// Finds the lowest-ping server for `place_id`. `region` limits the circle to one region's cities.
pub fn find_lowest(place_id: i64, region: RegionPref, progress: Progress) -> Result<BestServerMatch, String> {
    let store = accounts::AccountStore::load(accounts::AccountStore::default_path());
    let Some(account) = store.current().or_else(|| store.all().first()).cloned() else {
        // without an account Roblox won't say where servers are: its own numbers only
        let page = server_browser::fetch_public_servers(place_id, 2, None)?;
        return server_browser::pick_best_server(&page.data, ServerSizePref::LowestPing, RegionPref::AutoBest)
            .ok_or_else(|| "No joinable public servers found for this game.".into());
    };
    let cities: Vec<_> = measure_cities(progress).into_iter().filter(|(c, cc, _)| region == RegionPref::AutoBest || region.matches(&format!("{c}, {cc}"))).collect();
    let Some(&(fastest, _, best_ms)) = cities.first() else {
        return Err("Could not measure your ping to any Roblox city in that region (offline, or a firewall blocks it).".into());
    };
    let servers = order_servers(&read_servers(place_id, progress)?, SystemTime::now().duration_since(UNIX_EPOCH).map_or(7, |d| d.as_nanos() as u64));
    if servers.is_empty() {
        return Err("No joinable public servers found for this game.".into());
    }
    let opt_in = datacenters::ipinfo_opted_in();
    let mut census = load_census();
    let known: Vec<Found> = servers.iter().filter_map(|s| known_label(&census, &s.id).map(|l| found(s, l, &cities))).collect();
    let todo: Vec<&GameServer> = servers.iter().filter(|s| known_label(&census, &s.id).is_none()).collect();
    let mut pick: Option<Found> = known.iter().filter(|f| inside(f, best_ms, CIRCLE_STEPS[0].0)).fold(None, |p, f| match p {
        Some(p) if !better(f, &p) => Some(p),
        _ => Some(f.clone()),
    });
    let mut all: Vec<Found> = known;
    let (mut lookups, mut refusals, mut extra_left, mut gap, mut unknown) = (0usize, 0usize, BEST_EXTRA_LOOKUPS, LOOKUP_GAP, 0usize);
    let (mut out_of_region, mut signed_out) = (0usize, false);
    let mut csrf: Option<String> = None;
    let started = Instant::now();
    for s in todo.into_iter().take(MAX_LOOKUPS) {
        if started.elapsed() > SEARCH_TIME_LIMIT {
            crate::log::line("LowestPing", "time limit reached, using the best server found");
            break;
        }
        if let Some(p) = &pick {
            if p.ping.is_some_and(|ms| ms <= best_ms + FASTEST_CITY_SLACK_MS) || extra_left == 0 {
                break;
            }
            extra_left -= 1;
        }
        if lookups > 0 {
            std::thread::sleep(gap);
        }
        let radius = match &pick {
            Some(p) => p.ping.unwrap_or(best_ms).saturating_sub(best_ms + 1),
            None => radius_for(lookups),
        };
        if pick.is_none() && lookups > 0 && radius != radius_for(lookups - 1) {
            pick = all.iter().filter(|f| inside(f, best_ms, radius)).fold(None, |p, f| match p {
                Some(p) if !better(f, &p) => Some(p),
                _ => Some(f.clone()),
            });
            if pick.is_some() {
                continue;
            }
        }
        let eta = (lookups > 0).then(|| (started.elapsed().as_secs_f32() / lookups as f32 * (MAX_LOOKUPS - lookups) as f32).ceil() as u64);
        let text = match &pick {
            Some(p) => format!("Found {} ~{} ms · looking for a better one ({} more)...", p.label, p.ping.unwrap_or(0), extra_left),
            None if radius == u32::MAX => format!("Locating server {}/{MAX_LOOKUPS} · nothing close yet, taking the best anywhere", lookups + 1),
            None => format!("Locating server {}/{MAX_LOOKUPS} · within {radius} ms of {fastest} ({best_ms} ms)", lookups + 1),
        };
        // searching fills the bar to 60%, Best mode's extra checks the rest
        let frac = match &pick {
            Some(_) => 0.6 + 0.4 * (BEST_EXTRA_LOOKUPS - extra_left) as f32 / BEST_EXTRA_LOOKUPS as f32,
            None => 0.1 + 0.5 * lookups as f32 / MAX_LOOKUPS as f32,
        };
        progress(frac, &text, if pick.is_some() { None } else { eta });
        lookups += 1;
        match locate(place_id, &s.id, &account.cookie, &mut csrf, opt_in, progress) {
            Lookup::Located(ip, label) => {
                gap = LOOKUP_GAP;
                remember(&mut census, place_id, &s.id, &ip, &label);
                let f = found(s, label, &cities);
                if f.city.is_none() {
                    unknown += 1;
                } else if f.ping.is_none() {
                    out_of_region += 1;
                }
                let hit = inside(&f, best_ms, radius) && pick.as_ref().is_none_or(|p| better(&f, p));
                if hit {
                    pick = Some(f.clone());
                }
                all.push(f);
            }
            Lookup::NoAddress => {}
            Lookup::SignedOut => {
                signed_out = true;
                break;
            }
            Lookup::Refused => {
                refusals += 1;
                gap = (gap * 2).min(MAX_BACKOFF);
                if refusals >= MAX_REFUSALS {
                    break;
                }
            }
        }
    }
    save_census(census);
    let fallback = || all.iter().filter(|f| f.ping.is_some()).fold(None::<&Found>, |p, f| if p.is_none_or(|p| better(f, p)) { Some(f) } else { p }).cloned();
    let Some(best) = pick.or_else(fallback) else {
        return Err(if signed_out {
            "Your saved Roblox account is signed out. Sign in again under Home > Accounts, then try again.".into()
        } else if out_of_region > 0 && region != RegionPref::AutoBest {
            format!("None of the {out_of_region} servers located is in {}. Try Auto (Best).", region.display_label())
        } else if !opt_in && unknown > 0 {
            "Couldn't place any server: turn on \"Show server location\" in Integrations so servers outside Roblox's main datacenters can be located.".into()
        } else if refusals >= MAX_REFUSALS {
            "Roblox stopped answering location lookups. Try again in a minute.".into()
        } else {
            "Could not locate any servers right now. Try again in a moment.".into()
        });
    };
    let ms = best.ping.unwrap_or(0);
    let mut note = String::new();
    if !best.exact {
        note.push_str("country estimate");
    }
    if ms > best_ms + 30 {
        note = format!("nothing closer came up in {lookups} lookups; your fastest city is {fastest} ({best_ms} ms)");
    }
    crate::log::line("LowestPing", &format!("picked {} {} ms after {lookups} lookups", best.label, ms));
    Ok(BestServerMatch {
        id: best.server.id.clone(),
        playing: best.server.playing,
        max_players: best.server.max_players,
        ping: ms as i32,
        region: Some(best.label.split(',').next().unwrap_or(&best.label).trim().to_owned()),
        measured: true,
        note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn srv(id: &str, playing: i32, fps: f64) -> GameServer {
        GameServer { id: id.into(), max_players: 15, playing, fps, ping: None }
    }

    /// Live: the real search with the saved account (what the Home button runs). Prints only the result.
    #[test]
    #[ignore]
    fn finds_lowest_ping_live() {
        let r = find_lowest(10449761463, RegionPref::AutoBest, &|f, t, _| eprintln!("{:>3.0}% {t}", f.max(0.0) * 100.0));
        eprintln!("RESULT {:?}", r.as_ref().map(server_browser::format_best_server_status));
        assert!(r.is_ok());
    }

    #[test]
    fn cities_aliases_and_countries_resolve() {
        assert_eq!(probe_city("Osasco, São Paulo, BR"), Some(("Sao Paulo", true)));
        assert_eq!(probe_city("Frankfurt am Main, Hesse, DE"), Some(("Frankfurt", true)));
        assert_eq!(probe_city("London, UK"), Some(("London", true)));
        assert_eq!(probe_city("Somewhere, Bavaria, DE"), Some(("Frankfurt", false)), "unknown city -> its country's city");
        assert_eq!(probe_city("Nowhere, ZZ"), None);
        assert_eq!(probe_city("Dublin, Ohio, US"), Some(("Ohio", true)), "US Dublin is Ohio, not Dublin, Ireland");
        assert_eq!(probe_city("Dublin, Leinster, IE"), Some(("Dublin", true)));
        assert_eq!(probe_city("10.1.2.3"), None, "a raw IP is not a place");
        let raw = r#"{"status":2,"joinScript":{"MachineAddress":"10.0.0.5","UdmuxEndpoints":[{"Address":"56.70.55.80","Port":1}]}}"#;
        assert_eq!(public_server_ip(raw).as_deref(), Some("56.70.55.80"), "UDMUX public address, not the private MachineAddress");
        assert_eq!(public_server_ip(r#"{"joinScript":{"MachineAddress":"10.0.0.5"}}"#), None);
        let mut census = json!({"servers": {}, "places": {}});
        remember(&mut census, 1, "raw", "8.8.8.8", "8.8.8.8");
        remember(&mut census, 1, "fra", "128.116.74.1", "Frankfurt");
        assert!(known_label(&census, "raw").is_none() && known_label(&census, "fra").as_deref() == Some("Frankfurt"));
        let measured: Vec<&str> = PROBES.iter().map(|p| p.0).collect();
        assert!(CITY_ALIASES.iter().all(|(_, c)| measured.contains(c)), "every alias points at a measured city");
        assert!(COUNTRY_CITY.iter().all(|(_, c)| measured.contains(c)));
    }

    #[test]
    fn circle_widens_and_servers_are_ordered() {
        assert_eq!(radius_for(0), 15);
        assert_eq!(radius_for(12), 30);
        assert_eq!(radius_for(59), 130);
        assert_eq!(radius_for(60), u32::MAX);
        let ordered = order_servers(&[srv("full", 14, 60.0), srv("slow", 3, 40.0), srv("ok", 9, 60.0)], 1);
        let ids: Vec<&str> = ordered.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["ok", "slow"], "near-full dropped, full-FPS first");
    }

    #[test]
    fn picks_lowest_ping_then_healthier_server() {
        let cities = vec![("Frankfurt", "DE", 39), ("Amsterdam", "NL", 45), ("Tokyo", "JP", 263)];
        let a = found(&srv("a", 5, 60.0), "Amsterdam".into(), &cities);
        let f_slow = found(&srv("f1", 5, 40.0), "Frankfurt am Main, Hesse, DE".into(), &cities);
        let f_fast = found(&srv("f2", 9, 60.0), "Frankfurt am Main, Hesse, DE".into(), &cities);
        let t = found(&srv("t", 5, 60.0), "Tokyo".into(), &cities);
        assert!(better(&f_fast, &a) && better(&f_fast, &f_slow) && better(&a, &t));
        assert!(inside(&a, 39, 15) && !inside(&t, 39, 15));
        assert_eq!(t.ping, Some(263));
    }
}
