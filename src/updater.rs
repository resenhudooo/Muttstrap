//! Cryptographically verified SHA-256 + Ed25519 self-updater (`--update <pid>`).
//!
//! Security invariants:
//! - Refuses any release missing `.exe`, `.exe.sha256`, or `.exe.sig` assets (or non-HTTPS URLs).
//! - Streams download to `.part` inside an inner block, `sync_all()`s and drops the handle before
//!   verification/rename/spawn (prevents Win32 `ERROR_SHARING_VIOLATION` / error 32).
//! - Verifies `total_read == Content-Length`, full-file SHA-256, and strict Ed25519 signature over
//!   `muttstrap-update-v1:{tag_name}:{sha256_lower_hex}` before touching the installed executable.
//! - On ANY mismatch or missing signature, immediately deletes `.part` and records failure streak.
use crate::settings::Settings;
use crate::{first_run, log, win, AppWindow, SettingsBridge, UpdateState};
use base64::Engine;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use slint::ComponentHandle;
use std::cell::RefCell;
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const LOG_CAT: &str = "Updater";
const UPDATER_LOCK_MUTEX: &str = r"Local\Muttstrap_AutoUpdater";
const UPDATER_LOCK_EVENT: &str = r"Local\Muttstrap_AutoUpdaterEvent";
const WAIT_OLD_PID_MS: u32 = 30_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const USER_AGENT: &str = concat!("Muttstrap/", env!("CARGO_PKG_VERSION"));
/// Release builds check quietly this long after startup (nothing downloads until "Update now").
// check right after the window is up, so the pill never sits on an unchecked state
const STARTUP_CHECK_DELAY: Duration = Duration::from_millis(300);
const RECHECK_EVERY: Duration = Duration::from_secs(30 * 60);
/// Backoff schedule for automatic fast retries on transient update-check errors: 15s -> 60s -> 5m.
pub const FAST_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(15),
    Duration::from_secs(60),
    Duration::from_secs(5 * 60),
];

/// GitHub releases endpoint checked for updates (overrideable at build time via `MUTTSTRAP_RELEASE_API_URL`).
pub const DEFAULT_RELEASE_API_URL: &str = match option_env!("MUTTSTRAP_RELEASE_API_URL") {
    Some(url) if !url.is_empty() => url,
    _ => "https://api.github.com/repos/4anti/Muttstrap/releases/latest",
};

/// Ed25519 verifying key for official release bundles (public half of the key CI signs with;
/// the private half never leaves the release machine / the `MUTTSTRAP_SIGNING_KEY` Actions secret).
/// Forks: override at build time via `MUTTSTRAP_ED25519_PUBKEY_HEX` (64 hex chars).
pub const UPDATE_VERIFY_KEY: [u8; 32] = [
    221, 248, 185, 145, 9, 8, 140, 169, 170, 247, 4, 225, 240, 39, 218, 204,
    9, 206, 163, 106, 144, 47, 143, 81, 179, 50, 189, 95, 67, 121, 198, 174,
];

/// The old nothing-up-my-sleeve dev point (unknown discrete log): a build carrying it skips updates.
const PLACEHOLDER_VERIFY_KEY: [u8; 32] = [
    37, 132, 200, 169, 26, 237, 250, 203, 171, 39, 204, 138, 166, 176, 98, 208,
    39, 30, 14, 215, 8, 233, 130, 211, 145, 242, 64, 175, 73, 59, 249, 53,
];

/// Decodes a 64-char hex Ed25519 verifying key.
pub fn parse_hex_pubkey(hex: &str) -> Option<[u8; 32]> {
    let trimmed = hex.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&trimmed[i * 2..i * 2 + 2], 16).ok()?;
    }
    VerifyingKey::from_bytes(&out).ok().filter(|vk| !vk.is_weak()).map(|_| out)
}

/// Active verifying key: uses `MUTTSTRAP_ED25519_PUBKEY_HEX` if provided at compile time, else `UPDATE_VERIFY_KEY`.
pub fn active_verify_key() -> [u8; 32] {
    option_env!("MUTTSTRAP_ED25519_PUBKEY_HEX")
        .and_then(parse_hex_pubkey)
        .unwrap_or(UPDATE_VERIFY_KEY)
}

/// True when `pubkey` is the unconfigured dev placeholder point (meaning signed auto-updates are skipped cleanly).
pub fn is_placeholder_verify_key(pubkey: &[u8; 32]) -> bool {
    *pubkey == PLACEHOLDER_VERIFY_KEY
}

/// Outcome of a staging attempt (checking is `CheckOutcome`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    AlreadyRunning,
    StagedAndSpawned,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReleasePayload {
    pub tag_name: String,
    /// Release notes (Markdown) shown in the update dialog.
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

/// A newer, fully signed release found on GitHub (not downloaded yet).
#[derive(Debug, Clone)]
pub struct AvailableUpdate {
    pub tag: String,
    pub notes: String,
    pub bundle: ReleaseBundleUrls,
}

/// Result of a read-only update check.
#[derive(Debug, Clone)]
pub enum CheckOutcome {
    Disabled,
    UnconfiguredKey,
    UpToDate,
    Available(AvailableUpdate),
}

/// Resolved HTTPS asset URLs for one signed release bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseBundleUrls {
    pub tag_name: String,
    pub exe_url: String,
    pub sha256_url: String,
    pub sig_url: String,
}

/// `https://api.github.com/repos/O/R/releases/latest` -> `https://github.com/O/R`.
pub fn web_repo_url(api_url: &str) -> Option<String> {
    let rest = api_url.strip_prefix("https://api.github.com/repos/")?;
    let mut parts = rest.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some(format!("https://github.com/{owner}/{repo}"))
}

/// Tag from a `.../releases/tag/<tag>` URL (where github.com's `/releases/latest` redirects).
pub fn tag_from_release_url(url: &str) -> Option<String> {
    let tag = url.split("/releases/tag/").nth(1)?.split(['?', '#', '/']).next()?.trim();
    (!tag.is_empty()).then(|| tag.to_owned())
}

/// Release payload for `tag` built from github.com's fixed download URLs, without the REST API.
/// Nothing here is trusted beyond the tag name: the exe is still checked against its SHA-256 and
/// Ed25519 signature before it is used.
pub fn release_from_tag(repo: &str, tag: &str) -> ReleasePayload {
    let asset = |name: &str| ReleaseAsset {
        name: name.to_owned(),
        browser_download_url: format!("{repo}/releases/download/{tag}/{name}"),
    };
    ReleasePayload {
        tag_name: tag.to_owned(),
        body: format!("Release notes: {repo}/releases/tag/{tag}"),
        assets: vec![asset("Muttstrap.exe"), asset("Muttstrap.exe.sha256"), asset("Muttstrap.exe.sig")],
    }
}

/// The REST API allows 60 unauthenticated requests per hour per IP (shared by everyone behind the
/// same router/CGNAT); past that it answers 403 and the pill showed "Can't check". The github.com
/// web pages are not under that limit, so the newest tag is read from the `/releases/latest`
/// redirect instead.
fn fetch_release_via_web(agent: &ureq::Agent, api_url: &str) -> Result<ReleasePayload, String> {
    let repo = web_repo_url(api_url).ok_or_else(|| "no github.com fallback for this release URL".to_owned())?;
    let resp = agent
        .get(&format!("{repo}/releases/latest"))
        .call()
        .map_err(|e| format_ureq_check_error(&e))?;
    let tag = tag_from_release_url(resp.get_url())
        .ok_or_else(|| format!("no release tag in {}", resp.get_url()))?;
    Ok(release_from_tag(&repo, &tag))
}

/// Canonical UTF-8 message signed by the release pipeline and verified with Ed25519 `verify_strict`.
pub fn canonical_sign_message(tag_name: &str, sha256_lower_hex: &str) -> String {
    format!("muttstrap-update-v1:{tag_name}:{sha256_lower_hex}")
}

/// Compares two semver tags (optional leading `v`) and returns true when `remote` is newer than `current`.
pub fn is_newer_version(current: &str, remote: &str) -> bool {
    let parse = |s: &str| -> Option<(u64, u64, u64)> {
        let core = s.trim().trim_start_matches(['v', 'V']).split(['-', '+']).next()?;
        let mut parts = core.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next().unwrap_or("0").parse().ok()?;
        let patch = parts.next().unwrap_or("0").parse().ok()?;
        Some((major, minor, patch))
    };
    match (parse(current), parse(remote)) {
        (Some(c), Some(r)) => r > c,
        _ => false,
    }
}

/// Extracts `Muttstrap.exe` (never `MuttstrapSetup.exe`) plus its matching `.sha256` and `.sig`
/// assets from a GitHub release payload. Refuses immediately if either sidecar or HTTPS is missing.
pub fn select_release_assets(release: &ReleasePayload) -> Result<ReleaseBundleUrls, String> {
    let tag = release.tag_name.trim();
    if tag.is_empty() {
        return Err("Release payload missing tag_name.".into());
    }
    let is_exe = |name: &str| name.to_ascii_lowercase().ends_with(".exe");
    let exe = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("Muttstrap.exe"))
        .or_else(|| {
            release
                .assets
                .iter()
                .find(|a| is_exe(&a.name) && !a.name.to_ascii_lowercase().contains("setup"))
        })
        .ok_or_else(|| "Release missing Muttstrap.exe asset.".to_owned())?;

    let expected_sha = format!("{}.sha256", exe.name);
    let expected_sig = format!("{}.sig", exe.name);

    let sha256 = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(&expected_sha))
        .ok_or_else(|| "Refusing unsigned update: missing .exe.sha256 asset.".to_owned())?;

    let sig = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(&expected_sig))
        .ok_or_else(|| "Refusing unsigned update: missing .exe.sig asset.".to_owned())?;

    for (label, url) in [
        (".exe", &exe.browser_download_url),
        (".exe.sha256", &sha256.browser_download_url),
        (".exe.sig", &sig.browser_download_url),
    ] {
        if !url.trim().starts_with("https://") {
            return Err(format!("Refusing non-HTTPS update URL for {label}."));
        }
    }

    Ok(ReleaseBundleUrls {
        tag_name: tag.to_owned(),
        exe_url: exe.browser_download_url.trim().to_owned(),
        sha256_url: sha256.browser_download_url.trim().to_owned(),
        sig_url: sig.browser_download_url.trim().to_owned(),
    })
}

/// Parses a `.exe.sha256` text file (`<64-hex>` or `<64-hex>  filename`) into lowercase 64-hex.
pub fn parse_sha256_text(text: &str) -> Result<String, String> {
    let token = text
        .trim()
        .trim_start_matches('\u{feff}')
        .split_whitespace()
        .next()
        .unwrap_or_default();
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid .sha256 checksum format.".into());
    }
    Ok(token.to_ascii_lowercase())
}

/// Parses a `.exe.sig` file encoded as either 128-character hex or standard/unpadded Base64.
pub fn parse_signature_bytes(text: &str) -> Result<[u8; 64], String> {
    let trimmed = text.trim().trim_start_matches('\u{feff}');
    if trimmed.len() == 128 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = [0u8; 64];
        for i in 0..64 {
            let byte = u8::from_str_radix(&trimmed[i * 2..i * 2 + 2], 16)
                .map_err(|_| "Invalid hex signature.".to_owned())?;
            out[i] = byte;
        }
        return Ok(out);
    }

    let decoded = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed))
        .map_err(|_| "Invalid base64/hex signature.".to_owned())?;

    let arr: [u8; 64] = decoded
        .try_into()
        .map_err(|_| "Ed25519 signature must decode to exactly 64 bytes.".to_owned())?;
    Ok(arr)
}

/// Computes lowercase SHA-256 hex digest of a file by streaming in 64 KiB chunks.
pub fn sha256_file_hex(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Verifies a downloaded `.part` file against `.exe.sha256` and an Ed25519 `.exe.sig` over
/// `muttstrap-update-v1:{tag_name}:{sha256_lower_hex}` using `verify_strict`.
///
/// On ANY missing asset, hash mismatch, or signature failure, immediately deletes `part_path`.
pub fn verify_release_bundle(
    part_path: &Path,
    tag_name: &str,
    expected_sha256_text: Option<&str>,
    sig_text: Option<&str>,
    pubkey: &[u8; 32],
) -> Result<String, String> {
    let result = (|| -> Result<String, String> {
        let sha_raw = expected_sha256_text.ok_or_else(|| "Missing .exe.sha256 asset.".to_owned())?;
        let sig_raw = sig_text.ok_or_else(|| "Missing .exe.sig asset.".to_owned())?;

        let expected_hex = parse_sha256_text(sha_raw)?;
        let sig_bytes = parse_signature_bytes(sig_raw)?;
        let actual_hex = sha256_file_hex(part_path).map_err(|e| format!("Failed hashing update binary: {e}"))?;

        if actual_hex != expected_hex {
            return Err("SHA-256 checksum mismatch for staged update binary.".into());
        }

        let verifying_key =
            VerifyingKey::from_bytes(pubkey).map_err(|_| "Invalid embedded Ed25519 verifying key.".to_owned())?;
        let signature = Signature::from_bytes(&sig_bytes);
        let msg = canonical_sign_message(tag_name, &actual_hex);

        verifying_key
            .verify_strict(msg.as_bytes(), &signature)
            .map_err(|_| "Ed25519 signature verification failed.".to_owned())?;

        Ok(actual_hex)
    })();

    if result.is_err() {
        let _ = fs::remove_file(part_path);
    }
    result
}

fn record_check_failure(store: &Settings) {
    let streak = store.get_i32("updateCheckFailureStreak", 0).saturating_add(1);
    store.set("updateCheckFailureStreak", Value::from(streak));
    let _ = store.save();
}

fn record_check_success(store: &Settings) {
    store.set("updateCheckFailureStreak", Value::from(0));
    store.set("lastSuccessfulUpdateCheckUtc", Value::from(win::reparse::utc_timestamp_iso8601()));
    let _ = store.save();
}

fn update_agent() -> ureq::Agent {
    crate::http::build_agent(DEFAULT_RELEASE_API_URL, USER_AGENT, CONNECT_TIMEOUT, READ_TIMEOUT)
}

/// Formats a `ureq::Error` from `check_release` into a detailed diagnostic string for the Console log.
pub fn format_ureq_check_error(err: &ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, resp) => {
            let status_text = resp.status_text().trim();
            let retry_after = resp
                .header("Retry-After")
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let rate_remaining = resp.header("X-RateLimit-Remaining").map(str::trim);
            let is_rate_limited = *code == 429 || (*code == 403 && rate_remaining == Some("0"));
            let mut out = if is_rate_limited {
                format!("GitHub API rate limit (HTTP {code} {status_text})")
            } else if status_text.is_empty() {
                format!("HTTP {code}")
            } else {
                format!("HTTP {code} {status_text}")
            };
            if let Some(ra) = retry_after {
                out.push_str(&format!("; retry-after={ra}"));
            }
            out
        }
        ureq::Error::Transport(t) => format!("Network/TLS error ({:?}): {t}", t.kind()),
    }
}

/// Produces a concise, human-readable failure reason for `UpdateState.error-detail` on the pill tooltip.
pub fn short_error_detail(err: &str) -> String {
    let lower = err.to_ascii_lowercase();
    if lower.contains("missing .exe.sha256") {
        return "Missing .exe.sha256 release asset".into();
    }
    if lower.contains("missing .exe.sig") {
        return "Missing .exe.sig release asset".into();
    }
    if lower.contains("missing muttstrap.exe") {
        return "Missing .exe release asset".into();
    }
    if lower.contains("non-https") {
        return "Non-HTTPS release asset URL".into();
    }
    if lower.contains("rate limit") || lower.contains("http 429") {
        return "GitHub API rate limit (HTTP 429/403)".into();
    }
    if let Some(pos) = err.find("HTTP ") {
        let slice = &err[pos..];
        let end = slice.find([';', '\n']).unwrap_or(slice.len()).min(36);
        return slice[..end].trim().to_owned();
    }
    if lower.contains("dns") {
        return "DNS lookup failed".into();
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return "Connection timed out".into();
    }
    if lower.contains("tls") || lower.contains("ssl") || lower.contains("certificate") || lower.contains("handshake") {
        return "TLS/certificate handshake failed".into();
    }
    if lower.contains("network") || lower.contains("connectionfailed") || lower.contains("connection") {
        return "Network/proxy connection error".into();
    }
    if lower.contains("parsing release metadata") || lower.contains("json") {
        return "Invalid GitHub JSON response".into();
    }
    let trimmed = err.trim();
    if trimmed.chars().count() <= 48 {
        trimmed.to_owned()
    } else {
        let prefix: String = trimmed.chars().take(45).collect();
        format!("{prefix}...")
    }
}

/// Returns `true` for errors worth retrying on the fast backoff schedule (`15s -> 60s -> 5m`).
pub fn is_transient_check_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    !(lower.contains("missing .exe.sha256")
        || lower.contains("missing .exe.sig")
        || lower.contains("missing muttstrap.exe")
        || lower.contains("non-https")
        || lower.contains("missing tag_name"))
}

/// Returns the backoff delay for `retry_attempt` (`0 => 15s`, `1 => 60s`, `2 => 5m`, `>= 3 => None`).
pub fn next_retry_delay(retry_attempt: u32, err: &str) -> Option<Duration> {
    if !is_transient_check_error(err) {
        return None;
    }
    FAST_RETRY_DELAYS.get(retry_attempt as usize).copied()
}

/// Read-only check against the GitHub releases API: is a newer, fully signed release published?
/// Never downloads the binary; `stage_release` does that once the user asks for it.
pub fn check_release(
    store: &Settings,
    api_url: &str,
    current_version: &str,
    pubkey: &[u8; 32],
) -> Result<CheckOutcome, String> {
    if !store.get_bool("checkForUpdates", true) {
        return Ok(CheckOutcome::Disabled);
    }
    if is_placeholder_verify_key(pubkey) {
        log::line(
            LOG_CAT,
            "Updater skipped: release Ed25519 signing key not configured (set MUTTSTRAP_ED25519_PUBKEY_HEX).",
        );
        return Ok(CheckOutcome::UnconfiguredKey);
    }
    let agent = update_agent();
    let response = match agent.get(api_url).set("Accept", "application/vnd.github+json").call() {
        // GitHub answers 404 when no release is published yet: nothing newer exists to install.
        Err(ureq::Error::Status(404, _)) => {
            record_check_success(store);
            log::line(LOG_CAT, &format!("No published release found at {api_url} (HTTP 404); treating build as current."));
            return Ok(CheckOutcome::UpToDate);
        }
        other => other,
    };
    let api_result = response.map_err(|e| format_ureq_check_error(&e)).and_then(|r| {
        r.into_json::<ReleasePayload>()
            .map_err(|e| format!("Failed parsing release metadata JSON: {e}"))
    });
    let release: ReleasePayload = match api_result {
        Ok(rel) => rel,
        Err(api_err) => match fetch_release_via_web(&agent, api_url) {
            Ok(rel) => {
                log::line(LOG_CAT, &format!("GitHub API unavailable ({api_err}); read the latest release from github.com instead."));
                rel
            }
            Err(web_err) => {
                let e = format!("{api_err}; github.com fallback: {web_err}");
                record_check_failure(store);
                log::line(LOG_CAT, &format!("Update check failed ({api_url}): {e}"));
                return Err(e);
            }
        },
    };

    if !is_newer_version(current_version, &release.tag_name) {
        record_check_success(store);
        return Ok(CheckOutcome::UpToDate);
    }
    // Refuse immediately if .exe, .exe.sha256, or .exe.sig is missing!
    let bundle = match select_release_assets(&release) {
        Ok(b) => b,
        Err(e) => {
            record_check_failure(store);
            log::line(LOG_CAT, &format!("Update check failed ({api_url}): {e}"));
            return Err(e);
        }
    };

    record_check_success(store);
    Ok(CheckOutcome::Available(AvailableUpdate {
        tag: release.tag_name.clone(),
        notes: release.body.trim().to_owned(),
        bundle,
    }))
}

/// Downloads `update`, verifies SHA-256 + Ed25519, stages it in `%TEMP%\Muttstrap-update`, then spawns
/// the staged copy with `--update <pid>`. The caller must exit promptly: the staged copy waits for this
/// process to end, swaps the installed exe and relaunches it.
pub fn stage_release(store: &Settings, update: &AvailableUpdate, pubkey: &[u8; 32]) -> Result<UpdateOutcome, String> {
    let Some(lock) = win::hold_named_lock(UPDATER_LOCK_MUTEX, UPDATER_LOCK_EVENT) else {
        return Ok(UpdateOutcome::AlreadyRunning);
    };
    if !lock.owned {
        return Ok(UpdateOutcome::AlreadyRunning);
    }

    let agent = update_agent();
    let bundle = &update.bundle;

    let sha_text = match agent
        .get(&bundle.sha256_url)
        .call()
        .map_err(|e| format!("Failed downloading .exe.sha256: {e}"))
        .and_then(|r| r.into_string().map_err(|e| format!("Failed reading .exe.sha256: {e}")))
    {
        Ok(t) => t,
        Err(e) => {
            record_check_failure(store);
            log::line(LOG_CAT, &e);
            return Err(e);
        }
    };
    let sig_text = match agent
        .get(&bundle.sig_url)
        .call()
        .map_err(|e| format!("Failed downloading .exe.sig: {e}"))
        .and_then(|r| r.into_string().map_err(|e| format!("Failed reading .exe.sig: {e}")))
    {
        Ok(t) => t,
        Err(e) => {
            record_check_failure(store);
            log::line(LOG_CAT, &e);
            return Err(e);
        }
    };

    let stage_dir = std::env::temp_dir().join("Muttstrap-update");
    if let Err(e) = fs::create_dir_all(&stage_dir) {
        record_check_failure(store);
        return Err(format!("Could not create update staging folder: {e}"));
    }
    let part = stage_dir.join("Muttstrap.exe.part");
    let staged_exe = stage_dir.join("Muttstrap.exe");

    // Stream `.exe` inside an inner scope so the File handle is `sync_all()`'d and dropped
    // before hashing, renaming, or spawning (prevents Win32 ERROR_SHARING_VIOLATION).
    let download_res: Result<(), String> = (|| {
        let resp = agent
            .get(&bundle.exe_url)
            .call()
            .map_err(|e| format!("Failed downloading update binary: {e}"))?;
        let content_length: u64 = resp
            .header("Content-Length")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&len| len > 0)
            .ok_or_else(|| "Update server response missing valid Content-Length header.".to_owned())?;

        let mut reader = resp.into_reader();
        let mut file = fs::File::create(&part).map_err(|e| format!("Could not create staged .part file: {e}"))?;
        let mut buf = [0u8; 64 * 1024];
        let mut total_read = 0u64;
        loop {
            let n = reader.read(&mut buf).map_err(|e| format!("Update stream read failed: {e}"))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n]).map_err(|e| format!("Update stream write failed: {e}"))?;
            total_read += n as u64;
        }
        file.sync_all().map_err(|e| format!("Could not flush staged update binary: {e}"))?;
        if total_read != content_length {
            return Err(format!("Truncated update download: read {total_read} of {content_length} bytes."));
        }
        Ok(())
    })();

    if let Err(e) = download_res {
        let _ = fs::remove_file(&part);
        record_check_failure(store);
        log::line(LOG_CAT, &e);
        return Err(e);
    }

    if let Err(e) = verify_release_bundle(&part, &bundle.tag_name, Some(&sha_text), Some(&sig_text), pubkey) {
        record_check_failure(store);
        log::line(LOG_CAT, &format!("Update verification failed: {e}"));
        return Err(e);
    }

    if let Err(e) = fs::rename(&part, &staged_exe) {
        let _ = fs::remove_file(&part);
        record_check_failure(store);
        return Err(format!("Could not finalize staged update binary: {e}"));
    }

    record_check_success(store);

    let pid = std::process::id().to_string();
    Command::new(&staged_exe)
        .args(["--update", &pid])
        .spawn()
        .map_err(|e| format!("Could not launch staged updater: {e}"))?;

    log::line(LOG_CAT, &format!("Verified and launched staged update {}.", bundle.tag_name));
    Ok(UpdateOutcome::StagedAndSpawned)
}

#[derive(Default)]
struct RetryState {
    attempt: AtomicU32,
    generation: AtomicU64,
}

type SharedRetry = Arc<RetryState>;

thread_local! {
    static RETRY_TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
}

/// Wires the title-bar update pill, the update dialog and Settings > "Check for Updates".
/// Release builds check once shortly after startup; nothing downloads until the user clicks "Update now".
pub fn wire(app: &AppWindow, store: &Arc<Settings>) {
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));
    let sb = app.global::<SettingsBridge>();
    sb.set_app_version(version.clone().into());
    sb.set_update_status(if is_placeholder_verify_key(&active_verify_key()) {
        "Dev build - release signing key not configured".into()
    } else {
        "Signed auto-updater ready".into()
    });
    sb.set_update_busy(false);
    let us = app.global::<UpdateState>();
    us.set_current_version(version.into());
    us.set_error_detail("".into());

    let pending: PendingUpdate = Arc::default();
    let retry: SharedRetry = Arc::default();
    {
        let (weak, store, pending, retry) = (app.as_weak(), store.clone(), pending.clone(), retry.clone());
        app.global::<UpdateState>()
            .on_check(move || start_check(&weak, &store, &pending, &retry, true));
    }
    {
        let (weak, store, pending, retry) = (app.as_weak(), store.clone(), pending.clone(), retry.clone());
        sb.on_check_for_updates(move || start_check(&weak, &store, &pending, &retry, true));
    }
    {
        let (weak, store, pending) = (app.as_weak(), store.clone(), pending.clone());
        app.global::<UpdateState>().on_install(move || start_install(&weak, &store, &pending));
    }
    // snapshots and tests never phone home; every real run checks shortly after start, then every 30 min
    if !cfg!(test) && std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none() {
        let (weak, store_c, pending_c, retry_c) = (app.as_weak(), store.clone(), pending.clone(), retry.clone());
        slint::Timer::single_shot(STARTUP_CHECK_DELAY, move || {
            start_check(&weak, &store_c, &pending_c, &retry_c, false);
        });
        let (weak, store_c, pending_c, retry_c) = (app.as_weak(), store.clone(), pending.clone(), retry);
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::Repeated, RECHECK_EVERY, move || {
            if weak.upgrade().is_some_and(|a| {
                let st = a.global::<UpdateState>().get_status();
                st != "available" && st != "checking" && st != "downloading"
            }) {
                start_check(&weak, &store_c, &pending_c, &retry_c, false);
            }
        });
        // the timer lives as long as the app
        std::mem::forget(timer);
    }
}

type PendingUpdate = Arc<Mutex<Option<AvailableUpdate>>>;

/// Runs `check_release` off the UI thread and reflects the result in the title-bar pill / Settings.
/// `manual` (a click) opens the dialog when an update exists; the quiet startup check shows a toast instead.
fn start_check(
    weak: &slint::Weak<AppWindow>,
    store: &Arc<Settings>,
    pending: &PendingUpdate,
    retry: &SharedRetry,
    manual: bool,
) {
    let Some(app) = weak.upgrade() else { return };
    let us = app.global::<UpdateState>();
    if us.get_status() == "checking" || us.get_status() == "downloading" {
        return;
    }
    RETRY_TIMER.with(|slot| *slot.borrow_mut() = None);
    let check_gen = retry.generation.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    if manual {
        retry.attempt.store(0, Ordering::SeqCst);
    }
    us.set_status("checking".into());
    us.set_error_detail("".into());
    app.global::<SettingsBridge>().set_update_busy(true);
    let (weak, store, pending, retry) = (weak.clone(), store.clone(), pending.clone(), retry.clone());
    thread::spawn(move || {
        let res = check_release(&store, DEFAULT_RELEASE_API_URL, env!("CARGO_PKG_VERSION"), &active_verify_key());
        let (status, note, detail, err_raw, latest, notes) = match res {
            Ok(CheckOutcome::Available(u)) => {
                if !manual {
                    crate::tray::notify(
                        "Muttstrap update available",
                        &format!("Version {} is ready. Open Muttstrap and click the update button.", u.tag),
                    );
                }
                let shown = (
                    "available",
                    format!("Update available: {}", u.tag),
                    String::new(),
                    None,
                    u.tag.clone(),
                    u.notes.clone(),
                );
                *pending.lock().unwrap_or_else(|p| p.into_inner()) = Some(u);
                shown
            }
            Ok(CheckOutcome::UpToDate) => (
                "current",
                format!("Up to date (v{})", env!("CARGO_PKG_VERSION")),
                String::new(),
                None,
                String::new(),
                String::new(),
            ),
            Ok(CheckOutcome::Disabled) => (
                "off",
                "Auto-updates are disabled in settings.json".into(),
                String::new(),
                None,
                String::new(),
                String::new(),
            ),
            Ok(CheckOutcome::UnconfiguredKey) => (
                "off",
                "Update check skipped: release signing key not configured".into(),
                String::new(),
                None,
                String::new(),
                String::new(),
            ),
            Err(e) => {
                let detail = short_error_detail(&e);
                (
                    "error",
                    format!("Update check failed: {e}"),
                    detail,
                    Some(e),
                    String::new(),
                    String::new(),
                )
            }
        };
        let weak_cb = weak.clone();
        let _ = weak.upgrade_in_event_loop(move |app| {
            let us = app.global::<UpdateState>();
            us.set_status(status.into());
            us.set_error_detail(detail.into());
            if status == "available" {
                us.set_latest_version(latest.into());
                us.set_notes(notes.into());
                us.set_message(Default::default());
                if manual {
                    us.set_dialog_open(true);
                }
            }
            let sb = app.global::<SettingsBridge>();
            sb.set_update_busy(false);
            sb.set_update_status(note.into());

            if retry.generation.load(Ordering::SeqCst) != check_gen {
                return;
            }
            if let Some(err_msg) = err_raw {
                if !cfg!(test) && std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none() {
                    let attempt = retry.attempt.load(Ordering::SeqCst);
                    if let Some(delay) = next_retry_delay(attempt, &err_msg) {
                        let next_num = attempt + 1;
                        retry.attempt.store(next_num, Ordering::SeqCst);
                        log::line(
                            LOG_CAT,
                            &format!(
                                "Scheduling automatic update check retry {next_num}/{} in {}s.",
                                FAST_RETRY_DELAYS.len(),
                                delay.as_secs()
                            ),
                        );
                        let (weak_r, store_r, pending_r, retry_r) =
                            (weak_cb.clone(), store.clone(), pending.clone(), retry.clone());
                        let timer = slint::Timer::default();
                        timer.start(slint::TimerMode::SingleShot, delay, move || {
                            start_check(&weak_r, &store_r, &pending_r, &retry_r, false);
                        });
                        RETRY_TIMER.with(|slot| *slot.borrow_mut() = Some(timer));
                    }
                }
            } else {
                retry.attempt.store(0, Ordering::SeqCst);
            }
        });
    });
}

/// "Update now": stage the pending release off the UI thread, then quit so the staged copy can swap in.
fn start_install(weak: &slint::Weak<AppWindow>, store: &Arc<Settings>, pending: &PendingUpdate) {
    let Some(update) = pending.lock().unwrap_or_else(|p| p.into_inner()).clone() else {
        return;
    };
    let Some(app) = weak.upgrade() else { return };
    let us = app.global::<UpdateState>();
    us.set_status("downloading".into());
    us.set_message(Default::default());
    let (weak, store) = (weak.clone(), store.clone());
    thread::spawn(move || {
        let res = stage_release(&store, &update, &active_verify_key());
        let _ = weak.upgrade_in_event_loop(move |app| {
            let us = app.global::<UpdateState>();
            match res {
                // the staged copy waits for this process to exit, then replaces the exe and relaunches it
                Ok(UpdateOutcome::StagedAndSpawned) => {
                    let _ = slint::quit_event_loop();
                }
                Ok(UpdateOutcome::AlreadyRunning) => {
                    us.set_status("available".into());
                    us.set_message("Another update is already being installed.".into());
                }
                Err(e) => {
                    // stay "available" so the user can retry from the same dialog
                    us.set_status("available".into());
                    us.set_message(format!("Update failed: {e}").into());
                }
            }
        });
    });
}

/// Parses `--update <pid>` from argv.
pub fn parse_update_pid(args: &[String]) -> Option<u32> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg.trim().eq_ignore_ascii_case("--update") {
            let pid = iter.next().and_then(|s| s.trim().parse::<u32>().ok()).unwrap_or(0);
            return Some(pid);
        }
    }
    None
}

/// Handles `--update <pid>` on startup: applies the staged update over the installed exe and exits.
pub fn handle_update_arg(args: &[String]) -> Option<i32> {
    let old_pid = parse_update_pid(args)?;
    let Some(install_exe) = first_run::installed_exe_path() else {
        win::show_error("Muttstrap Update", "LOCALAPPDATA is not set; cannot apply update.");
        return Some(1);
    };
    match apply_staged_update(old_pid, &install_exe) {
        Ok(()) => Some(0),
        Err(e) => {
            log::line(LOG_CAT, &format!("Applying staged update failed: {e}"));
            win::show_error("Muttstrap Update", &format!("Update failed: {e}"));
            Some(1)
        }
    }
}

/// Applies the currently running staged update executable over `install_exe`:
/// 1. Waits up to 30 s for `old_pid` (terminating if stuck after 30 s).
/// 2. Copies `current_exe()` to `install_exe.with_extension("exe.tmp")`, `sync_all()`s and drops handle.
/// 3. Renames over `install_exe` with 5 × 300 ms retry for AV scan locks.
/// 4. Spawns `install_exe --no-installer`.
pub fn apply_staged_update(old_pid: u32, install_exe: &Path) -> Result<(), String> {
    let staged_exe = std::env::current_exe().map_err(|e| format!("Could not resolve staged exe path: {e}"))?;
    apply_staged_update_from(&staged_exe, old_pid, install_exe, true)
}

fn apply_staged_update_from(
    staged_exe: &Path,
    old_pid: u32,
    install_exe: &Path,
    spawn_relaunch: bool,
) -> Result<(), String> {
    let _ = win::reparse::wait_for_process_exit(old_pid, WAIT_OLD_PID_MS, true);

    if let Some(parent) = install_exe.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Could not create install directory: {e}"))?;
    }

    let tmp = install_exe.with_extension("exe.tmp");
    let copy_res: io::Result<()> = (|| {
        let mut src = fs::File::open(staged_exe)?;
        let mut dst = fs::File::create(&tmp)?;
        io::copy(&mut src, &mut dst)?;
        dst.sync_all()?;
        Ok(())
    })();
    if let Err(e) = copy_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Could not copy staged update binary: {e}"));
    }

    let mut renamed = false;
    let mut last_err = String::new();
    for attempt in 0..5 {
        match fs::rename(&tmp, install_exe) {
            Ok(()) => {
                renamed = true;
                break;
            }
            Err(e) => {
                last_err = e.to_string();
                if attempt < 4 {
                    thread::sleep(Duration::from_millis(300));
                }
            }
        }
    }
    if !renamed {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Could not replace installed binary after 5 retries: {last_err}"));
    }

    if spawn_relaunch {
        Command::new(install_exe)
            .arg("--no-installer")
            .spawn()
            .map_err(|e| format!("Updated binary installed, but relaunch failed: {e}"))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use std::path::PathBuf;

    // RFC 8032 § 7.1 Test Vector 1 private key seed (deterministic, unit tests only).
    const RFC8032_SEED: [u8; 32] = [
        0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4,
        0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
    ];

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "muttstrap-updater-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn github_com_fallback_builds_a_signed_bundle_from_the_latest_redirect() {
        let repo = web_repo_url(DEFAULT_RELEASE_API_URL).expect("api url maps to github.com");
        assert_eq!(repo, "https://github.com/4anti/Muttstrap");
        assert_eq!(web_repo_url("https://example.com/x"), None);
        assert_eq!(
            tag_from_release_url("https://github.com/4anti/Muttstrap/releases/tag/v2.0.0").as_deref(),
            Some("v2.0.0")
        );
        // No release yet: /releases/latest lands on /releases, not on a tag.
        assert_eq!(tag_from_release_url("https://github.com/4anti/Muttstrap/releases"), None);
        let bundle = select_release_assets(&release_from_tag(&repo, "v2.0.0")).expect("all three assets");
        assert_eq!(bundle.tag_name, "v2.0.0");
        assert_eq!(bundle.exe_url, "https://github.com/4anti/Muttstrap/releases/download/v2.0.0/Muttstrap.exe");
        assert!(bundle.sig_url.ends_with("/v2.0.0/Muttstrap.exe.sig"));
    }

    #[test]
    fn embedded_verify_key_is_valid_non_weak_ed25519_point() {
        let vk = VerifyingKey::from_bytes(&UPDATE_VERIFY_KEY).expect("valid compressed Edwards point");
        assert!(!vk.is_weak());
    }

    #[test]
    fn ed25519_and_sha256_verify_valid_and_reject_corrupt_or_unsigned_bundles() {
        let dir = temp_dir("verify");
        let signing_key = SigningKey::from_bytes(&RFC8032_SEED);
        let pubkey = signing_key.verifying_key().to_bytes();

        let payload = b"MZ-muttstrap-fake-signed-release-binary-v1.2.3";
        let tag = "v1.2.3";
        let part = dir.join("Muttstrap.exe.part");
        fs::write(&part, payload).unwrap();

        let expected_sha = sha256_file_hex(&part).unwrap();
        let msg = canonical_sign_message(tag, &expected_sha);
        let sig = signing_key.sign(msg.as_bytes());
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode(sig.to_bytes());
        let sig_hex: String = sig.to_bytes().iter().map(|b| format!("{b:02x}")).collect();
        let sha_file_text = format!("{expected_sha}  Muttstrap.exe\n");

        // 1. Valid Base64 signature + matching SHA-256 passes
        let verified = verify_release_bundle(&part, tag, Some(&sha_file_text), Some(&sig_b64), &pubkey).unwrap();
        assert_eq!(verified, expected_sha);
        assert!(part.exists(), "valid .part must stay for rename");

        // 2. Valid 128-hex signature + matching SHA-256 passes
        verify_release_bundle(&part, tag, Some(&expected_sha), Some(&sig_hex), &pubkey).unwrap();
        assert!(part.exists());

        // 3. 1-bit flipped binary fails AND deletes .part
        let mut flipped = payload.to_vec();
        flipped[10] ^= 0x01;
        fs::write(&part, &flipped).unwrap();
        let err = verify_release_bundle(&part, tag, Some(&sha_file_text), Some(&sig_b64), &pubkey).unwrap_err();
        assert!(err.contains("SHA-256"), "{err}");
        assert!(!part.exists(), "1-bit flipped .part must be deleted");

        // 4. Wrong tag fails AND deletes .part
        fs::write(&part, payload).unwrap();
        let err = verify_release_bundle(&part, "v1.2.4", Some(&sha_file_text), Some(&sig_b64), &pubkey).unwrap_err();
        assert!(err.contains("Ed25519"), "{err}");
        assert!(!part.exists(), "wrong-tag .part must be deleted");

        // 5. Wrong SHA-256 fails AND deletes .part
        fs::write(&part, payload).unwrap();
        let wrong_sha = "0".repeat(64);
        let err = verify_release_bundle(&part, tag, Some(&wrong_sha), Some(&sig_b64), &pubkey).unwrap_err();
        assert!(err.contains("SHA-256"), "{err}");
        assert!(!part.exists(), "wrong-sha .part must be deleted");

        // 6. Missing .sig fails AND deletes .part
        fs::write(&part, payload).unwrap();
        let err = verify_release_bundle(&part, tag, Some(&sha_file_text), None, &pubkey).unwrap_err();
        assert!(err.contains(".sig"), "{err}");
        assert!(!part.exists(), "unsigned .part must be deleted");

        // 7. Missing .sha256 fails AND deletes .part
        fs::write(&part, payload).unwrap();
        let err = verify_release_bundle(&part, tag, None, Some(&sig_b64), &pubkey).unwrap_err();
        assert!(err.contains(".sha256"), "{err}");
        assert!(!part.exists(), "unchecksummed .part must be deleted");

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Signed by `.github/workflows/release.yml`'s Python signer with the real release key, so this
    /// proves the CI signer and the app's verifier agree (message format, hex signature, key).
    #[test]
    fn ci_signed_fixture_verifies_against_embedded_release_key() {
        let dir = temp_dir("interop");
        let exe = dir.join("Muttstrap.exe.part");
        fs::write(&exe, b"muttstrap release-key interop fixture\n").unwrap();
        let sha = "0edb7bd05904d9681fc07b71db03c463900a48826f96b0707076df8192bf38ec  Muttstrap.exe";
        let sig = "35713a3d75244fffcdf6ac912048c4ac62faa812eb8ec3bb3083af231aecf968\
                   bab6d746d195a258f37b6e4c1f52ff6e7698feaa8ca110858599d99da157080a";
        assert!(verify_release_bundle(&exe, "v9.9.9", Some(sha), Some(sig), &UPDATE_VERIFY_KEY).is_ok());
        fs::write(&exe, b"muttstrap release-key interop fixture\n").unwrap();
        // a different tag must not verify (signature binds the version)
        assert!(verify_release_bundle(&exe, "v9.9.8", Some(sha), Some(sig), &UPDATE_VERIFY_KEY).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn release_payload_reads_notes_and_live_key_is_not_placeholder() {
        let r: ReleasePayload =
            serde_json::from_str(r#"{"tag_name":"v0.2.0","body":"  Fixes  ","assets":[]}"#).unwrap();
        assert_eq!(r.body.trim(), "Fixes");
        let r: ReleasePayload = serde_json::from_str(r#"{"tag_name":"v0.2.0"}"#).unwrap();
        assert!(r.body.is_empty());
        assert!(!is_placeholder_verify_key(&UPDATE_VERIFY_KEY));
        assert!(is_placeholder_verify_key(&PLACEHOLDER_VERIFY_KEY));
    }

    #[test]
    fn release_asset_selection_refuses_missing_sha256_or_sig_or_http() {
        let asset = |name: &str, url: &str| ReleaseAsset { name: name.into(), browser_download_url: url.into() };
        let good_with_setup = ReleasePayload {
            tag_name: "v1.0.0".into(),
            body: String::new(),
            assets: vec![
                asset("MuttstrapSetup.exe", "https://example.com/MuttstrapSetup.exe"),
                asset("MuttstrapSetup.exe.sha256", "https://example.com/MuttstrapSetup.exe.sha256"),
                asset("MuttstrapSetup.exe.sig", "https://example.com/MuttstrapSetup.exe.sig"),
                asset("Muttstrap.exe", "https://example.com/Muttstrap.exe"),
                asset("Muttstrap.exe.sha256", "https://example.com/Muttstrap.exe.sha256"),
                asset("Muttstrap.exe.sig", "https://example.com/Muttstrap.exe.sig"),
            ],
        };
        let picked = select_release_assets(&good_with_setup).unwrap();
        assert_eq!(picked.tag_name, "v1.0.0");
        assert_eq!(picked.exe_url, "https://example.com/Muttstrap.exe");
        assert_eq!(picked.sha256_url, "https://example.com/Muttstrap.exe.sha256");
        assert_eq!(picked.sig_url, "https://example.com/Muttstrap.exe.sig");

        let no_sig = ReleasePayload {
            tag_name: "v1.0.0".into(),
            body: String::new(),
            assets: vec![
                asset("MuttstrapSetup.exe.sig", "https://example.com/MuttstrapSetup.exe.sig"),
                asset("Muttstrap.exe", "https://example.com/Muttstrap.exe"),
                asset("Muttstrap.exe.sha256", "https://example.com/Muttstrap.exe.sha256"),
            ],
        };
        assert!(select_release_assets(&no_sig).unwrap_err().contains(".sig"));

        let no_sha = ReleasePayload {
            tag_name: "v1.0.0".into(),
            body: String::new(),
            assets: vec![
                asset("Muttstrap.exe", "https://example.com/Muttstrap.exe"),
                asset("Muttstrap.exe.sig", "https://example.com/Muttstrap.exe.sig"),
            ],
        };
        assert!(select_release_assets(&no_sha).unwrap_err().contains(".sha256"));

        let http_only = ReleasePayload {
            tag_name: "v1.0.0".into(),
            body: String::new(),
            assets: vec![
                asset("Muttstrap.exe", "http://example.com/Muttstrap.exe"),
                asset("Muttstrap.exe.sha256", "https://example.com/Muttstrap.exe.sha256"),
                asset("Muttstrap.exe.sig", "https://example.com/Muttstrap.exe.sig"),
            ],
        };
        assert!(select_release_assets(&http_only).unwrap_err().contains("HTTPS"));
    }

    #[test]
    fn apply_staged_update_replaces_install_target_and_cleans_tmp() {
        let dir = temp_dir("apply");
        let staged = dir.join("staged.exe");
        let install_exe = dir.join("install").join("Muttstrap.exe");
        fs::create_dir_all(install_exe.parent().unwrap()).unwrap();
        fs::write(&install_exe, b"old-version").unwrap();
        fs::write(&staged, b"new-verified-version").unwrap();

        apply_staged_update_from(&staged, 0, &install_exe, false).unwrap();
        assert_eq!(fs::read(&install_exe).unwrap(), b"new-verified-version");
        assert!(!install_exe.with_extension("exe.tmp").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn version_comparison_and_failure_streak_tracking() {
        assert!(is_newer_version("0.1.0", "v0.2.0"));
        assert!(is_newer_version("v1.0.0", "1.0.1"));
        assert!(!is_newer_version("1.0.0", "v1.0.0"));
        assert!(!is_newer_version("1.2.0", "v1.1.9"));

        let dir = temp_dir("streak");
        let cfg = dir.join("settings.json");
        let store = Settings::open(cfg.clone());
        record_check_failure(&store);
        record_check_failure(&store);
        assert_eq!(store.get_i32("updateCheckFailureStreak", 0), 2);
        record_check_success(&store);
        assert_eq!(store.get_i32("updateCheckFailureStreak", 99), 0);
        assert!(!store.get_str("lastSuccessfulUpdateCheckUtc", "").is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn error_formatting_and_retry_backoff_15s_60s_5m() {
        let resp_429 = ureq::Response::new(429, "Too Many Requests", "{}").unwrap();
        let err_429 = ureq::Error::Status(429, resp_429);
        let msg_429 = format_ureq_check_error(&err_429);
        assert!(msg_429.contains("429"), "{msg_429}");
        assert!(short_error_detail(&msg_429).contains("429"));

        let resp_502 = ureq::Response::new(502, "Bad Gateway", "").unwrap();
        let msg_502 = format_ureq_check_error(&ureq::Error::Status(502, resp_502));
        assert!(msg_502.contains("HTTP 502"), "{msg_502}");
        assert_eq!(short_error_detail(&msg_502), "HTTP 502 Bad Gateway");

        assert_eq!(
            short_error_detail("Refusing unsigned update: missing .exe.sig asset."),
            "Missing .exe.sig release asset"
        );
        assert_eq!(
            short_error_detail("Network/TLS error (Dns): failed to lookup address"),
            "DNS lookup failed"
        );

        assert_eq!(next_retry_delay(0, &msg_502), Some(Duration::from_secs(15)));
        assert_eq!(next_retry_delay(1, &msg_502), Some(Duration::from_secs(60)));
        assert_eq!(next_retry_delay(2, &msg_502), Some(Duration::from_secs(300)));
        assert_eq!(next_retry_delay(3, &msg_502), None, "max 3 fast retries");
        assert_eq!(
            next_retry_delay(0, "Refusing unsigned update: missing .exe.sig asset."),
            None,
            "missing release asset is not retried on fast backoff"
        );
    }
}
