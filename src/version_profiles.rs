//! Atomic Park-and-Rename Version Profiles and per-profile FastFlag storage.
//!
//! Layout (ZERO NTFS junctions / reparse points — Hyperion-safe & full Win32 MAX_PATH headroom):
//! - Active install root: `%LOCALAPPDATA%\Muttstrap\version\version-<hash>\`
//!   Holds ONLY the single active profile's real directory.
//! - Parked root: `%LOCALAPPDATA%\Muttstrap\ParkedVersions\profile-<id>\`
//!   Holds every inactive profile's real directory.
//! - Collision set-aside: `%LOCALAPPDATA%\Muttstrap\ParkedVersions\.stale-<name>-<YYYYMMDDTHHMMSSZ>`
//!   Dot-prefixed so cleanup sweeps skip them; user installs are never deleted on collision.
//! - State file: `%APPDATA%\Muttstrap\version-profiles.json` (written via `settings::write_atomic`).
//! - Per-profile FastFlags: `%APPDATA%\Muttstrap\FastFlagProfiles\<profile_id>.json`
//!   (kept outside `Mods\` so mod overlays never copy raw profile stores).
use crate::log;
use crate::{install, roblox, settings, win, AppWindow, VersionProfileRow, VersionsManager};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

pub const LIVE_BUILTIN_PROFILE_ID: &str = "live-builtin";
pub const LIVE_BUILTIN_PROFILE_NAME: &str = "Latest (LIVE)";
pub const DEFAULT_CHANNEL: &str = "LIVE";

const LOG_CAT: &str = "Versions";
const LAYOUT_LOCK_MUTEX: &str = r"Local\Muttstrap_VersionsLayoutLock";
const LAYOUT_LOCK_EVENT: &str = r"Local\Muttstrap_VersionsLayoutEvent";
const LAYOUT_LOCK_WAIT: Duration = Duration::from_secs(5);

fn default_channel() -> String {
    DEFAULT_CHANNEL.to_owned()
}

fn default_active_profile_id() -> String {
    LIVE_BUILTIN_PROFILE_ID.to_owned()
}

/// One isolated Roblox version profile (either LIVE-tracking or pinned to a historical hash).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionProfile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub pinned_version_guid: Option<String>,
    #[serde(default)]
    pub installed_version_guid: Option<String>,
    #[serde(default = "default_channel")]
    pub channel: String,
}

impl VersionProfile {
    pub fn live_builtin() -> Self {
        Self {
            id: LIVE_BUILTIN_PROFILE_ID.to_owned(),
            name: LIVE_BUILTIN_PROFILE_NAME.to_owned(),
            pinned_version_guid: None,
            installed_version_guid: None,
            channel: DEFAULT_CHANNEL.to_owned(),
        }
    }
}

/// Persistent state stored in `%APPDATA%\Muttstrap\version-profiles.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfilesState {
    #[serde(default = "default_active_profile_id")]
    pub active_profile_id: String,
    #[serde(default)]
    pub active_install_profile_id: String,
    #[serde(default)]
    pub active_install_version_guid: String,
    #[serde(default)]
    pub profiles: Vec<VersionProfile>,
}

impl Default for ProfilesState {
    fn default() -> Self {
        Self {
            active_profile_id: LIVE_BUILTIN_PROFILE_ID.to_owned(),
            active_install_profile_id: String::new(),
            active_install_version_guid: String::new(),
            profiles: vec![VersionProfile::live_builtin()],
        }
    }
}

impl ProfilesState {
    /// Ensures the built-in LIVE profile exists and `active_profile_id` points to a valid profile.
    pub fn ensure_builtin(&mut self) {
        if !self.profiles.iter().any(|p| p.id.eq_ignore_ascii_case(LIVE_BUILTIN_PROFILE_ID)) {
            self.profiles.insert(0, VersionProfile::live_builtin());
        }
        if !self.profiles.iter().any(|p| p.id.eq_ignore_ascii_case(&self.active_profile_id)) {
            self.active_profile_id = LIVE_BUILTIN_PROFILE_ID.to_owned();
        }
    }

    pub fn find_profile(&self, id: &str) -> Option<&VersionProfile> {
        self.profiles.iter().find(|p| p.id.eq_ignore_ascii_case(id))
    }

    pub fn find_profile_mut(&mut self, id: &str) -> Option<&mut VersionProfile> {
        self.profiles.iter_mut().find(|p| p.id.eq_ignore_ascii_case(id))
    }

    /// Resolves the effective profile for a launch. When `override_id` is `Some`, selects that
    /// profile WITHOUT mutating `self.active_profile_id`.
    pub fn resolve_profile(&self, override_id: Option<&str>) -> Result<&VersionProfile, String> {
        if let Some(ov) = override_id.map(str::trim).filter(|s| !s.is_empty()) {
            if !is_valid_profile_id(ov) {
                return Err(format!("Invalid version profile ID: {ov}"));
            }
            return self.find_profile(ov).ok_or_else(|| format!("Version profile not found: {ov}"));
        }
        self.find_profile(&self.active_profile_id)
            .or_else(|| self.find_profile(LIVE_BUILTIN_PROFILE_ID))
            .or_else(|| self.profiles.first())
            .ok_or_else(|| "No version profiles configured".to_owned())
    }

    /// True when `profile_id` currently owns the unparked directory in `version\`.
    #[allow(dead_code)]
    pub fn is_install_target(&self, profile_id: &str) -> bool {
        !profile_id.is_empty() && self.active_install_profile_id.eq_ignore_ascii_case(profile_id)
    }

    /// Inserts or updates a profile after validating its ID and optional pinned version GUID.
    #[allow(dead_code)]
    pub fn upsert_profile(&mut self, mut profile: VersionProfile) -> Result<(), String> {
        if !is_valid_profile_id(&profile.id) {
            return Err("Profile ID must be 1..=48 ASCII letters, digits, '_' or '-'.".into());
        }
        profile.name = profile.name.trim().to_owned();
        if profile.name.is_empty() {
            return Err("Profile name cannot be empty.".into());
        }
        if let Some(pin) = profile.pinned_version_guid.as_deref() {
            let trimmed = pin.trim();
            if trimmed.is_empty() {
                profile.pinned_version_guid = None;
            } else if !install::is_valid_version_guid(trimmed) {
                return Err(format!("Invalid Roblox version hash: {trimmed}"));
            } else {
                profile.pinned_version_guid = Some(trimmed.to_owned());
            }
        }
        if profile.channel.trim().is_empty() {
            profile.channel = DEFAULT_CHANNEL.to_owned();
        }
        if let Some(existing) = self.find_profile_mut(&profile.id) {
            *existing = profile;
        } else {
            self.profiles.push(profile);
        }
        self.ensure_builtin();
        Ok(())
    }

    /// Removes a non-builtin profile; falls back to `live-builtin` if it was active.
    #[allow(dead_code)]
    pub fn delete_profile(&mut self, id: &str) -> Result<(), String> {
        if id.eq_ignore_ascii_case(LIVE_BUILTIN_PROFILE_ID) {
            return Err("Cannot delete the built-in Latest (LIVE) profile.".into());
        }
        let before = self.profiles.len();
        self.profiles.retain(|p| !p.id.eq_ignore_ascii_case(id));
        if self.profiles.len() == before {
            return Err(format!("Profile '{id}' not found."));
        }
        if self.active_profile_id.eq_ignore_ascii_case(id) {
            self.active_profile_id = LIVE_BUILTIN_PROFILE_ID.to_owned();
        }
        self.ensure_builtin();
        Ok(())
    }

    /// Switches the persistent `active_profile_id`.
    #[allow(dead_code)]
    pub fn set_active_profile(&mut self, id: &str) -> Result<(), String> {
        let Some(found) = self.find_profile(id).map(|p| p.id.clone()) else {
            return Err(format!("Profile '{id}' not found."));
        };
        self.active_profile_id = found;
        Ok(())
    }

    /// Loads state from `path`, falling back to `Default` if missing or unreadable.
    pub fn load(path: &Path) -> Self {
        let mut state = fs::read(path)
            .ok()
            .and_then(|bytes| {
                let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
                serde_json::from_slice::<Self>(body).ok()
            })
            .unwrap_or_default();
        state.ensure_builtin();
        state
    }

    /// Atomically writes `version-profiles.json` via `settings::write_atomic`.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).expect("ProfilesState serializes");
        settings::write_atomic(path, &bytes)
    }
}

/// Validates profile IDs strictly against `^[a-zA-Z0-9_-]{1,48}$`.
pub fn is_valid_profile_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 48 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Converts an arbitrary user-entered profile label into a safe `^[a-zA-Z0-9_-]{1,48}$` ID.
#[allow(dead_code)]
pub fn sanitize_profile_id(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch.to_ascii_lowercase());
            last_dash = ch == '-';
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    is_valid_profile_id(&trimmed).then_some(trimmed)
}

/// Path to `%APPDATA%\Muttstrap\version-profiles.json`.
pub fn state_path(app_dir: &Path) -> PathBuf {
    app_dir.join("version-profiles.json")
}

/// `%LOCALAPPDATA%\Muttstrap\ParkedVersions`: inactive profiles live here as real directories.
pub fn parked_root() -> Option<PathBuf> {
    roblox::local_dir().map(|d| d.join("ParkedVersions"))
}

/// Current parked path for `profile_id` inside `parked_root`. Guards empty roots so relative paths never form.
pub fn parked_path(parked_root: &Path, profile_id: &str) -> Option<PathBuf> {
    if parked_root.as_os_str().is_empty() || !is_valid_profile_id(profile_id) {
        return None;
    }
    Some(parked_root.join(format!("profile-{profile_id}")))
}

/// Pre-migration parked path inside `versions_root`. Guards empty roots.
pub fn legacy_parked_path(versions_root: &Path, profile_id: &str) -> Option<PathBuf> {
    if versions_root.as_os_str().is_empty() || !is_valid_profile_id(profile_id) {
        return None;
    }
    Some(versions_root.join(format!("profile-{profile_id}")))
}

/// Locates `profile_id`'s parked directory, preferring `parked_root` and falling back to legacy `versions_root`.
pub fn find_parked(versions_root: &Path, parked_root: &Path, profile_id: &str) -> Option<PathBuf> {
    if let Some(current) = parked_path(parked_root, profile_id).filter(|p| p.is_dir()) {
        return Some(current);
    }
    legacy_parked_path(versions_root, profile_id).filter(|p| p.is_dir())
}

/// Unique collision set-aside path: `parked_root\.stale-<name>-<YYYYMMDDTHHMMSSZ>`.
fn stale_path(parked_root: &Path, name: &str) -> PathBuf {
    let ts = win::reparse::utc_timestamp_compact();
    let base = format!(".stale-{name}-{ts}");
    let first = parked_root.join(&base);
    if !first.exists() {
        return first;
    }
    for n in 1u32..1000 {
        let candidate = parked_root.join(format!("{base}-{n}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    parked_root.join(format!("{base}-{}", std::process::id()))
}

fn dir_name_str(path: &Path) -> String {
    path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

/// Acquires the cross-process versions-layout lock, waiting briefly if another instance holds it.
fn acquire_layout_lock(timeout: Duration) -> Option<win::NamedLock> {
    let deadline = Instant::now() + timeout;
    loop {
        match win::hold_named_lock(LAYOUT_LOCK_MUTEX, LAYOUT_LOCK_EVENT) {
            Some(lock) if lock.owned => return Some(lock),
            Some(_unowned) => {
                if Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(50));
            }
            None => return None,
        }
    }
}

/// Moves any legacy `profile-*` or `.stale-*` directories out of `versions_root` into `parked_root`.
/// Re-runnable and cross-process locked; if a folder is locked (`PermissionDenied`), logs and leaves
/// it in place so `find_parked` still resolves it until the next launch.
pub fn migrate_legacy_parked_installs(versions_root: &Path, parked_root: &Path) {
    if versions_root.as_os_str().is_empty() || parked_root.as_os_str().is_empty() || !versions_root.is_dir() {
        return;
    }

    let Ok(entries) = fs::read_dir(versions_root) else { return };
    let legacy: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = dir_name_str(p);
            let lower = name.to_ascii_lowercase();
            p.is_dir() && (lower.starts_with("profile-") || lower.starts_with(".stale-"))
        })
        .collect();

    if legacy.is_empty() {
        return;
    }

    let Some(_lock) = acquire_layout_lock(LAYOUT_LOCK_WAIT) else {
        log::line(LOG_CAT, "Another process holds the versions layout lock; skipping legacy migration.");
        return;
    };

    if let Err(e) = fs::create_dir_all(parked_root) {
        log::line(LOG_CAT, &format!("Could not create ParkedVersions directory: {e}"));
        return;
    }

    for source in legacy {
        let name = dir_name_str(&source);
        let mut destination = parked_root.join(&name);
        if destination.exists() {
            destination = stale_path(parked_root, &name);
        }
        let dest_name = dir_name_str(&destination);
        match fs::rename(&source, &destination) {
            Ok(()) => log::line(LOG_CAT, &format!("Moved legacy {name} out of version folder -> {dest_name}")),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                log::line(LOG_CAT, &format!("Legacy {name} is currently in use; leaving in place for next launch."));
            }
            Err(e) => {
                log::line(LOG_CAT, &format!("Could not move legacy {name} yet ({e}); leaving in place."));
            }
        }
    }
}

/// Same-volume atomic directory rename with `.stale-*` collision preservation.
/// Returns `false` if the source could not be moved (typically because a client is running from it).
fn try_move_aside(source: &Path, destination: &Path, parked_root: &Path, verb: &str) -> bool {
    let src_name = dir_name_str(source);
    let dst_name = dir_name_str(destination);
    if let Some(parent) = destination.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            log::line(LOG_CAT, &format!("Could not create directory for {dst_name}: {e}"));
            return false;
        }
    }

    if destination.exists() {
        let aside = stale_path(parked_root, &dst_name);
        let aside_name = dir_name_str(&aside);
        if let Err(e) = fs::rename(destination, &aside) {
            log::line(LOG_CAT, &format!("Could not set aside duplicate {dst_name} -> {aside_name}: {e}"));
            return false;
        }
        log::line(LOG_CAT, &format!("Set aside duplicate parked install as {aside_name}"));
    }

    match fs::rename(source, destination) {
        Ok(()) => {
            log::line(LOG_CAT, &format!("{verb} {src_name} -> {dst_name}"));
            true
        }
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            log::line(
                LOG_CAT,
                &format!("Couldn't move {src_name} (in use). Close Roblox and relaunch to switch profiles."),
            );
            false
        }
        Err(e) => {
            log::line(LOG_CAT, &format!("Couldn't move {src_name} -> {dst_name}: {e}"));
            false
        }
    }
}

/// Ensures `profile_id`'s install is the real directory at `versions_root\<version_guid>`,
/// parking any previous occupant FIRST by `state` (never via NTFS junctions).
///
/// If the previous occupant cannot be moved (e.g. a Roblox client is still running from it),
/// logs a warning and backs off to the incoming profile's own `parked` directory so no live
/// folder is clobbered and two profiles never collide.
pub fn ensure_active(
    state: &mut ProfilesState,
    versions_root: &Path,
    parked_root: &Path,
    profile_id: &str,
    version_guid: &str,
) -> PathBuf {
    if versions_root.as_os_str().is_empty() || parked_root.as_os_str().is_empty() {
        log::line(LOG_CAT, "Refusing Park-and-Rename on empty root path.");
        return versions_root.join(version_guid);
    }
    if !is_valid_profile_id(profile_id) || version_guid.is_empty() {
        log::line(LOG_CAT, "Invalid profile ID or version GUID passed to ensure_active.");
        return versions_root.join(version_guid);
    }

    let active = versions_root.join(version_guid);
    let parked = find_parked(versions_root, parked_root, profile_id)
        .unwrap_or_else(|| parked_root.join(format!("profile-{profile_id}")));

    if let Err(e) = fs::create_dir_all(versions_root) {
        log::line(LOG_CAT, &format!("Could not create versions root: {e}"));
        return if parked.is_dir() { parked } else { active };
    }

    // Legacy junction guard: unlink any pre-existing reparse point without touching its target.
    match win::reparse::unlink_if_reparse_point(&active) {
        Ok(true) => log::line(LOG_CAT, &format!("Removed legacy reparse point at {version_guid}.")),
        Ok(false) => {}
        Err(e) => log::line(LOG_CAT, &format!("Could not unlink legacy reparse point at {version_guid}: {e}")),
    }

    // Fast path: already unparked and owned by this exact profile + version GUID.
    if state.active_install_profile_id.eq_ignore_ascii_case(profile_id)
        && state.active_install_version_guid.eq_ignore_ascii_case(version_guid)
        && active.is_dir()
        && !win::reparse::is_reparse_point(&active)
    {
        return active;
    }

    // Step 1 — Park recorded occupant FIRST (by `state`, NOT incoming `active` path!).
    let owner_id = state.active_install_profile_id.clone();
    let owner_guid = state.active_install_version_guid.clone();
    if !owner_id.is_empty() && !owner_guid.is_empty() && !owner_id.eq_ignore_ascii_case(profile_id) {
        let owner_active = versions_root.join(&owner_guid);
        if owner_active.is_dir() {
            if win::reparse::is_reparse_point(&owner_active) {
                let _ = win::reparse::unlink_if_reparse_point(&owner_active);
            } else if let Some(owner_parked) = parked_path(parked_root, &owner_id) {
                if !try_move_aside(&owner_active, &owner_parked, parked_root, "Parked") {
                    // Lock backoff: never clobber or launch out of another profile's live folder.
                    return parked;
                }
            }
        }
    }
    // Note: if `owner_id == profile_id` and `owner_guid != version_guid` (routine LIVE bump),
    // leave the old directory in `versions_root` for `cleanup_old` after the new build installs.

    // Step 2 — Resolve any stray occupant sitting at `active`.
    if active.is_dir() {
        let claimant_id = state
            .profiles
            .iter()
            .find(|p| p.installed_version_guid.as_deref().is_some_and(|g| g.eq_ignore_ascii_case(version_guid)))
            .map(|p| p.id.clone());

        if let Some(other) = claimant_id.filter(|id| !id.eq_ignore_ascii_case(profile_id)) {
            if let Some(other_parked) = parked_path(parked_root, &other) {
                if !try_move_aside(&active, &other_parked, parked_root, "Parked") {
                    return parked;
                }
            }
        } else if find_parked(versions_root, parked_root, profile_id).is_none() {
            // No parked copy for incoming profile: adopt `active` in place.
            log::line(LOG_CAT, &format!("Adopted {version_guid} in place for profile '{profile_id}'."));
        } else {
            // Both a parked copy and a stray `active` dir exist: keep our parked copy, set stray aside.
            let aside = stale_path(parked_root, version_guid);
            if !try_move_aside(&active, &aside, parked_root, "Set aside stray install") {
                return parked;
            }
        }
    }

    // Step 3 — Unpark incoming profile, or create empty `active` for the installer to populate.
    if !active.exists() {
        if parked.is_dir() {
            match fs::rename(&parked, &active) {
                Ok(()) => log::line(LOG_CAT, &format!("Unparked profile '{profile_id}' -> {version_guid}")),
                Err(e) => {
                    log::line(LOG_CAT, &format!("Could not unpark profile '{profile_id}' ({e}); using parked path."));
                    return parked;
                }
            }
        } else if let Err(e) = fs::create_dir_all(&active) {
            log::line(LOG_CAT, &format!("Could not create active folder {version_guid}: {e}"));
            return parked;
        }
    }

    // Step 6 — Record owner in `state`.
    state.active_install_profile_id = profile_id.to_owned();
    state.active_install_version_guid = version_guid.to_owned();
    active
}

/// Calls [`ensure_active`] and atomically persists `state` to `state_path` via `settings::write_atomic`.
#[allow(dead_code)]
pub fn ensure_active_and_save(
    state: &mut ProfilesState,
    state_path: &Path,
    versions_root: &Path,
    parked_root: &Path,
    profile_id: &str,
    version_guid: &str,
) -> PathBuf {
    let before = (state.active_install_profile_id.clone(), state.active_install_version_guid.clone());
    let dir = ensure_active(state, versions_root, parked_root, profile_id, version_guid);
    if (state.active_install_profile_id.as_str(), state.active_install_version_guid.as_str())
        != (before.0.as_str(), before.1.as_str())
    {
        if let Err(e) = state.save(state_path) {
            log::line(LOG_CAT, &format!("Could not persist version-profiles.json: {e}"));
        }
    }
    dir
}

// ---- Per-Profile FastFlag Storage (SPEC 1 § 4) ----

/// `%APPDATA%\Muttstrap\FastFlagProfiles` (kept outside `Mods\`).
pub fn fastflag_profiles_dir(app_dir: &Path) -> PathBuf {
    app_dir.join("FastFlagProfiles")
}

/// `%APPDATA%\Muttstrap\FastFlagProfiles\<profile_id>.json`.
pub fn profile_flags_path(app_dir: &Path, profile_id: &str) -> Option<PathBuf> {
    if !is_valid_profile_id(profile_id) {
        return None;
    }
    Some(fastflag_profiles_dir(app_dir).join(format!("{profile_id}.json")))
}

fn file_has_non_empty_flags(path: &Path) -> bool {
    fs::read_to_string(path).ok().is_some_and(|text| {
        let t = text.trim().trim_start_matches('\u{feff}');
        !t.is_empty() && t != "{}"
    })
}

/// One-time migration: if `FastFlagProfiles\` contains zero `*.json` files and `app_dir\fastflags.json`
/// exists, copies it atomically into `FastFlagProfiles\<default_profile_id>.json`.
pub fn migrate_global_flags_if_needed(app_dir: &Path, default_profile_id: &str) {
    let Some(dest) = profile_flags_path(app_dir, default_profile_id) else {
        return;
    };
    let dir = fastflag_profiles_dir(app_dir);
    if let Err(e) = fs::create_dir_all(&dir) {
        log::line(LOG_CAT, &format!("Could not create FastFlagProfiles directory: {e}"));
        return;
    }
    let has_any_json = fs::read_dir(&dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            e.path().is_file()
                && e.path()
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        });
    if has_any_json {
        return;
    }

    let global_file = app_dir.join("fastflags.json");
    if !global_file.is_file() {
        return;
    }
    match fs::read(&global_file).and_then(|bytes| settings::write_atomic(&dest, &bytes)) {
        Ok(()) => log::line(LOG_CAT, &format!("Migrated legacy fastflags.json -> profile '{default_profile_id}'.")),
        Err(e) => log::line(LOG_CAT, &format!("Could not migrate legacy fastflags.json: {e}")),
    }
}

/// Reads `FastFlagProfiles\<effective_profile_id>.json`. Returns `"{}"` if absent, logging a clear
/// note when legacy `fastflags.json` is non-empty while the effective profile's file is absent.
pub fn load_profile_flags(app_dir: &Path, effective_profile_id: &str) -> String {
    let Some(path) = profile_flags_path(app_dir, effective_profile_id) else {
        return "{}".to_owned();
    };
    if path.is_file() {
        match fs::read_to_string(&path) {
            Ok(text) => return text,
            Err(e) => {
                log::line(LOG_CAT, &format!("Could not read FastFlag profile '{effective_profile_id}': {e}"));
                return "{}".to_owned();
            }
        }
    }
    if file_has_non_empty_flags(&app_dir.join("fastflags.json")) {
        log::line(
            LOG_CAT,
            &format!(
                "Profile '{effective_profile_id}' has no FastFlagProfiles file while global fastflags.json is non-empty; launching with empty profile flags."
            ),
        );
    }
    "{}".to_owned()
}

/// Atomically writes a profile's FastFlags JSON into `FastFlagProfiles\<profile_id>.json`.
pub fn save_profile_flags(app_dir: &Path, profile_id: &str, json: &str) -> io::Result<()> {
    let path = profile_flags_path(app_dir, profile_id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid profile id"))?;
    settings::write_atomic(&path, json.as_bytes())
}

/// Deletes `FastFlagProfiles\<profile_id>.json` if present.
#[allow(dead_code)]
pub fn delete_profile_flags(app_dir: &Path, profile_id: &str) -> io::Result<()> {
    let Some(path) = profile_flags_path(app_dir, profile_id) else {
        return Ok(());
    };
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Extracts `-versionprofile <id>` (or `--versionprofile <id>` / `-versionprofile=<id>`) from argv.
pub fn parse_version_profile_arg(args: &[String]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let trimmed = arg.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower == "-versionprofile" || lower == "--versionprofile" {
            if let Some(val) = iter.next() {
                let id = val.trim().trim_matches('"').trim_matches('\'');
                if !id.is_empty() {
                    return Some(id.to_owned());
                }
            }
        } else if let Some(rest) = lower
            .strip_prefix("-versionprofile=")
            .or_else(|| lower.strip_prefix("--versionprofile="))
        {
            let prefix_len = trimmed.len() - rest.len();
            let id = trimmed[prefix_len..].trim().trim_matches('"').trim_matches('\'');
            if !id.is_empty() {
                return Some(id.to_owned());
            }
        }
    }
    None
}

// ---- Slint UI wiring (`ui/pages/versions_dialog.slint`) ----

fn push_rows(vm: &VersionsManager, state: &ProfilesState) {
    let rows: Vec<VersionProfileRow> = state
        .profiles
        .iter()
        .map(|p| VersionProfileRow {
            id: p.id.as_str().into(),
            name: p.name.as_str().into(),
            channel: p.channel.as_str().into(),
            pinned_version: p.pinned_version_guid.as_deref().unwrap_or_default().into(),
            installed_version: p.installed_version_guid.as_deref().unwrap_or_default().into(),
            is_active: state.active_profile_id.eq_ignore_ascii_case(&p.id),
            is_install_target: state.is_install_target(&p.id),
            is_builtin: p.id.eq_ignore_ascii_case(LIVE_BUILTIN_PROFILE_ID),
        })
        .collect();
    vm.set_profiles(ModelRc::from(Rc::new(VecModel::from(rows))));
    vm.set_active_profile_id(state.active_profile_id.as_str().into());
}

fn unique_profile_id(state: &ProfilesState, name: &str) -> Result<String, String> {
    let base = sanitize_profile_id(name)
        .ok_or_else(|| "Profile name must contain at least one ASCII letter or digit.".to_owned())?;
    if state.find_profile(&base).is_none() {
        return Ok(base);
    }
    for n in 2u32..1000 {
        let suffix = format!("-{n}");
        let cut = 48usize.saturating_sub(suffix.len());
        let candidate = format!("{}{suffix}", &base[..base.len().min(cut)]);
        if state.find_profile(&candidate).is_none() {
            return Ok(candidate);
        }
    }
    Err("Too many profiles with a similar name.".into())
}

/// Wires the `VersionsManager` Slint global to `%APPDATA%\Muttstrap\version-profiles.json`.
pub fn wire(app: &AppWindow) {
    wire_with_dir(app, settings::app_dir());
}

fn wire_with_dir(app: &AppWindow, app_dir: PathBuf) {
    let vm = app.global::<VersionsManager>();
    let initial = ProfilesState::load(&state_path(&app_dir));
    push_rows(&vm, &initial);

    let (weak, dir) = (app.as_weak(), app_dir.clone());
    vm.on_refresh(move || {
        let Some(a) = weak.upgrade() else { return };
        let st = ProfilesState::load(&state_path(&dir));
        push_rows(&a.global::<VersionsManager>(), &st);
    });

    let (weak, dir) = (app.as_weak(), app_dir.clone());
    vm.on_select_profile(move |id: SharedString| {
        let Some(a) = weak.upgrade() else { return };
        let vm = a.global::<VersionsManager>();
        let sp = state_path(&dir);
        let mut st = ProfilesState::load(&sp);
        if let Err(e) = st.set_active_profile(id.as_str()) {
            vm.set_error_text(e.into());
            return;
        }
        if let Err(e) = st.save(&sp) {
            vm.set_error_text(format!("Could not save profile selection: {e}").into());
            return;
        }
        vm.set_error_text("".into());
        push_rows(&vm, &st);
    });

    let (weak, dir) = (app.as_weak(), app_dir.clone());
    vm.on_delete_profile(move |id: SharedString| {
        let Some(a) = weak.upgrade() else { return };
        let vm = a.global::<VersionsManager>();
        let sp = state_path(&dir);
        let mut st = ProfilesState::load(&sp);
        if let Err(e) = st.delete_profile(id.as_str()) {
            vm.set_error_text(e.into());
            return;
        }
        let _ = delete_profile_flags(&dir, id.as_str());
        if let Err(e) = st.save(&sp) {
            vm.set_error_text(format!("Could not save profile list: {e}").into());
            return;
        }
        vm.set_error_text("".into());
        push_rows(&vm, &st);
    });

    let (weak, dir) = (app.as_weak(), app_dir);
    vm.on_add_profile(move |name: SharedString, pin: SharedString| -> SharedString {
        let Some(a) = weak.upgrade() else { return "".into() };
        let vm = a.global::<VersionsManager>();
        let sp = state_path(&dir);
        let mut st = ProfilesState::load(&sp);
        let id = match unique_profile_id(&st, name.as_str()) {
            Ok(id) => id,
            Err(e) => return e.into(),
        };
        let pin_opt = {
            let t = pin.trim();
            (!t.is_empty()).then(|| t.to_owned())
        };
        let channel = install::normalize_channel(&vm.get_new_channel());
        let profile = VersionProfile {
            id,
            name: name.trim().to_owned(),
            pinned_version_guid: pin_opt,
            installed_version_guid: None,
            channel,
        };
        if let Err(e) = st.upsert_profile(profile) {
            return e.into();
        }
        if let Err(e) = st.save(&sp) {
            return format!("Could not save version-profiles.json: {e}").into();
        }
        vm.set_new_channel(DEFAULT_CHANNEL.into());
        push_rows(&vm, &st);
        "".into()
    });

    let weak = app.as_weak();
    vm.on_inspect_hash(move |hash: SharedString| {
        let Some(a) = weak.upgrade() else { return };
        let vm = a.global::<VersionsManager>();
        let trimmed = hash.trim().to_owned();
        if trimmed.is_empty() {
            vm.set_inspect_ok(true);
            vm.set_inspect_busy(false);
            vm.set_inspect_status("Blank hash tracks Latest (LIVE).".into());
            return;
        }
        if !install::is_valid_version_guid(&trimmed) {
            vm.set_inspect_ok(false);
            vm.set_inspect_busy(false);
            vm.set_inspect_status("Invalid version hash format (expected version-<8..32 alnum>).".into());
            return;
        }
        vm.set_inspect_busy(true);
        vm.set_inspect_ok(false);
        vm.set_inspect_status(format!("Checking {trimmed} on Roblox CDN...").into());
        let weak_bg = a.as_weak();
        thread::spawn(move || {
            let details = install::inspect_deployment(&trimmed);
            let (ok, status) = if details.exists {
                let mb = details.total_compressed_bytes / (1024 * 1024);
                let date = details
                    .last_modified
                    .as_deref()
                    .map(|d| format!(" · {d}"))
                    .unwrap_or_default();
                (true, format!("Found {} packages ({mb} MB compressed){date}", details.package_count))
            } else if details.network_error {
                (false, "Could not reach Roblox CDN (network/server error).".to_owned())
            } else {
                (false, format!("Build {trimmed} was not found on Roblox CDN (404)."))
            };
            let _ = weak_bg.upgrade_in_event_loop(move |app| {
                let vm = app.global::<VersionsManager>();
                vm.set_inspect_busy(false);
                vm.set_inspect_ok(ok);
                vm.set_inspect_status(status.into());
            });
        });
    });

    let weak = app.as_weak();
    vm.on_check_channel(move |channel: SharedString| {
        let Some(a) = weak.upgrade() else { return };
        let vm = a.global::<VersionsManager>();
        let ch = install::normalize_channel(&channel);
        vm.set_new_channel(ch.as_str().into());
        vm.set_inspect_busy(true);
        vm.set_inspect_ok(false);
        vm.set_inspect_status(format!("Checking deployment channel '{ch}'...").into());
        let weak_bg = a.as_weak();
        thread::spawn(move || {
            let (ok, status) = match install::probe_channel_status(&ch) {
                Ok(msg) => (true, msg),
                Err(err) => (false, err),
            };
            let _ = weak_bg.upgrade_in_event_loop(move |app| {
                let vm = app.global::<VersionsManager>();
                vm.set_inspect_busy(false);
                vm.set_inspect_ok(ok);
                vm.set_inspect_status(status.into());
            });
        });
    });

    let weak = app.as_weak();
    vm.on_close(move || {
        if let Some(a) = weak.upgrade() {
            let vm = a.global::<VersionsManager>();
            vm.set_open(false);
            vm.set_error_text("".into());
            vm.set_inspect_status("".into());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    fn temp_root(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "muttstrap-vp-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn seed_install(dir: &Path, marker: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("marker.txt"), marker).unwrap();
    }

    #[test]
    fn park_and_rename_switches_profiles_and_preserves_contents() {
        let root = temp_root("switch");
        let versions = root.join("version");
        let parked = root.join("ParkedVersions");
        let state_file = root.join("version-profiles.json");

        let mut state = ProfilesState {
            active_profile_id: "profile-a".into(),
            active_install_profile_id: "profile-a".into(),
            active_install_version_guid: "version-aaaa1111".into(),
            profiles: vec![
                VersionProfile {
                    id: "profile-a".into(),
                    name: "Profile A".into(),
                    pinned_version_guid: Some("version-aaaa1111".into()),
                    installed_version_guid: Some("version-aaaa1111".into()),
                    channel: "LIVE".into(),
                },
                VersionProfile {
                    id: "profile-b".into(),
                    name: "Profile B".into(),
                    pinned_version_guid: Some("version-bbbb2222".into()),
                    installed_version_guid: Some("version-bbbb2222".into()),
                    channel: "LIVE".into(),
                },
            ],
        };

        seed_install(&versions.join("version-aaaa1111"), "build-A");
        seed_install(&parked.join("profile-profile-b"), "build-B");

        // Profile A -> Profile B: parks A into ParkedVersions\profile-profile-a, unparks B into version\version-bbbb2222
        let active_b = ensure_active_and_save(&mut state, &state_file, &versions, &parked, "profile-b", "version-bbbb2222");
        assert_eq!(active_b, versions.join("version-bbbb2222"));
        assert_eq!(fs::read_to_string(active_b.join("marker.txt")).unwrap(), "build-B");
        assert!(!versions.join("version-aaaa1111").exists(), "A must be parked out of version\\");
        assert_eq!(
            fs::read_to_string(parked.join("profile-profile-a").join("marker.txt")).unwrap(),
            "build-A"
        );
        assert!(!parked.join("profile-profile-b").exists(), "B must be moved out of ParkedVersions\\");
        assert_eq!(state.active_install_profile_id, "profile-b");
        assert_eq!(state.active_install_version_guid, "version-bbbb2222");
        assert!(!win::reparse::is_reparse_point(&active_b), "must be a real directory, never a junction");

        // Persisted state round-trip check
        let reloaded = ProfilesState::load(&state_file);
        assert_eq!(reloaded.active_install_profile_id, "profile-b");
        assert_eq!(reloaded.active_install_version_guid, "version-bbbb2222");

        // Fast path on repeat call
        let again = ensure_active(&mut state, &versions, &parked, "profile-b", "version-bbbb2222");
        assert_eq!(again, versions.join("version-bbbb2222"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn exploitstrap_regression_parks_outgoing_even_when_incoming_hash_not_on_disk() {
        let root = temp_root("regression");
        let versions = root.join("version");
        let parked = root.join("ParkedVersions");

        // Profile A is active on disk; Profile B is pinned to a brand-new hash not on disk yet.
        let mut state = ProfilesState {
            active_profile_id: "live-builtin".into(),
            active_install_profile_id: "live-builtin".into(),
            active_install_version_guid: "version-aaaa1111".into(),
            profiles: vec![
                VersionProfile {
                    id: "live-builtin".into(),
                    name: "Latest (LIVE)".into(),
                    pinned_version_guid: None,
                    installed_version_guid: Some("version-aaaa1111".into()),
                    channel: "LIVE".into(),
                },
                VersionProfile {
                    id: "pinned-b".into(),
                    name: "Pinned B".into(),
                    pinned_version_guid: Some("version-bbbb2222".into()),
                    installed_version_guid: None,
                    channel: "LIVE".into(),
                },
            ],
        };
        seed_install(&versions.join("version-aaaa1111"), "live-A-files");

        // Switch to B whose hash `version-bbbb2222` is NOT on disk and has NO parked dir yet.
        let active_b = ensure_active(&mut state, &versions, &parked, "pinned-b", "version-bbbb2222");
        assert_eq!(active_b, versions.join("version-bbbb2222"));
        assert!(active_b.is_dir(), "empty dir created for downloader");
        // Critical regression invariant: A MUST have been parked by recorded state!
        assert!(!versions.join("version-aaaa1111").exists(), "outgoing A must not remain in version\\");
        assert_eq!(
            fs::read_to_string(parked.join("profile-live-builtin").join("marker.txt")).unwrap(),
            "live-A-files"
        );
        assert_eq!(state.active_install_profile_id, "pinned-b");
        assert_eq!(state.active_install_version_guid, "version-bbbb2222");

        // Also verify switching when the recorded active hash was manually deleted from disk still cleanly unparks incoming.
        fs::remove_dir_all(&active_b).unwrap();
        let active_a = ensure_active(&mut state, &versions, &parked, "live-builtin", "version-aaaa1111");
        assert_eq!(active_a, versions.join("version-aaaa1111"));
        assert_eq!(fs::read_to_string(active_a.join("marker.txt")).unwrap(), "live-A-files");
        assert_eq!(state.active_install_profile_id, "live-builtin");

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn locked_active_dir_backs_off_to_incoming_parked_dir() {
        let root = temp_root("lockbackoff");
        let versions = root.join("version");
        let parked = root.join("ParkedVersions");

        let mut state = ProfilesState {
            active_profile_id: "profile-a".into(),
            active_install_profile_id: "profile-a".into(),
            active_install_version_guid: "version-aaaa1111".into(),
            profiles: vec![
                VersionProfile {
                    id: "profile-a".into(),
                    name: "A".into(),
                    pinned_version_guid: Some("version-aaaa1111".into()),
                    installed_version_guid: Some("version-aaaa1111".into()),
                    channel: "LIVE".into(),
                },
                VersionProfile {
                    id: "profile-b".into(),
                    name: "B".into(),
                    pinned_version_guid: Some("version-aaaa1111".into()),
                    installed_version_guid: Some("version-aaaa1111".into()),
                    channel: "LIVE".into(),
                },
            ],
        };
        let dir_a = versions.join("version-aaaa1111");
        seed_install(&dir_a, "running-A");
        seed_install(&parked.join("profile-profile-b"), "parked-B");

        // Hold an open file handle inside `dir_a` (simulating a running Roblox client on Windows NTFS).
        let lock_file = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir_a.join("marker.txt"))
            .unwrap();

        let chosen = ensure_active(&mut state, &versions, &parked, "profile-b", "version-aaaa1111");
        assert_eq!(
            chosen,
            parked.join("profile-profile-b"),
            "must back off to incoming profile's own parked directory"
        );
        // Active owner state and running dir must stay intact!
        assert_eq!(state.active_install_profile_id, "profile-a");
        assert!(dir_a.is_dir());

        drop(lock_file);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn collision_sets_duplicate_aside_as_dot_stale() {
        let root = temp_root("collision");
        let versions = root.join("version");
        let parked = root.join("ParkedVersions");

        let mut state = ProfilesState {
            active_profile_id: "profile-a".into(),
            active_install_profile_id: "profile-a".into(),
            active_install_version_guid: "version-aaaa1111".into(),
            profiles: vec![
                VersionProfile {
                    id: "profile-a".into(),
                    name: "A".into(),
                    pinned_version_guid: Some("version-aaaa1111".into()),
                    installed_version_guid: Some("version-aaaa1111".into()),
                    channel: "LIVE".into(),
                },
                VersionProfile {
                    id: "profile-b".into(),
                    name: "B".into(),
                    pinned_version_guid: Some("version-bbbb2222".into()),
                    installed_version_guid: None,
                    channel: "LIVE".into(),
                },
            ],
        };

        // Both active A AND an existing parked duplicate for A exist!
        seed_install(&versions.join("version-aaaa1111"), "live-A");
        seed_install(&parked.join("profile-profile-a"), "older-duplicate-A");

        let active_b = ensure_active(&mut state, &versions, &parked, "profile-b", "version-bbbb2222");
        assert_eq!(active_b, versions.join("version-bbbb2222"));

        // Live A moved into ParkedVersions\profile-profile-a
        assert_eq!(
            fs::read_to_string(parked.join("profile-profile-a").join("marker.txt")).unwrap(),
            "live-A"
        );
        // Older duplicate preserved under ParkedVersions\.stale-profile-profile-a-*
        let stale_dirs: Vec<_> = fs::read_dir(&parked)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| dir_name_str(p).starts_with(".stale-profile-profile-a-"))
            .collect();
        assert_eq!(stale_dirs.len(), 1, "duplicate must be set aside to .stale-*");
        assert_eq!(
            fs::read_to_string(stale_dirs[0].join("marker.txt")).unwrap(),
            "older-duplicate-A"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn migrate_legacy_parked_installs_moves_profile_and_stale_dirs() {
        let root = temp_root("migrate");
        let versions = root.join("version");
        let parked = root.join("ParkedVersions");

        seed_install(&versions.join("version-aaaa1111"), "active");
        seed_install(&versions.join("profile-old"), "legacy-profile");
        seed_install(&versions.join(".stale-prev-20260101T000000Z"), "legacy-stale");

        migrate_legacy_parked_installs(&versions, &parked);

        assert!(versions.join("version-aaaa1111").is_dir(), "active build stays in version\\");
        assert!(!versions.join("profile-old").exists());
        assert!(!versions.join(".stale-prev-20260101T000000Z").exists());
        assert_eq!(
            fs::read_to_string(parked.join("profile-old").join("marker.txt")).unwrap(),
            "legacy-profile"
        );
        assert_eq!(
            fs::read_to_string(parked.join(".stale-prev-20260101T000000Z").join("marker.txt")).unwrap(),
            "legacy-stale"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn per_profile_fastflags_migrate_once_and_override_does_not_mutate_active() {
        let root = temp_root("ffprofiles");
        let global_ff = root.join("fastflags.json");
        fs::write(&global_ff, r#"{"FFlagGlobal":"True"}"#).unwrap();

        // First call copies global fastflags.json -> FastFlagProfiles\live-builtin.json
        migrate_global_flags_if_needed(&root, LIVE_BUILTIN_PROFILE_ID);
        let live_path = profile_flags_path(&root, LIVE_BUILTIN_PROFILE_ID).unwrap();
        assert_eq!(fs::read_to_string(&live_path).unwrap(), r#"{"FFlagGlobal":"True"}"#);

        // Modify global file and call migrate again: MUST be a no-op since FastFlagProfiles has a .json file!
        fs::write(&global_ff, r#"{"FFlagModifiedLater":"True"}"#).unwrap();
        migrate_global_flags_if_needed(&root, LIVE_BUILTIN_PROFILE_ID);
        assert_eq!(fs::read_to_string(&live_path).unwrap(), r#"{"FFlagGlobal":"True"}"#);

        // Save distinct flags for override profile `pinned-x`
        save_profile_flags(&root, "pinned-x", r#"{"FFlagPinnedOnly":"True"}"#).unwrap();

        let mut state = ProfilesState::default();
        state
            .upsert_profile(VersionProfile {
                id: "pinned-x".into(),
                name: "Pinned X".into(),
                pinned_version_guid: Some("version-12345678".into()),
                installed_version_guid: None,
                channel: "LIVE".into(),
            })
            .unwrap();
        assert_eq!(state.active_profile_id, LIVE_BUILTIN_PROFILE_ID);

        // Simulate `-versionprofile pinned-x` CLI override
        let args = vec!["-versionprofile".into(), "pinned-x".into()];
        let ov = parse_version_profile_arg(&args);
        assert_eq!(ov.as_deref(), Some("pinned-x"));

        let resolved = state.resolve_profile(ov.as_deref()).unwrap();
        assert_eq!(resolved.id, "pinned-x");
        assert_eq!(load_profile_flags(&root, &resolved.id), r#"{"FFlagPinnedOnly":"True"}"#);
        // Global activeProfileId must remain untouched!
        assert_eq!(state.active_profile_id, LIVE_BUILTIN_PROFILE_ID);

        // Absent profile file returns "{}"
        assert_eq!(load_profile_flags(&root, "fresh-profile"), "{}");

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn profile_id_validation_and_arg_parsing() {
        assert!(is_valid_profile_id("live-builtin"));
        assert!(is_valid_profile_id("My_Profile_01"));
        assert!(!is_valid_profile_id(""));
        assert!(!is_valid_profile_id("../escape"));
        assert!(!is_valid_profile_id("a b"));
        assert!(!is_valid_profile_id(&"a".repeat(49)));

        assert_eq!(
            parse_version_profile_arg(&["-versionprofile=custom-1".into()]).as_deref(),
            Some("custom-1")
        );
        assert_eq!(
            parse_version_profile_arg(&["--versionprofile".into(), "\"p_2\"".into()]).as_deref(),
            Some("p_2")
        );
        assert_eq!(parse_version_profile_arg(&["--no-installer".into()]), None);
    }

    #[test]
    fn versions_dialog_ui_callbacks_roundtrip() {
        use slint::Model;
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let dir = temp_root("ui-wire");
        wire_with_dir(&app, dir.clone());
        let vm = app.global::<VersionsManager>();

        assert_eq!(vm.get_profiles().row_count(), 1);
        assert_eq!(vm.get_active_profile_id(), LIVE_BUILTIN_PROFILE_ID);

        // Reject invalid hash synchronously
        assert!(!vm.invoke_add_profile("Bad Pin".into(), "version-../x".into()).is_empty());

        // Add valid pinned profile
        assert_eq!(vm.invoke_add_profile("Tournament Pin".into(), "version-1a2b3c4d5e6f7a8b".into()), "");
        assert_eq!(vm.get_profiles().row_count(), 2);

        // Select and delete
        vm.invoke_select_profile("tournament-pin".into());
        assert_eq!(vm.get_active_profile_id(), "tournament-pin");
        vm.invoke_delete_profile("tournament-pin".into());
        assert_eq!(vm.get_profiles().row_count(), 1);
        assert_eq!(vm.get_active_profile_id(), LIVE_BUILTIN_PROFILE_ID);

        // Inspect rejects bad hash without hitting network
        vm.invoke_inspect_hash("version-../evil".into());
        assert!(!vm.get_inspect_ok());
        assert!(vm.get_inspect_status().contains("Invalid"));

        vm.invoke_close();
        assert!(!vm.get_open());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn expanded_channels_validate_and_normalize() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let dir = temp_root("channels");
        wire_with_dir(&app, dir.clone());
        let vm = app.global::<VersionsManager>();

        assert_eq!(install::KNOWN_CHANNELS.len(), 9);
        for ch in install::KNOWN_CHANNELS {
            assert_eq!(install::normalize_channel(ch), ch);
        }
        assert_eq!(install::normalize_channel("zlive2"), "zlive2");
        assert_eq!(install::normalize_channel("zavatarteam"), "zavatarteam");
        assert_eq!(install::normalize_channel("bad/channel"), "LIVE");

        vm.set_new_channel("zcanary1".into());
        assert_eq!(vm.invoke_add_profile("Canary Test".into(), "".into()), "");
        let st = ProfilesState::load(&state_path(&dir));
        let added = st.profiles.iter().find(|p| p.name == "Canary Test").unwrap();
        assert_eq!(added.channel, "zcanary1");
        fs::remove_dir_all(&dir).unwrap();
    }
}
