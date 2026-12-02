//! Roblox account vault (DPAPI-protected `accounts.json`), strict `*.roblox.com` HTTP cookie guard,
//! Cross-Device Login (`auth-token-service`), and `rbx-authentication-ticket` `-multiinstance` launcher.
//!
//! Security invariants:
//! - `.ROBLOSECURITY` cookies are NEVER sent outside `https://*.roblox.com`.
//! - Cookies, `rbx-authentication-ticket`, `privateKey`, and raw `roblox-player:` URIs are NEVER logged.
//! - Corrupt or foreign-PC `accounts.json` files are NEVER overwritten unless explicitly reset by the user.
use crate::links;
use crate::log::{self, LAUNCH};
use crate::settings::{self, Settings};
use crate::win::dpapi;
use crate::AppWindow;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// URL opened in the user's default browser to approve a Cross-Device Login code.
pub const CROSS_DEVICE_URL: &str = "https://www.roblox.com/crossdevicelogin/ConfirmCode";

const CREATE_LOGIN_URL: &str = "https://apis.roblox.com/auth-token-service/v1/login/create";
const STATUS_LOGIN_URL: &str = "https://apis.roblox.com/auth-token-service/v1/login/status";
const V2_LOGIN_URL: &str = "https://auth.roblox.com/v2/login";
const AUTH_TICKET_URL: &str = "https://auth.roblox.com/v1/authentication-ticket/";
const AUTHED_USER_URL: &str = "https://users.roblox.com/v1/users/authenticated";

static TRACKER_SEQ: AtomicU64 = AtomicU64::new(1);

// ---- DPAPI vault schema ----

#[derive(Serialize, Deserialize)]
struct OuterEnvelope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<u32>,
    data: String,
}

#[derive(Serialize, Deserialize, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StoredAccount {
    pub id: i64,
    pub name: String,
    pub display: String,
    pub cookie: String,
    #[serde(default)]
    pub version_profile_id: Option<String>,
    #[serde(default)]
    pub note: String,
}

impl fmt::Debug for StoredAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredAccount")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("display", &self.display)
            .field("cookie", &"<redacted>")
            .field("version_profile_id", &self.version_profile_id)
            .field("note", &self.note)
            .finish()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountVault {
    #[serde(default)]
    pub selected: Option<i64>,
    #[serde(default)]
    pub accounts: Vec<StoredAccount>,
}

/// Safe UI/public view of an account; intentionally omits the `.ROBLOSECURITY` cookie.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountSummary {
    pub id: i64,
    pub name: String,
    pub display: String,
    pub version_profile_id: Option<String>,
    pub note: String,
}

impl From<&StoredAccount> for AccountSummary {
    fn from(a: &StoredAccount) -> Self {
        Self {
            id: a.id,
            name: a.name.clone(),
            display: a.display.clone(),
            version_profile_id: a.version_profile_id.clone(),
            note: a.note.clone(),
        }
    }
}

/// DPAPI-backed store for `%APPDATA%\Muttstrap\accounts.json`.
pub struct AccountStore {
    path: PathBuf,
    vault: AccountVault,
    unreadable: bool,
    migrated_from_legacy: bool,
}

impl AccountStore {
    pub fn default_path() -> PathBuf {
        settings::app_dir().join("accounts.json")
    }

    /// Loads `accounts.json`.
    /// - Missing file -> empty vault (`unreadable = false`).
    /// - Legacy Masterstrap outer `{"data": "..."}` encrypted with `None` entropy -> decrypted on
    ///   fallback and immediately re-saved as v1 (`ACCOUNT_ENTROPY`).
    /// - Corrupt JSON or foreign-PC DPAPI failure -> empty vault in memory with `unreadable = true`;
    ///   disk file is left untouched and refused on save until explicitly reset.
    pub fn load(path: PathBuf) -> Self {
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Self {
                    path,
                    vault: AccountVault::default(),
                    unreadable: false,
                    migrated_from_legacy: false,
                };
            }
            Err(_) => {
                return Self {
                    path,
                    vault: AccountVault::default(),
                    unreadable: true,
                    migrated_from_legacy: false,
                };
            }
        };

        let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
        let Ok(env) = serde_json::from_slice::<OuterEnvelope>(body) else {
            return Self {
                path,
                vault: AccountVault::default(),
                unreadable: true,
                migrated_from_legacy: false,
            };
        };
        if env.data.trim().is_empty() {
            return Self {
                path,
                vault: AccountVault::default(),
                unreadable: true,
                migrated_from_legacy: false,
            };
        }

        let (plain, legacy) = match dpapi::unprotect(&env.data, Some(dpapi::ACCOUNT_ENTROPY)) {
            Ok(p) => (p, env.version != Some(1)),
            Err(_) => match dpapi::unprotect(&env.data, None) {
                Ok(p) => (p, true),
                Err(_) => {
                    return Self {
                        path,
                        vault: AccountVault::default(),
                        unreadable: true,
                        migrated_from_legacy: false,
                    };
                }
            },
        };

        let plain_body = plain.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&plain);
        let Ok(vault) = serde_json::from_slice::<AccountVault>(plain_body) else {
            return Self {
                path,
                vault: AccountVault::default(),
                unreadable: true,
                migrated_from_legacy: false,
            };
        };

        let mut store = Self {
            path,
            vault,
            unreadable: false,
            migrated_from_legacy: legacy,
        };
        if store.migrated_from_legacy && store.save().is_ok() {
            log::line(LAUNCH, "Migrated legacy accounts.json to DPAPI v1.");
        }
        store
    }

    pub fn is_unreadable(&self) -> bool {
        self.unreadable
    }

    #[cfg(test)]
    pub fn was_migrated(&self) -> bool {
        self.migrated_from_legacy
    }

    pub fn selected_id(&self) -> Option<i64> {
        self.current().map(|a| a.id)
    }

    /// Selected account, or the first saved account when `selected` is unset/missing.
    pub fn current(&self) -> Option<&StoredAccount> {
        if let Some(id) = self.vault.selected {
            if let Some(found) = self.vault.accounts.iter().find(|a| a.id == id) {
                return Some(found);
            }
        }
        self.vault.accounts.first()
    }

    pub fn all(&self) -> &[StoredAccount] {
        &self.vault.accounts
    }

    pub fn summaries(&self) -> Vec<AccountSummary> {
        self.vault.accounts.iter().map(AccountSummary::from).collect()
    }

    /// Saves the encrypted vault atomically. Refuses to overwrite a corrupt/unreadable file on disk.
    pub fn save(&mut self) -> Result<(), String> {
        if self.unreadable {
            return Err("accounts.json could not be decrypted and was left untouched. Reset it first to save.".into());
        }
        let inner = serde_json::to_vec(&self.vault).map_err(|e| format!("Failed to serialize accounts: {e}"))?;
        let protected = dpapi::protect(&inner, Some(dpapi::ACCOUNT_ENTROPY))?;
        let outer = OuterEnvelope { version: Some(1), data: protected };
        let outer_bytes = serde_json::to_vec_pretty(&outer).map_err(|e| format!("Failed to encode envelope: {e}"))?;
        settings::write_atomic(&self.path, &outer_bytes).map_err(|e| format!("Could not write accounts.json: {e}"))?;
        Ok(())
    }

    /// Explicit user action after warning: clears the unreadable guard and writes a fresh empty v1 vault.
    pub fn force_reset_and_save(&mut self) -> Result<(), String> {
        self.vault = AccountVault::default();
        self.unreadable = false;
        self.save()
    }

    /// Upserts an account by `id`, selects it, and saves.
    /// If `accounts.json` was unreadable on load, requires `allow_overwrite_unreadable == true`.
    pub fn upsert_account(&mut self, mut account: StoredAccount, allow_overwrite_unreadable: bool) -> Result<(), String> {
        if self.unreadable {
            if !allow_overwrite_unreadable {
                return Err("accounts.json is unreadable; confirm reset before overwriting.".into());
            }
            self.unreadable = false;
        }
        account.cookie = sanitize_cookie(&account.cookie)?;
        if let Some(existing) = self.vault.accounts.iter().find(|a| a.id == account.id) {
            if account.version_profile_id.is_none() {
                account.version_profile_id = existing.version_profile_id.clone();
            }
            if account.note.is_empty() {
                account.note = existing.note.clone();
            }
        }
        let id = account.id;
        self.vault.accounts.retain(|a| a.id != id);
        self.vault.accounts.push(account);
        self.vault.selected = Some(id);
        self.save()
    }

    pub fn select(&mut self, id: i64) -> Result<(), String> {
        if !self.vault.accounts.iter().any(|a| a.id == id) {
            return Err("Account not found".into());
        }
        self.vault.selected = Some(id);
        self.save()
    }

    pub fn remove(&mut self, id: i64) -> Result<(), String> {
        let before = self.vault.accounts.len();
        self.vault.accounts.retain(|a| a.id != id);
        if self.vault.accounts.len() == before {
            return Err("Account not found".into());
        }
        if self.vault.selected == Some(id) {
            self.vault.selected = self.vault.accounts.first().map(|a| a.id);
        }
        self.save()
    }

    pub fn set_version_profile(&mut self, id: i64, profile_id: Option<String>) -> Result<(), String> {
        let acct = self.vault.accounts.iter_mut().find(|a| a.id == id).ok_or("Account not found")?;
        acct.version_profile_id = profile_id.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        self.save()
    }
}

// ---- Strict `https://*.roblox.com` HTTP guard ----

/// Hard host allowlist: cookies may ONLY ever leave Muttstrap toward `https://roblox.com` or `https://*.roblox.com`.
pub fn is_allowed_cookie_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return false;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return false;
    }
    let host = authority.strip_suffix(":443").unwrap_or(authority);
    if host.is_empty() || host.contains(':') || host.starts_with('.') || host.contains("..") {
        return false;
    }
    host.eq_ignore_ascii_case("roblox.com")
        || (host.len() > 11 && host[host.len() - 11..].eq_ignore_ascii_case(".roblox.com"))
}

/// Validates and normalizes a `.ROBLOSECURITY` cookie value.
/// Refuses control characters (`\r`, `\n`, `\0`) and strips any leading `.ROBLOSECURITY=`.
pub fn sanitize_cookie(raw: &str) -> Result<String, String> {
    if raw.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
        return Err("Cookie contains invalid control characters".into());
    }
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("Cookie:")
        .map(str::trim)
        .unwrap_or(trimmed);
    let value = stripped
        .strip_prefix(".ROBLOSECURITY=")
        .unwrap_or(stripped)
        .trim();
    if value.is_empty() {
        return Err("Cookie is empty".into());
    }
    Ok(value.to_owned())
}

/// Dedicated `ureq::Agent` with `Roblox/WinInet` UA and 15s connect / 20s read timeouts.
/// Because `ureq`'s `cookies` feature is disabled in `Cargo.toml`, `Set-Cookie` rotation headers
/// are never cached across requests (preventing cross-account ticket bleed).
pub(crate) fn roblox_agent() -> ureq::Agent {
    crate::http::build_agent(
        "https://apis.roblox.com",
        "Roblox/WinInet",
        Duration::from_secs(15),
        Duration::from_secs(20),
    )
}

/// Authenticated GET restricted strictly to `https://*.roblox.com`.
pub(crate) fn get_authed_roblox(url: &str, cookie: &str) -> Result<ureq::Response, String> {
    if !is_allowed_cookie_url(url) {
        return Err("Refused to send Roblox cookie to disallowed URL".into());
    }
    let clean = sanitize_cookie(cookie)?;
    let agent = roblox_agent();
    agent
        .get(url)
        .set("Cookie", &format!(".ROBLOSECURITY={clean}"))
        .set("Origin", "https://www.roblox.com")
        .set("Referer", "https://www.roblox.com/")
        .call()
        .map_err(format_ureq_err)
}

/// Authenticated POST restricted strictly to `https://*.roblox.com` with single 403 `x-csrf-token` retry.
pub(crate) fn post_authed_roblox(url: &str, cookie: &str, body_json: &str) -> Result<ureq::Response, String> {
    if !is_allowed_cookie_url(url) {
        return Err("Refused to send Roblox cookie to disallowed URL".into());
    }
    let clean = sanitize_cookie(cookie)?;
    let agent = roblox_agent();
    let cookie_hdr = format!(".ROBLOSECURITY={clean}");

    let send = |csrf: Option<&str>| {
        let mut req = agent
            .post(url)
            .set("Cookie", &cookie_hdr)
            .set("Origin", "https://www.roblox.com")
            .set("Referer", "https://www.roblox.com/")
            .set("RBXAuthenticationNegotiation", "1")
            .set("Content-Type", "application/json");
        if let Some(tok) = csrf {
            req = req.set("X-CSRF-TOKEN", tok);
        }
        req.send_string(body_json).map_err(Box::new)
    };

    match send(None) {
        Ok(resp) => Ok(resp),
        Err(e) => match *e {
            ureq::Error::Status(403, resp) => {
                if let Some(csrf) = resp.header("x-csrf-token").filter(|t| !t.is_empty()) {
                    let csrf_owned = csrf.to_owned();
                    send(Some(&csrf_owned)).map_err(|err| format_ureq_err(*err))
                } else {
                    Err("Roblox rejected the request (HTTP 403)".into())
                }
            }
            other => Err(format_ureq_err(other)),
        },
    }
}

/// Why an authed POST with a kept CSRF token failed: Roblox's rate limit is told apart so callers can back off.
#[derive(Debug)]
pub(crate) enum PostError {
    /// HTTP 429, with Retry-After seconds when Roblox sent one.
    RateLimited(Option<u64>),
    /// HTTP 401, or 403 without a fresh CSRF token: the saved sign-in no longer works.
    Auth,
    Other(String),
}

/// Authed POST that keeps Roblox's CSRF token in `csrf` across calls (one token per search instead of a
/// fresh 403 round trip per request: half the requests, so Roblox throttles later). Returns the body.
pub(crate) fn post_authed_roblox_keep_csrf(url: &str, cookie: &str, body_json: &str, csrf: &mut Option<String>) -> Result<String, PostError> {
    if !is_allowed_cookie_url(url) {
        return Err(PostError::Other("Refused to send Roblox cookie to disallowed URL".into()));
    }
    let clean = sanitize_cookie(cookie).map_err(PostError::Other)?;
    let agent = roblox_agent();
    let cookie_hdr = format!(".ROBLOSECURITY={clean}");
    for _ in 0..2 {
        let mut req = agent
            .post(url)
            .set("Cookie", &cookie_hdr)
            .set("Origin", "https://www.roblox.com")
            .set("Referer", "https://www.roblox.com/")
            .set("RBXAuthenticationNegotiation", "1")
            .set("Content-Type", "application/json");
        if let Some(tok) = csrf.as_deref() {
            req = req.set("X-CSRF-TOKEN", tok);
        }
        match req.send_string(body_json) {
            Ok(resp) => return resp.into_string().map_err(|e| PostError::Other(format!("Could not read response: {e}"))),
            Err(ureq::Error::Status(403, resp)) => match resp.header("x-csrf-token").filter(|t| !t.is_empty()) {
                Some(tok) => *csrf = Some(tok.to_owned()),
                None => return Err(PostError::Auth),
            },
            Err(ureq::Error::Status(429, resp)) => {
                return Err(PostError::RateLimited(resp.header("retry-after").and_then(|v| v.trim().parse().ok())))
            }
            Err(ureq::Error::Status(401, _)) => return Err(PostError::Auth),
            Err(e) => return Err(PostError::Other(format_ureq_err(e))),
        }
    }
    Err(PostError::Other("Roblox kept asking for a new CSRF token".into()))
}

/// Unauthenticated POST to `https://*.roblox.com` with single 403 `x-csrf-token` retry (for Cross-Device Login).
pub(crate) fn post_roblox_csrf(url: &str, body_json: &str) -> Result<ureq::Response, String> {
    if !is_allowed_cookie_url(url) {
        return Err("Refused to post auth payload to disallowed URL".into());
    }
    let agent = roblox_agent();
    let send = |csrf: Option<&str>| {
        let mut req = agent
            .post(url)
            .set("Origin", "https://www.roblox.com")
            .set("Referer", "https://www.roblox.com/")
            .set("RBXAuthenticationNegotiation", "1")
            .set("Content-Type", "application/json");
        if let Some(tok) = csrf {
            req = req.set("X-CSRF-TOKEN", tok);
        }
        req.send_string(body_json).map_err(Box::new)
    };

    match send(None) {
        Ok(resp) => Ok(resp),
        Err(e) => match *e {
            ureq::Error::Status(403, resp) => {
                if let Some(csrf) = resp.header("x-csrf-token").filter(|t| !t.is_empty()) {
                    let csrf_owned = csrf.to_owned();
                    send(Some(&csrf_owned)).map_err(|err| format_ureq_err(*err))
                } else {
                    Err("Roblox refused the sign-in (HTTP 403). Try again.".into())
                }
            }
            other => Err(format_ureq_err(other)),
        },
    }
}

fn format_ureq_err(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, _) => format!("Roblox request failed (HTTP {code})"),
        ureq::Error::Transport(t) => format!("Network error: {}", t.kind()),
    }
}

// ---- Cross-Device Login ----

/// Active Cross-Device Login challenge; `private_key` is redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceLoginChallenge {
    pub code: String,
    pub private_key: String,
    pub expiration_time: String,
}

impl fmt::Debug for DeviceLoginChallenge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceLoginChallenge")
            .field("code", &self.code)
            .field("private_key", &"<redacted>")
            .field("expiration_time", &self.expiration_time)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceLoginPoll {
    Pending,
    Validated,
    Cancelled,
    Expired,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateLoginResp {
    #[serde(default)]
    code: String,
    #[serde(default)]
    private_key: String,
    #[serde(default)]
    expiration_time: String,
}

/// Starts a Roblox Cross-Device Login session. User's password never touches Muttstrap.
pub fn start_cross_device_login() -> Result<DeviceLoginChallenge, String> {
    let resp = post_roblox_csrf(CREATE_LOGIN_URL, "{}")?;
    let dto: CreateLoginResp = resp.into_json().map_err(|e| format!("Invalid login challenge response: {e}"))?;
    if dto.code.trim().is_empty() || dto.private_key.trim().is_empty() {
        return Err("Roblox returned an empty cross-device login code.".into());
    }
    Ok(DeviceLoginChallenge {
        code: dto.code,
        private_key: dto.private_key,
        expiration_time: dto.expiration_time,
    })
}

/// Maps Roblox's `login/status` payload into a typed state.
pub fn parse_cross_device_status(val: &Value) -> DeviceLoginPoll {
    if let Some(s) = val.get("status").and_then(Value::as_str) {
        if s.eq_ignore_ascii_case("Validated") || s.eq_ignore_ascii_case("Approved") {
            return DeviceLoginPoll::Validated;
        }
        if s.eq_ignore_ascii_case("Cancelled")
            || s.eq_ignore_ascii_case("Canceled")
            || s.eq_ignore_ascii_case("Rejected")
        {
            return DeviceLoginPoll::Cancelled;
        }
        if s.eq_ignore_ascii_case("Expired") {
            return DeviceLoginPoll::Expired;
        }
        return DeviceLoginPoll::Pending;
    }
    if let Some(n) = val.get("status").and_then(Value::as_i64) {
        return match n {
            2 => DeviceLoginPoll::Validated,
            3 => DeviceLoginPoll::Cancelled,
            4 => DeviceLoginPoll::Expired,
            _ => DeviceLoginPoll::Pending,
        };
    }
    DeviceLoginPoll::Pending
}

/// Polls Roblox's `auth-token-service/v1/login/status` for a pending cross-device login code.
pub fn poll_cross_device_login(code: &str, private_key: &str) -> Result<DeviceLoginPoll, String> {
    let body = json!({ "code": code, "privateKey": private_key }).to_string();
    match post_roblox_csrf(STATUS_LOGIN_URL, &body) {
        Ok(resp) => {
            let val: Value = resp.into_json().map_err(|e| format!("Invalid login status response: {e}"))?;
            Ok(parse_cross_device_status(&val))
        }
        Err(msg) if msg.contains("HTTP 404") || msg.contains("HTTP 410") => Ok(DeviceLoginPoll::Expired),
        Err(e) => Err(e),
    }
}

/// Extracts `.ROBLOSECURITY=<val>` from one or more HTTP `Set-Cookie` headers.
pub fn extract_roblosecurity_cookie(set_cookie_headers: &[&str]) -> Option<String> {
    for hdr in set_cookie_headers {
        let first_part = hdr.split(';').next().unwrap_or("").trim();
        if let Some(val) = first_part.strip_prefix(".ROBLOSECURITY=") {
            if let Ok(clean) = sanitize_cookie(val) {
                return Some(clean);
            }
        }
    }
    None
}

/// Validates a cookie against `GET https://users.roblox.com/v1/users/authenticated`.
pub fn validate_cookie(cookie: &str) -> Result<(i64, String, String), String> {
    let resp = get_authed_roblox(AUTHED_USER_URL, cookie)?;
    let val: Value = resp.into_json().map_err(|e| format!("Invalid authenticated user payload: {e}"))?;
    let id = val.get("id").and_then(Value::as_i64).filter(|&i| i > 0).ok_or("Missing user id")?;
    let name = val.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
    let display = val
        .get("displayName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&name)
        .to_owned();
    Ok((id, name, display))
}

/// Completes a validated Cross-Device Login via `POST https://auth.roblox.com/v2/login`,
/// extracts `.ROBLOSECURITY`, upserts into DPAPI `accounts.json`, and returns a safe summary.
pub fn complete_cross_device_login(code: &str, private_key: &str) -> Result<AccountSummary, String> {
    complete_cross_device_login_into(code, private_key, &AccountStore::default_path(), false)
}

pub fn complete_cross_device_login_into(
    code: &str,
    private_key: &str,
    store_path: &Path,
    allow_overwrite_unreadable: bool,
) -> Result<AccountSummary, String> {
    let body = json!({
        "ctype": "AuthToken",
        "cvalue": code,
        "password": private_key,
    })
    .to_string();
    let resp = post_roblox_csrf(V2_LOGIN_URL, &body)?;
    let set_cookies: Vec<String> = resp.all("set-cookie").into_iter().map(str::to_owned).collect();
    let refs: Vec<&str> = set_cookies.iter().map(String::as_str).collect();
    let cookie = extract_roblosecurity_cookie(&refs)
        .ok_or_else(|| "Roblox login succeeded but returned no session cookie.".to_owned())?;

    let body_json: Value = resp.into_json().unwrap_or(Value::Null);
    let user_obj = body_json.get("user");
    let parsed_user = user_obj.and_then(|u| {
        let id = u.get("id").and_then(Value::as_i64).filter(|&i| i > 0)?;
        let name = u.get("name").and_then(Value::as_str)?.to_owned();
        let display = u
            .get("displayName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&name)
            .to_owned();
        Some((id, name, display))
    });

    let (id, name, display) = match parsed_user {
        Some(u) => u,
        None => validate_cookie(&cookie)?,
    };

    let acct = StoredAccount {
        id,
        name: name.clone(),
        display: display.clone(),
        cookie,
        version_profile_id: None,
        note: String::new(),
    };
    let summary = AccountSummary::from(&acct);

    let mut store = AccountStore::load(store_path.to_path_buf());
    store.upsert_account(acct, allow_overwrite_unreadable)?;
    log::line(LAUNCH, &format!("Signed in account {} (@{}) via Cross-Device Login.", summary.display, summary.name));
    Ok(summary)
}

// ---- Auth ticket & launch URI builders ----

/// Mints a one-time `rbx-authentication-ticket` for `cookie` via `auth.roblox.com` (with 403 CSRF retry).
/// Never logs the cookie or ticket.
pub fn mint_auth_ticket(cookie: &str) -> Result<String, String> {
    let resp = post_authed_roblox(AUTH_TICKET_URL, cookie, "{}")?;
    resp.header("rbx-authentication-ticket")
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "Account is signed out. Add the account again.".to_owned())
}

/// Builds a `roblox-player:` Home/App launch URI (`launchmode:app`). Never log the returned URI.
pub fn build_home_uri(ticket: &str, launch_ms: u64, tracker_id: u64) -> String {
    format!(
        "roblox-player:1+launchmode:app+gameinfo:{ticket}+launchtime:{launch_ms}+browsertrackerid:{tracker_id}+robloxLocale:en_us+gameLocale:en_us+channel:"
    )
}

/// Builds a `roblox-player:` Play launch URI (`launchmode:play`), percent-encoding `placelauncherurl`
/// so inner `&` / `=` characters never disrupt outer `+` delimiters. Never log the returned URI.
pub fn build_play_uri(
    ticket: &str,
    place_id: i64,
    job_id: Option<&str>,
    link_code: Option<&str>,
    launch_ms: u64,
    tracker_id: u64,
) -> String {
    let clean_code = link_code.map(str::trim).filter(|s| !s.is_empty());
    let clean_job = job_id.map(str::trim).filter(|s| !s.is_empty());

    let inner = if let Some(code) = clean_code {
        format!(
            "https://assetgame.roblox.com/game/PlaceLauncher.ashx?request=RequestPrivateGame&browserTrackerId=0&placeId={place_id}&linkCode={}",
            links::encode(code)
        )
    } else if let Some(job) = clean_job {
        format!(
            "https://assetgame.roblox.com/game/PlaceLauncher.ashx?request=RequestGameJob&browserTrackerId=0&placeId={place_id}&gameId={}&isPlayTogetherGame=false",
            links::encode(job)
        )
    } else {
        format!(
            "https://assetgame.roblox.com/game/PlaceLauncher.ashx?request=RequestGame&browserTrackerId=0&placeId={place_id}&isPlayTogetherGame=false"
        )
    };

    let encoded = links::encode(&inner);
    format!(
        "roblox-player:1+launchmode:play+gameinfo:{ticket}+launchtime:{launch_ms}+placelauncherurl:{encoded}+browsertrackerid:{tracker_id}+robloxLocale:en_us+gameLocale:en_us+channel:"
    )
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub fn next_tracker_id() -> u64 {
    let seq = TRACKER_SEQ.fetch_add(1, Ordering::Relaxed);
    let mix = now_unix_ms()
        .wrapping_mul(6364136223846793005)
        .wrapping_add(u64::from(std::process::id()).wrapping_mul(1442695040888963407))
        .wrapping_add(seq);
    10_000_000 + (mix % 190_000_000)
}

// ---- Per-launch CLI flags & re-entry launcher ----

/// Per-launch CLI overrides parsed in `main::run_headless`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchCliFlags {
    pub multi_instance: bool,
    pub version_profile: Option<String>,
    pub link: Option<String>,
}

/// Parses `-multiinstance`, `-versionprofile <id>`, and any Roblox URI from argv.
pub fn parse_launch_cli(args: &[String]) -> LaunchCliFlags {
    let mut out = LaunchCliFlags {
        multi_instance: false,
        version_profile: None,
        link: links::find_link(args),
    };
    let mut i = 0;
    while i < args.len() {
        let a = args[i].trim();
        if a.eq_ignore_ascii_case("-multiinstance") || a.eq_ignore_ascii_case("--multiinstance") {
            out.multi_instance = true;
        } else if a.eq_ignore_ascii_case("-versionprofile") || a.eq_ignore_ascii_case("--versionprofile") {
            if let Some(next) = args.get(i + 1).map(|s| s.trim()).filter(|s| !s.is_empty() && !s.starts_with('-')) {
                out.version_profile = Some(next.to_owned());
                i += 1;
            }
        } else if let Some(rest) = strip_prefix_ci(a, "-versionprofile=").or_else(|| strip_prefix_ci(a, "--versionprofile=")) {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                out.version_profile = Some(trimmed.to_owned());
            }
        }
        i += 1;
    }
    out
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.get(..prefix.len()).is_some_and(|h| h.eq_ignore_ascii_case(prefix)) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// Separate argv entries for re-entering our own bootstrapper executable.
pub fn build_reentry_args(uri: &str, version_profile_id: Option<&str>) -> Vec<String> {
    let mut args = vec![uri.to_owned(), "-multiinstance".to_owned()];
    if let Some(profile) = version_profile_id.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("-versionprofile".to_owned());
        args.push(profile.to_owned());
    }
    args
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchTarget {
    Home,
    Play {
        place_id: i64,
        job_id: Option<String>,
        link_code: Option<String>,
    },
}

/// Mints a fresh one-time ticket for `account` and re-enters `current_exe()` with separate `.arg()` entries:
/// `[uri, "-multiinstance"]` + optional `["-versionprofile", profile_id]`.
/// Never logs cookies, tickets, or `gameinfo:` URIs.
pub fn launch_account(account: &StoredAccount, target: &LaunchTarget) -> Result<(), String> {
    let ticket = mint_auth_ticket(&account.cookie)?;
    let launch_ms = now_unix_ms();
    let tracker = next_tracker_id();
    let uri = match target {
        LaunchTarget::Home => build_home_uri(&ticket, launch_ms, tracker),
        LaunchTarget::Play { place_id, job_id, link_code } => {
            build_play_uri(&ticket, *place_id, job_id.as_deref(), link_code.as_deref(), launch_ms, tracker)
        }
    };
    let args = build_reentry_args(&uri, account.version_profile_id.as_deref());
    let exe = std::env::current_exe().map_err(|e| format!("Could not resolve current executable: {e}"))?;
    let mut cmd = Command::new(&exe);
    for a in &args {
        cmd.arg(a);
    }
    if let Some(dir) = exe.parent() {
        cmd.current_dir(dir);
    }
    cmd.spawn().map_err(|e| format!("Could not spawn account launch: {e}"))?;

    match target {
        LaunchTarget::Home => log::line(LAUNCH, &format!("Launched {} (@{}) to Roblox Home.", account.display, account.name)),
        LaunchTarget::Play { place_id, .. } => {
            log::line(LAUNCH, &format!("Launched {} (@{}) into place {place_id}.", account.display, account.name));
        }
    }
    Ok(())
}

/// Sequential bulk launcher enforcing a minimum 2-second delay between launches so log timestamps
/// and Roblox ticket endpoints never collide. Returns count of successfully spawned accounts.
pub fn bulk_launch_accounts(
    accounts: &[StoredAccount],
    target: &LaunchTarget,
    delay_secs: u64,
    progress: impl Fn(&str),
) -> usize {
    let delay = Duration::from_secs(delay_secs.max(2));
    let total = accounts.len();
    let mut launched = 0usize;
    for (idx, account) in accounts.iter().enumerate() {
        progress(&format!("Launching {} ({}/{total})...", account.display, idx + 1));
        match launch_account(account, target) {
            Ok(()) => launched += 1,
            Err(e) => log::line(LAUNCH, &format!("Skipped {} (@{}): {e}", account.display, account.name)),
        }
        if idx + 1 < total {
            thread::sleep(delay);
        }
    }
    progress(&format!("Done - launched {launched} of {total}."));
    launched
}

/// Wires the Home page cards, Account Manager, Cross-Device Login modal, and Server Browser.
pub fn wire(app: &AppWindow, store: &Arc<Settings>) {
    crate::roblox_api::wire_home(app, store);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_accounts(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("muttstrap-accounts-{name}-{}.json", std::process::id()));
        let _ = fs::remove_file(&p);
        p
    }

    #[test]
    fn account_store_roundtrip_legacy_migration_and_corrupt_guard() {
        let p = tmp_accounts("roundtrip");
        let mut store = AccountStore::load(p.clone());
        assert!(!store.is_unreadable());
        assert!(store.all().is_empty());

        store
            .upsert_account(
                StoredAccount {
                    id: 12345678,
                    name: "builderman".into(),
                    display: "Builderman".into(),
                    cookie: ".ROBLOSECURITY=_|WARNING:-TEST-COOKIE|_abc123".into(),
                    version_profile_id: Some("custom-1".into()),
                    note: "main".into(),
                },
                false,
            )
            .expect("save v1");

        // Reload and verify plaintext cookie was stripped of prefix and survived DPAPI roundtrip
        let reloaded = AccountStore::load(p.clone());
        assert!(!reloaded.is_unreadable());
        let cur = reloaded.current().expect("selected account");
        assert_eq!(cur.id, 12345678);
        assert_eq!(cur.name, "builderman");
        assert_eq!(cur.cookie, "_|WARNING:-TEST-COOKIE|_abc123");
        assert_eq!(cur.version_profile_id.as_deref(), Some("custom-1"));
        // Disk file must NOT contain plaintext cookie
        let raw_disk = fs::read_to_string(&p).unwrap();
        assert!(!raw_disk.contains("TEST-COOKIE"));
        assert!(raw_disk.contains("\"version\": 1"));

        // Debug redaction guarantees secret never hits logs
        let dbg = format!("{cur:?}");
        assert!(!dbg.contains("TEST-COOKIE"));
        assert!(dbg.contains("<redacted>"));

        // Legacy Masterstrap outer {"data": "..."} with None entropy migrates cleanly to v1
        let inner = serde_json::to_vec(&AccountVault {
            selected: Some(99),
            accounts: vec![StoredAccount {
                id: 99,
                name: "legacy".into(),
                display: "Legacy".into(),
                cookie: "legacy-tok".into(),
                version_profile_id: None,
                note: String::new(),
            }],
        })
        .unwrap();
        let legacy_blob = dpapi::protect(&inner, None).unwrap();
        fs::write(&p, format!(r#"{{"data":"{legacy_blob}"}}"#)).unwrap();
        let migrated = AccountStore::load(p.clone());
        assert!(!migrated.is_unreadable());
        assert!(migrated.was_migrated());
        assert_eq!(migrated.current().unwrap().id, 99);
        assert!(fs::read_to_string(&p).unwrap().contains("\"version\": 1"));

        // Corrupt file guard: leaves file completely untouched on save
        let corrupt = r#"{"version":1,"data":"not-valid-dpapi-ciphertext!!"}"#;
        fs::write(&p, corrupt).unwrap();
        let mut bad = AccountStore::load(p.clone());
        assert!(bad.is_unreadable());
        assert!(bad.all().is_empty());
        assert!(bad.save().is_err());
        assert_eq!(fs::read_to_string(&p).unwrap(), corrupt);

        // Explicit user reset overwrites cleanly
        bad.force_reset_and_save().expect("explicit reset");
        assert!(!bad.is_unreadable());
        assert_ne!(fs::read_to_string(&p).unwrap(), corrupt);
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn cookie_host_allowlist_and_sanitizer() {
        for ok in [
            "https://auth.roblox.com/v1/authentication-ticket/",
            "https://apis.roblox.com/auth-token-service/v1/login/create",
            "https://gamejoin.roblox.com/v1/join-game-instance",
            "https://users.roblox.com/v1/users/authenticated",
            "https://roblox.com/v1/test",
            "https://www.roblox.com:443/games/1",
        ] {
            assert!(is_allowed_cookie_url(ok), "expected allowed: {ok}");
        }

        for bad in [
            "http://auth.roblox.com/v1/authentication-ticket/",
            "https://evilroblox.com/v1/steal",
            "https://www.roblox.com@evil.com/v1/steal",
            "https://ipinfo.io/1.1.1.1/json",
            "https://.roblox.com/v1/test",
            "https://auth.roblox.com:8443/v1/test",
            "https://auth.roblox.com.evil.com/v1/test",
            "https://auth.roblox.com\\@evil.com/",
            "https://auth.roblox.com/foo bar",
        ] {
            assert!(!is_allowed_cookie_url(bad), "expected rejected: {bad}");
        }

        assert!(sanitize_cookie("abc\r\nX-Injected: 1").is_err());
        assert!(sanitize_cookie("abc\ndef").is_err());
        assert!(sanitize_cookie("abc\0def").is_err());
        assert!(sanitize_cookie("   ").is_err());
        assert_eq!(sanitize_cookie(".ROBLOSECURITY=tok123").unwrap(), "tok123");
        assert_eq!(sanitize_cookie("Cookie: .ROBLOSECURITY=tok123").unwrap(), "tok123");

        // Post/get cookie guard rejects disallowed URLs before making any network call
        assert!(post_authed_roblox("https://ipinfo.io/1.1.1.1/json", "tok", "{}").is_err());
        assert!(get_authed_roblox("http://auth.roblox.com/v1/test", "tok").is_err());
    }

    #[test]
    fn extracts_roblosecurity_from_set_cookie_headers() {
        let headers = [
            "GuestData=UserID=-1; path=/",
            ".ROBLOSECURITY=_|WARNING:-DO-NOT-SHARE|_xyz789; domain=.roblox.com; path=/; HttpOnly; Secure",
            "RBXEventTrackerV2=CreateDate=1; path=/",
        ];
        assert_eq!(
            extract_roblosecurity_cookie(&headers).as_deref(),
            Some("_|WARNING:-DO-NOT-SHARE|_xyz789")
        );
        assert_eq!(extract_roblosecurity_cookie(&["Other=1; path=/"]), None);
    }

    #[test]
    fn launch_uri_builders_and_cli_flag_parser() {
        let home = build_home_uri("TKT123", 1700000000000, 42424242);
        assert_eq!(
            home,
            "roblox-player:1+launchmode:app+gameinfo:TKT123+launchtime:1700000000000+browsertrackerid:42424242+robloxLocale:en_us+gameLocale:en_us+channel:"
        );

        let play_plain = build_play_uri("TKT", 2753915549, None, None, 1000, 2000);
        assert!(play_plain.starts_with("roblox-player:1+launchmode:play+gameinfo:TKT+launchtime:1000+placelauncherurl:"));
        let launcher_part = play_plain
            .split("+placelauncherurl:")
            .nth(1)
            .unwrap()
            .split("+browsertrackerid:")
            .next()
            .unwrap();
        assert!(!launcher_part.contains('&'), "inner & must be percent-encoded");
        assert!(!launcher_part.contains('='), "inner = must be percent-encoded");
        assert!(!launcher_part.contains('+'), "outer + delimiters must stay intact");
        assert!(launcher_part.contains("%26"));
        assert!(launcher_part.contains("%3D"));
        assert!(launcher_part.contains("RequestGame"));

        let play_job = build_play_uri("TKT", 2753915549, Some("job-abc"), None, 1000, 2000);
        assert!(play_job.contains("RequestGameJob"));
        assert!(play_job.contains("gameId%3Djob-abc"));

        let play_priv = build_play_uri("TKT", 2753915549, Some("ignored"), Some("code&1"), 1000, 2000);
        assert!(play_priv.contains("RequestPrivateGame"));
        assert!(play_priv.contains("linkCode%3Dcode%25261"));

        let args = build_reentry_args(&play_job, Some("custom-1"));
        assert_eq!(args, vec![play_job.clone(), "-multiinstance".to_owned(), "-versionprofile".to_owned(), "custom-1".to_owned()]);

        let parsed = parse_launch_cli(&args);
        assert!(parsed.multi_instance);
        assert_eq!(parsed.version_profile.as_deref(), Some("custom-1"));
        assert_eq!(parsed.link.as_deref(), Some(play_job.as_str()));

        let eq_args: Vec<String> = vec![home.clone(), "--versionprofile=alt-2".into()];
        let parsed_eq = parse_launch_cli(&eq_args);
        assert!(!parsed_eq.multi_instance);
        assert_eq!(parsed_eq.version_profile.as_deref(), Some("alt-2"));
        assert_eq!(parsed_eq.link.as_deref(), Some(home.as_str()));

        // DeviceLoginChallenge Debug redacts private_key
        let ch = DeviceLoginChallenge {
            code: "ABC123".into(),
            private_key: "super-secret-private-key".into(),
            expiration_time: "2026-01-01T00:00:00Z".into(),
        };
        let dbg = format!("{ch:?}");
        assert!(dbg.contains("ABC123"));
        assert!(!dbg.contains("super-secret-private-key"));
    }
}
