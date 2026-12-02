//! Version check and install/update of Roblox builds into `%LOCALAPPDATA%\Muttstrap\version`.
//! Deployment model adapted from Masterstrap (MIT, see THIRD_PARTY_NOTICES.md).
//! Everything here blocks, so call it from a worker thread.
use crate::roblox::{self, APP_SETTINGS};
use crate::{http, settings, version_profiles, win};
use md5::{Digest, Md5};
use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

const VERSION_ATTEMPTS: usize = 5;
const VERSION_TIMEOUT: Duration = Duration::from_secs(20);
const VERSION_RETRY_PAUSE: Duration = Duration::from_millis(800);
const VERSION_CACHE_OK_TTL: Duration = Duration::from_secs(300);
const VERSION_CACHE_ERR_TTL: Duration = Duration::from_secs(30);

/// CDN mirrors and the head start the earlier ones get before these are probed (section 4.1).
const CDN_MIRRORS: [(&str, u64); 5] = [
    ("https://setup.rbxcdn.com", 0),
    ("https://setup-aws.rbxcdn.com", 2),
    ("https://setup-ak.rbxcdn.com", 2),
    ("https://roblox-setup.cachefly.net", 2),
    ("https://s3.amazonaws.com/setup.roblox.com", 4),
];
const PROBE_LIMIT: Duration = Duration::from_secs(30);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Downloads have no overall limit (a big package on a slow line takes a while); a stalled read fails.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// One try plus two retries per package before the install fails (spec 4.5 suggestion).
const DOWNLOAD_ATTEMPTS: usize = 3;
const USER_AGENT: &str = "Roblox/WinInet";
const MIB: u64 = 1024 * 1024;
const MANIFEST_HEADER: &str = "v0";
const MAIN_PACKAGE: &str = "RobloxApp.zip";
const APP_SETTINGS_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<Settings>\r\n\t<ContentFolder>content</ContentFolder>\r\n\t<BaseUrl>http://www.roblox.com</BaseUrl>\r\n</Settings>\r\n";

/// Where each package is unpacked, relative to the build folder ("" = the build folder itself) (section 4.3).
const PACKAGE_FOLDERS: [(&str, &str); 25] = [
    ("RobloxApp.zip", ""),
    ("Libraries.zip", ""),
    ("redist.zip", ""),
    ("WebView2.zip", ""),
    ("shaders.zip", "shaders"),
    ("shaders-2.zip", "shaders"),
    ("ssl.zip", "ssl"),
    ("WebView2RuntimeInstaller.zip", "WebView2RuntimeInstaller"),
    ("content-avatar.zip", r"content\avatar"),
    ("content-configs.zip", r"content\configs"),
    ("content-fonts.zip", r"content\fonts"),
    ("content-sky.zip", r"content\sky"),
    ("content-sounds.zip", r"content\sounds"),
    ("content-textures.zip", r"content\textures"),
    ("content-textures2.zip", r"content\textures"),
    ("content-models.zip", r"content\models"),
    ("content-textures3.zip", r"PlatformContent\pc\textures"),
    ("content-terrain.zip", r"PlatformContent\pc\terrain"),
    ("content-platform-fonts.zip", r"PlatformContent\pc\fonts"),
    ("content-platform-dictionaries.zip", r"PlatformContent\pc\shared_compression_dictionaries"),
    ("extracontent-luapackages.zip", r"ExtraContent\LuaPackages"),
    ("extracontent-translations.zip", r"ExtraContent\translations"),
    ("extracontent-models.zip", r"ExtraContent\models"),
    ("extracontent-textures.zip", r"ExtraContent\textures"),
    ("extracontent-places.zip", r"ExtraContent\places"),
];

/// One package line group from the manifest, kept only when it maps to a folder.
#[derive(Debug, Clone, PartialEq)]
pub struct Package {
    pub name: String,
    pub md5: String,
    pub packed: u64,
    pub unpacked: u64,
    /// Destination relative to the build folder.
    pub folder: String,
}

/// What a launch needs: which build, channel, where, and whether it still has to be installed.
#[derive(Debug, PartialEq)]
pub struct Plan {
    pub version: String,
    pub channel: String,
    pub dir: PathBuf,
    pub needs_install: bool,
}

/// `%LOCALAPPDATA%\Muttstrap\Downloads`: packages cached by MD5 so updates reuse unchanged ones.
fn downloads_dir() -> Option<PathBuf> {
    roblox::local_dir().map(|d| d.join("Downloads"))
}

/// Roblox's own package cache, read (never written) to skip downloads it already made.
fn roblox_cache_file(md5: &str) -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join("Roblox").join("Downloads").join(md5))
}

// ---- HTTP ----

/// Two clients: [0] Windows 11 WinHTTP/Manual/Direct configured agent, [1] pure direct fallback.
fn agents_for(url: &str) -> [ureq::Agent; 2] {
    [
        http::build_agent(url, USER_AGENT, CONNECT_TIMEOUT, READ_TIMEOUT),
        http::build_direct_agent(USER_AGENT, CONNECT_TIMEOUT, READ_TIMEOUT),
    ]
}

/// Standard quick-pick Roblox deployment channels shown in the Version Profiles dialog.
#[cfg(test)]
pub const KNOWN_CHANNELS: [&str; 9] = [
    "LIVE",
    "zlive",
    "zlive1",
    "zlive2",
    "zcanary",
    "zcanary1",
    "zintegration",
    "zavatarteam",
    "zflag",
];

/// Normalizes a deployment channel name (blank or invalid -> `"LIVE"`).
pub fn normalize_channel(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty()
        || t.len() > 48
        || !t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return "LIVE".into();
    }
    if t.eq_ignore_ascii_case("live") || t.eq_ignore_ascii_case("production") {
        "LIVE".into()
    } else {
        t.to_owned()
    }
}

/// Builds the ordered client-version endpoint list for `channel`.
pub fn version_urls_for_channel(channel: &str) -> Vec<String> {
    let ch = normalize_channel(channel);
    let mut urls = vec![
        format!("https://clientsettings.roblox.com/v2/client-version/WindowsPlayer/channel/{ch}"),
        format!("https://clientsettingscdn.roblox.com/v2/client-version/WindowsPlayer/channel/{ch}"),
    ];
    if ch.eq_ignore_ascii_case("LIVE") {
        urls.push("https://clientsettings.roblox.com/v2/client-version/WindowsPlayer".into());
    }
    urls
}

/// Outcome of a single HTTP text GET distinguishing 404 / 401-403 from network/5xx failures.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HttpText {
    Ok { body: String, last_modified: Option<String> },
    NotFound,
    Unauthorized,
    NetworkError,
}

/// Metadata parsed from a Roblox deployment's `rbxPkgManifest.txt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeploymentDetails {
    pub hash: String,
    pub exists: bool,
    pub network_error: bool,
    pub package_count: usize,
    pub total_compressed_bytes: u64,
    pub last_modified: Option<String>,
}

/// GET text distinguishing HTTP 404 and 401/403 from 5xx / timeout / DNS errors.
fn get_text_with_meta(url: &str, timeout: Duration) -> HttpText {
    let mut saw_error = false;
    for agent in agents_for(url) {
        match agent.get(url).timeout(timeout).call() {
            Ok(resp) => {
                let last_modified = resp.header("Last-Modified").map(str::to_owned);
                match resp.into_string() {
                    Ok(body) => return HttpText::Ok { body, last_modified },
                    Err(_) => saw_error = true,
                }
            }
            Err(ureq::Error::Status(404, _)) => return HttpText::NotFound,
            Err(ureq::Error::Status(401 | 403, _)) => return HttpText::Unauthorized,
            Err(_) => saw_error = true,
        }
    }
    if saw_error {
        HttpText::NetworkError
    } else {
        HttpText::NotFound
    }
}

/// Builds candidate manifest/package prefixes for `channel`:
/// non-LIVE tries `/channel/{ch_lower}/` -> `/channel/common/` -> root; LIVE tries `/channel/common/` -> root.
fn channel_prefixes(base: &str, channel: &str) -> Vec<String> {
    let ch = normalize_channel(channel);
    let mut out = Vec::with_capacity(3);
    if !ch.eq_ignore_ascii_case("LIVE") {
        out.push(format!("{base}/channel/{}", ch.to_ascii_lowercase()));
    }
    out.push(format!("{base}/channel/common"));
    out.push(base.to_owned());
    out
}

/// Fetches `{prefix}/{version}-rbxPkgManifest.txt` walking `channel_prefixes`, returning
/// `(HttpText, winning_prefix)`.
fn fetch_manifest_for_channel(
    base: &str,
    channel: &str,
    version: &str,
    fetch: &dyn Fn(&str) -> HttpText,
) -> (HttpText, String) {
    let prefixes = channel_prefixes(base, channel);
    let mut last = HttpText::NotFound;
    for prefix in &prefixes {
        let url = format!("{prefix}/{version}-rbxPkgManifest.txt");
        match fetch(&url) {
            HttpText::Ok { body, last_modified } => {
                return (HttpText::Ok { body, last_modified }, prefix.clone());
            }
            HttpText::NotFound | HttpText::Unauthorized => {
                last = HttpText::NotFound;
            }
            HttpText::NetworkError => {
                return (HttpText::NetworkError, prefix.clone());
            }
        }
    }
    (last, prefixes.last().cloned().unwrap_or_else(|| base.to_owned()))
}

// ---- version check (section 3 + multi-channel TTL cache) ----

struct CachedVersion {
    fetched_at: Instant,
    version: Option<String>,
    /// dotted build number from the same response, e.g. `0.701.0.7010706`
    number: Option<String>,
}

fn version_cache() -> &'static Mutex<HashMap<String, CachedVersion>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedVersion>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The current build name (`version-...`) for `channel` (with 5 min OK / 30 s error TTL cache
/// and graceful fallback to `LIVE` if a non-LIVE channel returns HTTP 401/403).
pub fn latest_version_for_channel(channel: &str) -> Option<String> {
    let ch = normalize_channel(channel);
    let key = ch.to_ascii_lowercase();
    {
        let g = version_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = g.get(&key) {
            let ttl = if entry.version.is_some() {
                VERSION_CACHE_OK_TTL
            } else {
                VERSION_CACHE_ERR_TTL
            };
            if entry.fetched_at.elapsed() < ttl {
                return entry.version.clone();
            }
        }
    }

    let urls = version_urls_for_channel(&ch);
    let mut saw_unauth = false;
    let mut resolved = None;
    let mut number = None;
    for attempt in 0..VERSION_ATTEMPTS {
        let url = &urls[attempt % urls.len()];
        match get_text_with_meta(url, VERSION_TIMEOUT) {
            HttpText::Ok { body, .. } => {
                if let Some(v) = parse_client_version(&body) {
                    resolved = Some(v);
                    number = parse_version_number(&body);
                    break;
                }
            }
            HttpText::Unauthorized => {
                saw_unauth = true;
                break;
            }
            _ => {}
        }
        if attempt + 1 < VERSION_ATTEMPTS {
            thread::sleep(VERSION_RETRY_PAUSE);
        }
    }

    if resolved.is_none() && saw_unauth && !ch.eq_ignore_ascii_case("LIVE") {
        crate::log::line(
            crate::log::LAUNCH,
            &format!("Channel '{ch}' returned HTTP 401/403 (restricted); falling back to LIVE."),
        );
        return latest_version_for_channel("LIVE");
    }

    version_cache().lock().unwrap_or_else(|p| p.into_inner()).insert(
        key,
        CachedVersion {
            fetched_at: Instant::now(),
            version: resolved.clone(),
            number,
        },
    );
    resolved
}

/// Probes whether a deployment channel is publicly reachable right now, distinguishing
/// HTTP 401/403 channel restriction from 404 or network errors for the Version Picker UI.
pub fn probe_channel_status(channel: &str) -> Result<String, String> {
    let ch = normalize_channel(channel);
    let urls = version_urls_for_channel(&ch);
    let mut saw_unauth = false;
    let mut saw_404 = false;
    for url in &urls {
        match get_text_with_meta(url, Duration::from_secs(10)) {
            HttpText::Ok { body, .. } => {
                if let Some(ver) = parse_client_version(&body) {
                    return Ok(format!("Channel '{ch}' is active: {ver}"));
                }
            }
            HttpText::Unauthorized => {
                saw_unauth = true;
                break;
            }
            HttpText::NotFound => saw_404 = true,
            HttpText::NetworkError => {}
        }
    }
    if saw_unauth {
        Err(format!(
            "Channel '{ch}' is restricted by Roblox (HTTP 401/403) — launches will fall back to LIVE unless authorized."
        ))
    } else if saw_404 {
        Err(format!("Channel '{ch}' was not found on Roblox clientsettings (HTTP 404)."))
    } else {
        Err(format!("Could not reach Roblox clientsettings API for '{ch}' (network error)."))
    }
}

/// The current LIVE build name (`version-...`), or None when Roblox's API can't be reached.
#[cfg(test)]
fn latest_version() -> Option<String> {
    latest_version_for_channel("LIVE")
}

#[cfg(test)]
fn latest_version_with(fetch: &dyn Fn(&str) -> Option<String>, pause: Duration) -> Option<String> {
    let urls = version_urls_for_channel("LIVE");
    for attempt in 0..VERSION_ATTEMPTS {
        if let Some(v) = fetch(&urls[attempt % urls.len()]).as_deref().and_then(parse_client_version) {
            return Some(v);
        }
        if attempt + 1 < VERSION_ATTEMPTS {
            thread::sleep(pause);
        }
    }
    None
}

/// Dotted build number (`0.701.0.7010706`) of the channel's latest build, from the cached response
/// [`latest_version_for_channel`] fetched (no extra request when it is fresh).
pub fn latest_version_number_for_channel(channel: &str) -> Option<String> {
    latest_version_for_channel(channel)?;
    let key = normalize_channel(channel).to_ascii_lowercase();
    let cache = version_cache().lock().unwrap_or_else(|p| p.into_inner());
    cache.get(&key)?.number.clone()
}

/// `version` from the API's JSON when it looks like `0.701.0.7010706`.
fn parse_version_number(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let n = v.get("version")?.as_str()?;
    (n.split('.').count() == 4 && n.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())))
        .then(|| n.to_owned())
}

/// `clientVersionUpload` from the API's JSON, if it is a safe build name.
fn parse_client_version(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let name = v.get("clientVersionUpload")?.as_str()?;
    is_valid_version_guid(name).then(|| name.to_owned())
}

/// Validates a Roblox version GUID (`version-` followed by 8..=32 ASCII alphanumeric characters).
/// Rejects path traversal (`..`, slashes), dots, whitespace, and malformed hashes.
pub fn is_valid_version_guid(s: &str) -> bool {
    s.strip_prefix("version-")
        .is_some_and(|h| (8..=32).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Inspects whether a historical or current Roblox deployment exists on the CDN.
/// Tries `/channel/common/{version}-rbxPkgManifest.txt`, falling back on HTTP 404 to
/// `/{version}-rbxPkgManifest.txt`. Distinguishes 404 (`exists=false, network_error=false`)
/// from 5xx/timeout/DNS (`network_error=true`).
pub fn inspect_deployment(version: &str) -> DeploymentDetails {
    if !is_valid_version_guid(version) {
        return DeploymentDetails {
            hash: version.to_owned(),
            exists: false,
            network_error: false,
            package_count: 0,
            total_compressed_bytes: 0,
            last_modified: None,
        };
    }
    inspect_deployment_with(CDN_MIRRORS[0].0, version, &|url| get_text_with_meta(url, VERSION_TIMEOUT))
}

fn inspect_deployment_with(base: &str, version: &str, fetch: &dyn Fn(&str) -> HttpText) -> DeploymentDetails {
    let missing = |network_error: bool| DeploymentDetails {
        hash: version.to_owned(),
        exists: false,
        network_error,
        package_count: 0,
        total_compressed_bytes: 0,
        last_modified: None,
    };
    if !is_valid_version_guid(version) {
        return missing(false);
    }
    match fetch_manifest_for_channel(base, "LIVE", version, fetch).0 {
        HttpText::Ok { body, last_modified } => parse_deployment_details(version, &body, last_modified),
        HttpText::NotFound | HttpText::Unauthorized => missing(false),
        HttpText::NetworkError => missing(true),
    }
}

fn parse_deployment_details(version: &str, body: &str, last_modified: Option<String>) -> DeploymentDetails {
    let lines: Vec<&str> = body.split('\n').map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.first() != Some(&MANIFEST_HEADER) {
        return DeploymentDetails {
            hash: version.to_owned(),
            exists: false,
            network_error: false,
            package_count: 0,
            total_compressed_bytes: 0,
            last_modified: None,
        };
    }
    let mut package_count = 0usize;
    let mut total_compressed_bytes = 0u64;
    let mut i = 1;
    while i + 3 < lines.len() {
        let compressed = lines[i + 2].parse::<u64>().ok();
        let uncompressed = lines[i + 3].parse::<u64>().ok();
        if let (Some(packed), Some(_)) = (compressed, uncompressed) {
            package_count += 1;
            total_compressed_bytes = total_compressed_bytes.saturating_add(packed);
        }
        i += 4;
    }
    DeploymentDetails {
        hash: version.to_owned(),
        exists: true,
        network_error: false,
        package_count,
        total_compressed_bytes,
        last_modified,
    }
}

/// Plan: newest LIVE build, else the newest complete build already installed (section 6 step 2).
#[allow(dead_code)]
pub fn plan(root: &Path, latest: Option<String>) -> Result<Plan, String> {
    let local = || roblox::newest_build(root)?.parent()?.file_name()?.to_str().map(str::to_owned);
    let version = latest.or_else(local).ok_or("Roblox API unreachable and no local build.")?;
    let dir = root.join(&version);
    let needs_install = !roblox::is_complete(&dir);
    Ok(Plan {
        version,
        channel: "LIVE".into(),
        dir,
        needs_install,
    })
}

/// Plans an install/launch for the active or `-versionprofile` override profile using atomic
/// Park-and-Rename (`version_profiles::ensure_active`), honoring the profile's deployment channel
/// unless `force_live_channel` is enabled.
pub fn plan_for_profile(
    versions_root: &Path,
    parked_root: &Path,
    state: &mut version_profiles::ProfilesState,
    override_profile_id: Option<&str>,
    force_live_channel: bool,
) -> Result<Plan, String> {
    plan_for_profile_with(
        versions_root,
        parked_root,
        state,
        override_profile_id,
        force_live_channel,
        latest_version_for_channel,
    )
}

fn plan_for_profile_with(
    versions_root: &Path,
    parked_root: &Path,
    state: &mut version_profiles::ProfilesState,
    override_profile_id: Option<&str>,
    force_live_channel: bool,
    fetch_latest: impl FnOnce(&str) -> Option<String>,
) -> Result<Plan, String> {
    state.ensure_builtin();
    let profile = state.resolve_profile(override_profile_id)?.clone();
    let effective_channel = if force_live_channel {
        "LIVE".to_owned()
    } else {
        normalize_channel(&profile.channel)
    };
    let version = if let Some(pin) = profile.pinned_version_guid.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if !is_valid_version_guid(pin) {
            return Err(format!("Invalid pinned version hash: {pin}"));
        }
        pin.to_owned()
    } else {
        fetch_latest(&effective_channel)
            .or_else(|| {
                profile
                    .installed_version_guid
                    .clone()
                    .filter(|g| is_valid_version_guid(g))
            })
            .or_else(|| {
                roblox::newest_build(versions_root)?
                    .parent()?
                    .file_name()?
                    .to_str()
                    .map(str::to_owned)
            })
            .ok_or_else(|| "Roblox API unreachable and no local build.".to_owned())?
    };

    let dir = version_profiles::ensure_active(state, versions_root, parked_root, &profile.id, &version);
    let needs_install = !roblox::is_complete(&dir);
    Ok(Plan {
        version,
        channel: effective_channel,
        dir,
        needs_install,
    })
}

/// Structured download/launch progress reported to `SplashWindow` and the footer.
#[derive(Clone, Debug, PartialEq)]
pub struct InstallProgress {
    pub message: String,
    pub detail: String,
    pub fraction: f32,
    pub indeterminate: bool,
}

impl InstallProgress {
    pub fn stage(message: impl Into<String>, fraction: f32) -> Self {
        Self {
            message: message.into(),
            detail: String::new(),
            fraction: fraction.clamp(0.0, 1.0),
            indeterminate: false,
        }
    }

    pub fn indeterminate(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            detail: String::new(),
            fraction: 0.0,
            indeterminate: true,
        }
    }
}

/// Ensure with structured byte/package progress and cooperative cancellation (for `SplashWindow`).
pub fn ensure_with_progress(
    plan: &Plan,
    cancel: &AtomicBool,
    on_progress: &dyn Fn(&InstallProgress),
) -> Result<PathBuf, String> {
    if cancel.load(Ordering::SeqCst) {
        return Err("Launch cancelled by user.".into());
    }
    if plan.needs_install {
        let downloads = downloads_dir().ok_or("LOCALAPPDATA is not set")?;
        install_with_progress(&plan.version, &plan.channel, &plan.dir, &downloads, cancel, on_progress)?;
    }
    if cancel.load(Ordering::SeqCst) {
        return Err("Launch cancelled by user.".into());
    }
    if !roblox::is_complete(&plan.dir) {
        eprintln!("Install verification failed: {}", plan.dir.display());
        return Err("install verification failed".into());
    }
    // `cleanup_old` skips any folder whose exe is currently running and never touches ParkedVersions\.
    if let Some(root) = plan.dir.parent() {
        cleanup_old(root, &plan.version);
    }
    Ok(plan.dir.join(roblox::PLAYER_EXE))
}

// ---- install (section 4) ----

fn install_with_progress(
    version: &str,
    channel: &str,
    dir: &Path,
    downloads: &Path,
    cancel: &AtomicBool,
    on_progress: &dyn Fn(&InstallProgress),
) -> Result<(), String> {
    if !is_valid_version_guid(version) {
        return Err(format!("Invalid Roblox version hash: {version}"));
    }
    on_progress(&InstallProgress::stage("Connecting to Roblox CDN...", 0.05));
    // the marker goes first so an interrupted reinstall never looks complete
    let _ = fs::remove_file(dir.join(APP_SETTINGS));
    let base = pick_cdn()?;
    if cancel.load(Ordering::SeqCst) {
        return Err("Launch cancelled by user.".into());
    }
    on_progress(&InstallProgress::stage("Fetching package manifest...", 0.10));
    let (manifest_res, winning_prefix) =
        fetch_manifest_for_channel(base, channel, version, &|url| get_text_with_meta(url, MANIFEST_TIMEOUT));
    let manifest = match manifest_res {
        HttpText::Ok { body, .. } => body,
        HttpText::NotFound | HttpText::Unauthorized => {
            return Err(format!("Roblox package manifest not found for {version} ({channel})."))
        }
        HttpText::NetworkError => return Err("Cannot download the Roblox package manifest.".into()),
    };
    let packages = parse_manifest(&manifest)?;
    check_disk(dir, &packages)?;
    for d in [dir, downloads] {
        fs::create_dir_all(d).map_err(|e| format!("Cannot create {}: {e}", d.display()))?;
    }

    let total_pkgs = packages.len().max(1);
    let total_bytes: u64 = packages.iter().map(|p| p.packed).sum::<u64>().max(1);
    let mut completed_bytes: u64 = 0;

    // Downloads run one at a time; each finished package is unpacked in the background meanwhile.
    thread::scope(|s| {
        let mut unpacking = vec![];
        for (idx, pkg) in packages.iter().enumerate() {
            if cancel.load(Ordering::SeqCst) {
                return Err("Launch cancelled by user.".into());
            }
            let base_done = completed_bytes;
            let pkg_num = idx + 1;
            let zip = fetch_package_with_progress(
                base,
                channel,
                &winning_prefix,
                version,
                pkg,
                downloads,
                cancel,
                &|pkg_done| {
                    let overall = base_done.saturating_add(pkg_done).min(total_bytes);
                    // Map downloads into 0.12..=0.82 of the splash bar
                    let frac = 0.12 + 0.70 * (overall as f32 / total_bytes as f32);
                    on_progress(&InstallProgress {
                        message: progress_text(&pkg.name, pkg_done, pkg.packed),
                        detail: format!(
                            "Package {pkg_num} / {total_pkgs} • {:.1} MB / {:.1} MB",
                            overall as f64 / MIB as f64,
                            total_bytes as f64 / MIB as f64
                        ),
                        fraction: frac,
                        indeterminate: false,
                    });
                },
            )?;
            completed_bytes = completed_bytes.saturating_add(pkg.packed);
            let dest = dir.join(&pkg.folder);
            unpacking.push(s.spawn(move || extract(&zip, &dest)));
        }
        on_progress(&InstallProgress {
            message: "Installing Roblox...".into(),
            detail: format!("Finalizing {total_pkgs} packages..."),
            fraction: 0.88,
            indeterminate: false,
        });
        unpacking.into_iter().try_for_each(|h| h.join().map_err(|_| "extraction crashed".to_string())?)
    })?;

    settings::write_atomic(&dir.join(APP_SETTINGS), APP_SETTINGS_XML.as_bytes())
        .map_err(|e| format!("Cannot write {APP_SETTINGS}: {e}"))?;
    prune_downloads(downloads, &packages);
    on_progress(&InstallProgress::stage("Roblox installed.", 0.92));
    Ok(())
}

/// Installs an isolated Roblox Studio (`WindowsStudio64`) build into `dir`, reusing shared `downloads` MD5 cache.
pub fn install_studio_build(
    version: &str,
    dir: &Path,
    downloads: &Path,
    cancel: &AtomicBool,
    report: &dyn Fn(&str),
) -> Result<(), String> {
    if !is_valid_version_guid(version) {
        return Err(format!("Invalid Studio version hash: {version}"));
    }
    let base = pick_cdn()?;
    let (manifest_res, winning_prefix) =
        fetch_manifest_for_channel(base, "LIVE", version, &|url| get_text_with_meta(url, MANIFEST_TIMEOUT));
    let manifest = match manifest_res {
        HttpText::Ok { body, .. } => body,
        _ => return Err(format!("Roblox Studio package manifest not found for {version}.")),
    };
    let packages = parse_manifest_with(&manifest, crate::studio::studio_package_folder, "RobloxStudio.zip")?;
    check_disk(dir, &packages)?;
    for d in [dir, downloads] {
        fs::create_dir_all(d).map_err(|e| format!("Cannot create {}: {e}", d.display()))?;
    }
    thread::scope(|s| {
        let mut unpacking = vec![];
        for (idx, pkg) in packages.iter().enumerate() {
            if cancel.load(Ordering::SeqCst) {
                return Err("Studio install cancelled.".into());
            }
            report(&format!("Downloading Studio ({}/{}) {}...", idx + 1, packages.len(), pkg.name));
            let zip = fetch_package_with_progress(
                base,
                "LIVE",
                &winning_prefix,
                version,
                pkg,
                downloads,
                cancel,
                &|_| {},
            )?;
            let dest = dir.join(&pkg.folder);
            unpacking.push(s.spawn(move || extract(&zip, &dest)));
        }
        report("Unpacking Roblox Studio...");
        unpacking.into_iter().try_for_each(|h| h.join().map_err(|_| "Studio extraction crashed".to_string())?)
    })
}

/// First mirror whose `versionStudio` answers wins; later mirrors start after their head start.
fn pick_cdn() -> Result<&'static str, String> {
    let (tx, rx) = mpsc::channel();
    let decided = Arc::new(AtomicBool::new(false));
    for (base, delay) in CDN_MIRRORS {
        let (tx, decided) = (tx.clone(), decided.clone());
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(delay));
            if decided.load(Ordering::SeqCst) {
                return;
            }
            let url = format!("{base}/versionStudio");
            let alive = http::build_agent(&url, USER_AGENT, CONNECT_TIMEOUT, PROBE_LIMIT)
                .get(&url)
                .timeout(PROBE_LIMIT)
                .call()
                .ok()
                .and_then(|r| r.into_string().ok())
                .is_some_and(|body| body.trim().starts_with("version-"));
            if alive {
                let _ = tx.send(base); // the receiver is gone once another mirror won
            }
        });
    }
    drop(tx); // so recv fails at once when every probe has failed
    let base = rx.recv_timeout(PROBE_LIMIT).map_err(|_| "No Roblox deployment endpoint reachable.")?;
    decided.store(true, Ordering::SeqCst);
    Ok(base)
}

/// Parses `rbxPkgManifest.txt`: a `v0` line, then groups of name / md5 / packed size / unpacked size.
fn parse_manifest(text: &str) -> Result<Vec<Package>, String> {
    parse_manifest_with(text, package_folder, MAIN_PACKAGE)
}

fn parse_manifest_with(
    text: &str,
    folder_fn: fn(&str) -> Option<String>,
    required_main: &str,
) -> Result<Vec<Package>, String> {
    let lines: Vec<&str> = text.split('\n').map(str::trim).collect();
    if lines.first() != Some(&MANIFEST_HEADER) {
        return Err("Unexpected package manifest version.".into());
    }
    let mut packages = vec![];
    let mut i = 1;
    while i + 3 < lines.len() {
        let (name, md5) = (lines[i], lines[i + 1]);
        let sizes = lines[i + 2].parse().ok().zip(lines[i + 3].parse().ok());
        i += 4;
        let (Some((packed, unpacked)), Some(folder)) = (sizes, folder_fn(name)) else { continue };
        // the md5 becomes a file name in Downloads, so it must be exactly that
        if md5.len() != 32 || !md5.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        packages.push(Package { name: name.into(), md5: md5.into(), packed, unpacked, folder });
    }
    if !packages.iter().any(|p| p.name.eq_ignore_ascii_case(required_main)) {
        return Err(format!("{required_main} is missing from the manifest."));
    }
    Ok(packages)
}

/// Destination folder for a package: the fixed table, else heuristic naming rules for newer packages.
/// None = not a package we install (the launcher exe).
fn package_folder(name: &str) -> Option<String> {
    if let Some((_, f)) = PACKAGE_FOLDERS.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
        return Some((*f).to_owned());
    }
    let stem = name.strip_suffix(".zip")?;
    // only plain names, since the suffix becomes a folder and the name part of a URL
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return None;
    }
    eprintln!("unknown Roblox package {name}; placed by name rules");
    let folder = match (stem.strip_prefix("extracontent-"), stem.strip_prefix("content-")) {
        (Some(rest), _) => format!(r"ExtraContent\{rest}"),
        (None, Some(rest)) => format!(r"content\{rest}"),
        _ => String::new(),
    };
    Some(folder)
}

/// Fails when the drive cannot hold every package plus its unpacked files (section 4.4).
fn check_disk(dir: &Path, packages: &[Package]) -> Result<(), String> {
    let need: u64 = packages.iter().map(|p| p.packed + p.unpacked).sum();
    // the build folder may not exist yet; ask about the nearest folder that does
    let Some(free) = dir.ancestors().find(|a| a.is_dir()).and_then(win::free_disk_space) else {
        return Ok(()); // unknown free space: let the writes themselves fail if it is short
    };
    if free < need {
        return Err(format!("Not enough disk space: need {} MB, have {} MB.", need / MIB, free / MIB));
    }
    Ok(())
}

enum DownloadErr {
    NotFound(String),
    Other(String),
}

impl DownloadErr {
    fn into_message(self) -> String {
        match self {
            Self::NotFound(m) | Self::Other(m) => m,
        }
    }
}

/// Returns the cached package `Downloads\<md5>`, downloading it unless a verified copy exists.
/// Tries `winning_prefix` first, then remaining channel prefixes (`/channel/<ch>/`, `/channel/common/`, root).
#[allow(clippy::too_many_arguments)]
fn fetch_package_with_progress(
    base: &str,
    channel: &str,
    winning_prefix: &str,
    version: &str,
    pkg: &Package,
    downloads: &Path,
    cancel: &AtomicBool,
    on_bytes: &dyn Fn(u64),
) -> Result<PathBuf, String> {
    if cancel.load(Ordering::SeqCst) {
        return Err("Launch cancelled by user.".into());
    }
    let cache = downloads.join(&pkg.md5);
    let part = downloads.join(format!("{}.part", pkg.md5));
    if md5_matches(&cache, &pkg.md5) {
        on_bytes(pkg.packed);
        return Ok(cache);
    }
    if let Some(theirs) = roblox_cache_file(&pkg.md5).filter(|p| md5_matches(p, &pkg.md5)) {
        if fs::copy(&theirs, &part).is_ok() && fs::rename(&part, &cache).is_ok() {
            on_bytes(pkg.packed);
            return Ok(cache);
        }
    }
    let mut prefixes = vec![winning_prefix.to_owned()];
    for p in channel_prefixes(base, channel) {
        if !prefixes.iter().any(|existing| existing == &p) {
            prefixes.push(p);
        }
    }
    let urls: Vec<String> = prefixes.into_iter().map(|p| format!("{p}/{version}-{}", pkg.name)).collect();

    let mut last_error = String::new();
    for url in &urls {
        let mut saw_404 = false;
        for _ in 0..DOWNLOAD_ATTEMPTS {
            if cancel.load(Ordering::SeqCst) {
                let _ = fs::remove_file(&part);
                return Err("Launch cancelled by user.".into());
            }
            match download_to(url, &part, pkg, cancel, on_bytes) {
                Ok(()) if md5_matches(&part, &pkg.md5) => {
                    return fs::rename(&part, &cache)
                        .map(|()| cache)
                        .map_err(|e| format!("Cannot save {}: {e}", pkg.name));
                }
                Ok(()) => last_error = format!("Checksum failed for {}.", pkg.name),
                Err(DownloadErr::NotFound(e)) => {
                    last_error = e;
                    saw_404 = true;
                    break;
                }
                Err(e) => {
                    last_error = e.into_message();
                    if cancel.load(Ordering::SeqCst) {
                        let _ = fs::remove_file(&part);
                        return Err(last_error);
                    }
                }
            }
            eprintln!("{last_error}");
        }
        if !saw_404 {
            break;
        }
    }
    let _ = fs::remove_file(&part);
    Err(last_error)
}

/// Streams one package into `part`, reporting progress each time another MB has arrived.
fn download_to(
    url: &str,
    part: &Path,
    pkg: &Package,
    cancel: &AtomicBool,
    on_bytes: &dyn Fn(u64),
) -> Result<(), DownloadErr> {
    let failed = |e: &dyn std::fmt::Display| format!("Download of {} failed: {e}", pkg.name);
    let resp = match http::build_agent(url, USER_AGENT, CONNECT_TIMEOUT, READ_TIMEOUT).get(url).call() {
        Ok(r) => r,
        Err(ureq::Error::Status(404, _)) => return Err(DownloadErr::NotFound(format!("{} not found (HTTP 404)", pkg.name))),
        Err(e) => return Err(DownloadErr::Other(failed(&e))),
    };
    let mut body = resp.into_reader();
    let mut file = fs::File::create(part).map_err(|e| DownloadErr::Other(failed(&e)))?;
    let mut buf = vec![0u8; 64 * 1024];
    let (mut done, mut shown_mb) = (0u64, None);
    on_bytes(0);
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(DownloadErr::Other("Launch cancelled by user.".into()));
        }
        let n = body.read(&mut buf).map_err(|e| DownloadErr::Other(failed(&e)))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| DownloadErr::Other(failed(&e)))?;
        done += n as u64;
        if shown_mb != Some(done / MIB) {
            shown_mb = Some(done / MIB);
            on_bytes(done);
        }
    }
    on_bytes(done);
    file.sync_all().map_err(|e| DownloadErr::Other(failed(&e)))
}

fn progress_text(name: &str, done: u64, total: u64) -> String {
    format!("Downloading {name} - {}MB / {}MB", done / MIB, total / MIB)
}

/// MD5 of the whole file as lowercase hex, or None when it can't be read.
fn file_md5(path: &Path) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let mut hasher = Md5::new();
    io::copy(&mut f, &mut hasher).ok()?;
    Some(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// True when the file exists and hashes to `expected` (hex in either case).
fn md5_matches(path: &Path, expected: &str) -> bool {
    file_md5(path).is_some_and(|h| h.eq_ignore_ascii_case(expected))
}

/// Where a zip entry may be written, relative to the destination. Ok(None) = skip it.
/// Leading slashes are trimmed so the name stays relative; `..` and drive letters are refused.
fn entry_path(raw: &str) -> Result<Option<PathBuf>, String> {
    let name = raw.replace('\\', "/");
    let name = name.trim_start_matches('/');
    if name.is_empty() {
        return Ok(None);
    }
    let rel = Path::new(name);
    if name.contains(':') || !rel.components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir)) {
        return Err(format!("Zip path traversal: {raw}"));
    }
    Ok(Some(rel.to_path_buf()))
}

/// Unpacks `zip` into `dest`, overwriting files (section 4.6 `extract`).
/// Files are written in place: the build only counts as complete once AppSettings.xml is written
/// after every package, so a half-unpacked build is never launched.
fn extract(zip: &Path, dest: &Path) -> Result<(), String> {
    let failed = |e: &dyn std::fmt::Display| format!("Cannot unpack {}: {e}", zip.display());
    fs::create_dir_all(dest).map_err(|e| failed(&e))?;
    let mut archive = zip::ZipArchive::new(fs::File::open(zip).map_err(|e| failed(&e))?).map_err(|e| failed(&e))?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| failed(&e))?;
        let Some(rel) = entry_path(entry.name())? else { continue };
        let out = dest.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&out).map_err(|e| failed(&e))?;
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(|e| failed(&e))?;
        }
        let mut file = fs::File::create(&out).map_err(|e| failed(&e))?;
        io::copy(&mut entry, &mut file).map_err(|e| failed(&e))?;
    }
    Ok(())
}

/// Removes leftover `.part` files and cached packages the current build no longer uses.
fn prune_downloads(downloads: &Path, keep: &[Package]) {
    let Ok(entries) = fs::read_dir(downloads) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let in_use = keep.iter().any(|p| p.md5.eq_ignore_ascii_case(&name));
        if !in_use && entry.path().is_file() {
            if let Err(e) = fs::remove_file(entry.path()) {
                eprintln!("Could not delete cached package {name}: {e}");
            }
        }
    }
}

/// True when `exe` resides inside `dir` (case-insensitive Windows path prefix check).
fn exe_in_dir(exe: &Path, dir: &Path) -> bool {
    let exe_n = exe.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    let dir_n = dir.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase();
    !dir_n.is_empty() && exe_n.strip_prefix(&dir_n).is_some_and(|rest| rest.starts_with('\\'))
}

/// Deletes every other `version-*` build under `root`.
/// Never deletes a folder whose `RobloxPlayerBeta.exe` is currently running (`pids_named` + `process_image`),
/// and never touches `ParkedVersions\`, `profile-*`, or dot-prefixed `.stale-*` directories.
fn cleanup_old(root: &Path, keep: &str) {
    let running_exes: Vec<PathBuf> = win::pids_named(&[roblox::PLAYER_EXE, crate::studio::STUDIO_EXE])
        .into_iter()
        .filter_map(win::process_image)
        .collect();
    cleanup_old_with_running(root, keep, &running_exes);
}

fn cleanup_old_with_running(root: &Path, keep: &str, running_exes: &[PathBuf]) {
    // Never touch ParkedVersions\ even if ensure() fell back to a parked path.
    if root
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("ParkedVersions"))
    {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let lower = name.to_ascii_lowercase();
        if lower == "parkedversions" || lower.starts_with('.') || lower.starts_with("profile-") {
            continue;
        }
        let is_old = lower.starts_with("version-") && !name.eq_ignore_ascii_case(keep);
        let path = entry.path();
        if !is_old || !path.is_dir() {
            continue;
        }
        if running_exes.iter().any(|exe| exe_in_dir(exe, &path)) {
            eprintln!("Skipping old version folder {name}: client still running from it");
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => eprintln!("Removed old build {name}"),
            Err(e) => eprintln!("Could not delete old version folder {name}: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const MD5_A: &str = "900150983cd24fb0d6963f7d28e17f72"; // md5("abc")

    fn temp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("muttstrap-install-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn manifest_parses_crlf_and_skips_what_it_cannot_use() {
        let text = format!(
            "v0\r\nRobloxApp.zip\r\n{MD5_A}\r\n100\r\n200\r\n\
             RobloxPlayerLauncher.exe\r\n{MD5_A}\r\n1\r\n1\r\n\
             content-fonts.zip\r\n{MD5_A}\r\nbig\r\n1\r\n\
             content-newthing.zip\r\n{MD5_A}\r\n3\r\n4\r\n\
             ../evil.zip\r\n{MD5_A}\r\n1\r\n1\r\n\
             ssl.zip\r\nnot-an-md5\r\n1\r\n1\r\n"
        );
        let got = parse_manifest(&text).unwrap();
        let names: Vec<_> = got.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["RobloxApp.zip", "content-newthing.zip"]);
        assert_eq!(got[0], Package { name: "RobloxApp.zip".into(), md5: MD5_A.into(), packed: 100, unpacked: 200, folder: String::new() });
        assert_eq!(got[1].folder, r"content\newthing");
    }

    #[test]
    fn manifest_rejects_bad_header_and_missing_robloxapp() {
        assert!(parse_manifest(&format!("v1\nRobloxApp.zip\n{MD5_A}\n1\n1\n")).unwrap_err().contains("version"));
        assert!(parse_manifest("").is_err());
        let err = parse_manifest(&format!("v0\nssl.zip\n{MD5_A}\n1\n1\n")).unwrap_err();
        assert!(err.contains("RobloxApp.zip"), "{err}");
        // a last record without a trailing newline is still read
        assert_eq!(parse_manifest(&format!("v0\nRobloxApp.zip\n{MD5_A}\n1\n1")).unwrap().len(), 1);
    }

    #[test]
    fn package_folders() {
        assert_eq!(package_folder("RobloxApp.zip").as_deref(), Some(""));
        assert_eq!(package_folder("CONTENT-TEXTURES2.ZIP").as_deref(), Some(r"content\textures"));
        assert_eq!(package_folder("content-textures3.zip").as_deref(), Some(r"PlatformContent\pc\textures"));
        assert_eq!(package_folder("extracontent-places.zip").as_deref(), Some(r"ExtraContent\places"));
        assert_eq!(package_folder("extracontent-new.zip").as_deref(), Some(r"ExtraContent\new"));
        assert_eq!(package_folder("other.zip").as_deref(), Some(""));
        assert_eq!(package_folder("RobloxPlayerLauncher.exe"), None);
        assert_eq!(package_folder("content-..\\x.zip"), None);
        assert_eq!(package_folder("content-a/b.zip"), None);
    }

    #[test]
    fn md5_compare_ignores_case_and_missing_files() {
        let dir = temp("md5");
        let f = dir.join("file");
        fs::write(&f, b"abc").unwrap();
        assert!(md5_matches(&f, MD5_A));
        assert!(md5_matches(&f, &MD5_A.to_ascii_uppercase()));
        assert!(!md5_matches(&f, "00000000000000000000000000000000"));
        assert!(!md5_matches(&dir.join("missing"), MD5_A));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn entry_paths_cannot_escape() {
        assert_eq!(entry_path(r"content\fonts\a.ttf").unwrap(), Some(PathBuf::from("content/fonts/a.ttf")));
        assert_eq!(entry_path("/lead/slash.txt").unwrap(), Some(PathBuf::from("lead/slash.txt")));
        assert_eq!(entry_path("//").unwrap(), None);
        // a UNC name loses its leading slashes like any other entry, so it stays inside dest
        assert_eq!(entry_path(r"\\server\x").unwrap(), Some(PathBuf::from("server/x")));
        for bad in ["../x", r"..\x", r"a\..\..\x", "C:/Windows/x", "C:x"] {
            assert!(entry_path(bad).is_err(), "{bad} must be refused");
        }
    }

    #[test]
    fn extract_writes_files_and_refuses_traversal() {
        let dir = temp("zip");
        let make = |name: &str, entries: &[&str]| {
            let path = dir.join(name);
            let mut w = zip::ZipWriter::new(fs::File::create(&path).unwrap());
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            w.add_directory("sub/", opts).unwrap();
            for e in entries {
                w.start_file(*e, opts).unwrap();
                w.write_all(b"data").unwrap();
            }
            w.finish().unwrap();
            path
        };
        let dest = dir.join("out");
        extract(&make("good.zip", &[r"sub\a.txt", "b.txt"]), &dest).unwrap();
        assert_eq!(fs::read(dest.join("sub").join("a.txt")).unwrap(), b"data");
        assert!(dest.join("b.txt").is_file());

        let err = extract(&make("bad.zip", &["../escaped.txt"]), &dest).unwrap_err();
        assert!(err.contains("traversal"), "{err}");
        assert!(!dir.join("escaped.txt").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn latest_version_cycles_urls_and_validates() {
        let asked = RefCell::new(vec![]);
        let fails_then_answers = |url: &str| {
            asked.borrow_mut().push(url.to_owned());
            match asked.borrow().len() {
                1 => None,
                2 => Some("not json".into()),
                3 => Some(r#"{"clientVersionUpload":"version-../../x"}"#.into()),
                _ => Some(r#"{"version":"0.1","clientVersionUpload":"version-1a2b3c4d"}"#.into()),
            }
        };
        assert_eq!(latest_version_with(&fails_then_answers, Duration::ZERO).as_deref(), Some("version-1a2b3c4d"));
        let urls = version_urls_for_channel("LIVE");
        assert_eq!(*asked.borrow(), [urls[0].clone(), urls[1].clone(), urls[2].clone(), urls[0].clone()]);

        let count = RefCell::new(0);
        let never = |_: &str| {
            *count.borrow_mut() += 1;
            None
        };
        assert_eq!(latest_version_with(&never, Duration::ZERO), None);
        assert_eq!(*count.borrow(), VERSION_ATTEMPTS);
    }

    #[test]
    fn inspect_deployment_handles_404_503_fallback_and_invalid_names() {
        // Invalid version names are rejected immediately without network requests
        let called = RefCell::new(false);
        let must_not_call = |_: &str| {
            *called.borrow_mut() = true;
            HttpText::NetworkError
        };
        for bad in ["version-../x", "version-short", "not-version-12345678", "", "version-12345678/evil"] {
            let d = inspect_deployment_with("https://setup.rbxcdn.com", bad, &must_not_call);
            assert!(!d.exists && !d.network_error, "rejected {bad}");
        }
        assert!(!*called.borrow(), "invalid GUIDs must never trigger HTTP requests");

        // 404 on both /channel/common/ and root -> exists=false, network_error=false
        let urls_404 = RefCell::new(vec![]);
        let d404 = inspect_deployment_with("https://setup.rbxcdn.com", "version-1a2b3c4d5e6f7a8b", &|url| {
            urls_404.borrow_mut().push(url.to_owned());
            HttpText::NotFound
        });
        assert!(!d404.exists);
        assert!(!d404.network_error);
        assert_eq!(
            *urls_404.borrow(),
            [
                "https://setup.rbxcdn.com/channel/common/version-1a2b3c4d5e6f7a8b-rbxPkgManifest.txt",
                "https://setup.rbxcdn.com/version-1a2b3c4d5e6f7a8b-rbxPkgManifest.txt",
            ]
        );

        // 503 / transport error -> exists=false, network_error=true
        let d503 = inspect_deployment_with("https://setup.rbxcdn.com", "version-1a2b3c4d5e6f7a8b", &|_| {
            HttpText::NetworkError
        });
        assert!(!d503.exists);
        assert!(d503.network_error);

        // Fallback from /channel/common/ (404) to root CDN URL (200) parses manifest & Last-Modified
        let manifest = format!(
            "v0\r\nRobloxApp.zip\r\n{MD5_A}\r\n1500\r\n3000\r\ncontent-fonts.zip\r\n{MD5_A}\r\n500\r\n900\r\n"
        );
        let asked_fb = RefCell::new(vec![]);
        let dfb = inspect_deployment_with("https://setup.rbxcdn.com", "version-abcdef1234567890", &|url| {
            asked_fb.borrow_mut().push(url.to_owned());
            if url.contains("/channel/common/") {
                HttpText::NotFound
            } else {
                HttpText::Ok {
                    body: manifest.clone(),
                    last_modified: Some("Wed, 01 Jan 2025 12:00:00 GMT".into()),
                }
            }
        });
        assert!(dfb.exists);
        assert!(!dfb.network_error);
        assert_eq!(dfb.package_count, 2);
        assert_eq!(dfb.total_compressed_bytes, 2000);
        assert_eq!(dfb.last_modified.as_deref(), Some("Wed, 01 Jan 2025 12:00:00 GMT"));
        assert_eq!(asked_fb.borrow().len(), 2);
    }

    #[test]
    fn plan_for_profile_pinned_skips_latest_version_and_parks_previous() {
        let root = temp("plan-profile");
        let versions = root.join("version");
        let parked = root.join("ParkedVersions");
        let mut state = version_profiles::ProfilesState {
            active_profile_id: "live-builtin".into(),
            active_install_profile_id: "live-builtin".into(),
            active_install_version_guid: "version-11111111".into(),
            profiles: vec![
                version_profiles::VersionProfile {
                    id: "live-builtin".into(),
                    name: "Latest (LIVE)".into(),
                    pinned_version_guid: None,
                    installed_version_guid: Some("version-11111111".into()),
                    channel: "LIVE".into(),
                },
                version_profiles::VersionProfile {
                    id: "pinned-old".into(),
                    name: "Pinned Old".into(),
                    pinned_version_guid: Some("version-22222222".into()),
                    installed_version_guid: Some("version-22222222".into()),
                    channel: "LIVE".into(),
                },
            ],
        };
        let live_dir = versions.join("version-11111111");
        fs::create_dir_all(&live_dir).unwrap();
        let pin_parked = parked.join("profile-pinned-old");
        fs::create_dir_all(&pin_parked).unwrap();
        for f in [roblox::PLAYER_EXE, roblox::PLAYER_DLL, APP_SETTINGS] {
            fs::write(pin_parked.join(f), b"pinned").unwrap();
        }

        let latest_called = RefCell::new(false);
        let p = plan_for_profile_with(&versions, &parked, &mut state, Some("pinned-old"), true, |_| {
            *latest_called.borrow_mut() = true;
            Some("version-99999999".into())
        })
        .unwrap();
        assert!(!*latest_called.borrow(), "pinned profile must skip latest_version()");
        assert_eq!(p.version, "version-22222222");
        assert_eq!(p.dir, versions.join("version-22222222"));
        assert!(!p.needs_install);
        assert_eq!(state.active_profile_id, "live-builtin", "override must not mutate global activeProfileId");
        assert!(parked.join("profile-live-builtin").is_dir());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cleanup_skips_running_build_and_never_touches_parked_versions() {
        let root = temp("cleanup-running");
        let versions = root.join("version");
        let parked = root.join("ParkedVersions");
        fs::create_dir_all(versions.join("version-running")).unwrap();
        fs::create_dir_all(versions.join("version-dead")).unwrap();
        fs::create_dir_all(versions.join("version-keep")).unwrap();
        fs::create_dir_all(parked.join("version-in-parked")).unwrap();

        let running = vec![versions.join("version-running").join(roblox::PLAYER_EXE)];
        cleanup_old_with_running(&versions, "version-keep", &running);
        assert!(versions.join("version-running").is_dir(), "running build must be preserved");
        assert!(versions.join("version-keep").is_dir());
        assert!(!versions.join("version-dead").exists(), "unused old build removed");

        // Cleanup called on ParkedVersions root must be a complete no-op
        cleanup_old_with_running(&parked, "version-keep", &[]);
        assert!(parked.join("version-in-parked").is_dir(), "ParkedVersions must never be touched");

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn plan_prefers_latest_then_local_build() {
        let root = temp("plan");
        assert!(plan(&root, None).is_err(), "no API and nothing installed");

        let local = root.join("version-local");
        fs::create_dir_all(&local).unwrap();
        for f in [roblox::PLAYER_EXE, roblox::PLAYER_DLL, APP_SETTINGS] {
            fs::write(local.join(f), b"x").unwrap();
        }
        let offline = plan(&root, None).unwrap();
        assert_eq!(
            offline,
            Plan {
                version: "version-local".into(),
                channel: "LIVE".into(),
                dir: local.clone(),
                needs_install: false
            }
        );

        assert_eq!(normalize_channel("zlive"), "zlive");
        assert_eq!(normalize_channel("production"), "LIVE");
        assert_eq!(normalize_channel("../evil"), "LIVE");
        assert_eq!(
            channel_prefixes("https://setup.rbxcdn.com", "zcanary"),
            vec![
                "https://setup.rbxcdn.com/channel/zcanary",
                "https://setup.rbxcdn.com/channel/common",
                "https://setup.rbxcdn.com",
            ]
        );

        let online = plan(&root, Some("version-new".into())).unwrap();
        assert_eq!(online.dir, root.join("version-new"));
        assert!(online.needs_install);
        assert!(!plan(&root, Some("version-local".into())).unwrap().needs_install);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cleanup_and_prune_keep_only_current() {
        let root = temp("cleanup");
        for d in ["version-old", "version-KEEP", "other"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        cleanup_old(&root, "version-keep");
        assert!(!root.join("version-old").exists());
        assert!(root.join("version-KEEP").exists() && root.join("other").exists());

        let dl = root.join("Downloads");
        fs::create_dir_all(&dl).unwrap();
        for f in [MD5_A, "stale", &format!("{MD5_A}.part")] {
            fs::write(dl.join(f), b"x").unwrap();
        }
        let keep = Package { name: "RobloxApp.zip".into(), md5: MD5_A.to_ascii_uppercase(), packed: 1, unpacked: 1, folder: String::new() };
        prune_downloads(&dl, &[keep]);
        let left: Vec<_> = fs::read_dir(&dl).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, [std::ffi::OsString::from(MD5_A)]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn disk_check_fails_when_too_small() {
        let pkg = |size| Package { name: "RobloxApp.zip".into(), md5: MD5_A.into(), packed: size, unpacked: size, folder: String::new() };
        let dir = std::env::temp_dir().join("muttstrap-not-created").join("version-x");
        assert!(check_disk(&dir, &[pkg(1)]).is_ok());
        assert!(check_disk(&dir, &[pkg(u64::MAX / 4)]).unwrap_err().contains("Not enough disk space"));
    }

    /// Only GETs the small client-version JSON. Run with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn live_latest_version() {
        let v = latest_version().expect("Roblox API reachable");
        assert!(is_valid_version_guid(&v), "{v}");
    }
}
