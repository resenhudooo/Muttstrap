//! Automatic & Selective Multi-Bootstrapper Importer.
//! Supports Bloxstrap, Fishstrap, Voidstrap, Froststrap, MasterStrap, ExploitStrap, FFM/RFM,
//! and Custom directories/JSON files with category checkboxes and Merge/Overwrite/Replace modes.
//! Never inspects local project dev directories; strips `*SenderRate*` and `FPS_FLAGS`; snapshots before `Replace`.

use crate::flag_editor;
use crate::integrations::{self, CustomIntegration, Integrations};
use crate::log;
use crate::scrubber;
use crate::settings::{self, Settings};
use crate::{cleanup, prefs, privacy, AppWindow, ImportSourceItem, SettingsBridge};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use slint::ComponentHandle;
use std::collections::BTreeMap;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MUTTSTRAP_ACCOUNT_ENTROPY: &[u8] = b"Muttstrap.Accounts.v1";
pub const EXPLOITSTRAP_ACCOUNT_ENTROPY: &[u8] = b"ExploitStrap.Accounts.v1";

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

static BACKUP_SEQ: AtomicU64 = AtomicU64::new(0);

const FPS_FLAGS: [&str; 6] = [
    "TaskSchedulerTargetFps",
    "DFIntTaskSchedulerTargetFps",
    "TaskSchedulerLimitTargetFpsTo2402",
    "FFlagTaskSchedulerLimitTargetFpsTo2402",
    "FFlagGameBasicSettingsFramerateCap",
    "FFlagGameBasicSettingsFramerateCap5",
];

const EXPLICIT_FORBIDDEN_FLAGS: [&str; 7] = [
    "DFIntDataSenderRate",
    "DataSenderRate",
    "DFIntS2PhysicsSenderRate",
    "S2PhysicsSenderRate",
    "DFIntC2PhysicsSenderRate",
    "C2PhysicsSenderRate",
    "NetworkSendRate",
];

const FORBIDDEN_MOD_EXACT: [&str; 4] = [
    "clientsettings\\clientappsettings.json",
    "appsettings.xml",
    "readme.txt",
    ".legacy-mods-migrated",
];

const FORBIDDEN_MOD_EXTS: [&str; 5] = [".exe", ".dll", ".lock", ".mesh", ".bak"];

const MASTERSTRAP_SAFE_SETTINGS_KEYS: [&str; 21] = [
    "allowManageFastFlags",
    "forceLiveClientChannelEnabled",
    "isProtocolInterceptionEnabled",
    "multiInstanceEnabled",
    "backgroundFpsLimiterEnabled",
    "unlock240GlobalFpsRequested",
    "unlock240GlobalFpsExplicitlySaved",
    "unlock240FpsMode",
    "fpsCounter",
    "renderingSettings",
    "fastFlagSettings",
    "locale",
    "displayLanguage",
    "activityLogFullModeEnabled",
    "desktopShortcutEnabled",
    "startMenuShortcutEnabled",
    "launchRobloxShortcutEnabled",
    "noTextureEnabled",
    "noTextureMode",
    "enablePrivacyMode",
    "enableStreamMode",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SourceKind {
    Bloxstrap,
    Fishstrap,
    Voidstrap,
    Froststrap,
    MasterStrap,
    ExploitStrap,
    FfmRfm,
    Custom,
}

impl SourceKind {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Bloxstrap => "Bloxstrap",
            Self::Fishstrap => "Fishstrap",
            Self::Voidstrap => "Voidstrap",
            Self::Froststrap => "Froststrap",
            Self::MasterStrap => "MasterStrap",
            Self::ExploitStrap => "ExploitStrap",
            Self::FfmRfm => "FFM / RFM",
            Self::Custom => "Custom",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportSelection {
    pub fast_flags: bool,
    pub mods: bool,
    pub settings_and_fps: bool,
    pub integrations: bool,
    pub version_profiles: bool,
    /// Opt-in only; always `false` by default.
    pub accounts: bool,
}

impl ImportSelection {
    /// Selects every available safe category while leaving `accounts` opt-in (`false`).
    pub fn safe_defaults(available: &Self) -> Self {
        Self {
            fast_flags: available.fast_flags,
            mods: available.mods,
            settings_and_fps: available.settings_and_fps,
            integrations: available.integrations,
            version_profiles: available.version_profiles,
            accounts: false,
        }
    }

    pub fn any(&self) -> bool {
        self.fast_flags
            || self.mods
            || self.settings_and_fps
            || self.integrations
            || self.version_profiles
            || self.accounts
    }

    pub fn summary_labels(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.fast_flags {
            out.push("FastFlags");
        }
        if self.mods {
            out.push("Mods");
        }
        if self.settings_and_fps {
            out.push("Settings/FPS");
        }
        if self.integrations {
            out.push("Integrations");
        }
        if self.version_profiles {
            out.push("Version Profiles");
        }
        if self.accounts {
            out.push("Accounts");
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportMode {
    Merge,
    Overwrite,
    Replace,
}

impl ImportMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "Merge",
            Self::Overwrite => "Overwrite",
            Self::Replace => "Replace",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedSource {
    pub kind: SourceKind,
    pub label: String,
    pub root: PathBuf,
    pub extra_root: Option<PathBuf>,
    pub available: ImportSelection,
    pub summary: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub source_label: String,
    pub mode: String,
    pub backup_dir: Option<PathBuf>,
    pub imported_flags: usize,
    pub stripped_flags: usize,
    pub imported_mods: usize,
    pub skipped_mods: usize,
    pub imported_settings: usize,
    pub imported_integrations: bool,
    pub imported_profiles: usize,
    pub imported_accounts: usize,
    pub warnings: Vec<String>,
}

impl ImportReport {
    pub fn format_summary(&self) -> String {
        let mut parts = Vec::new();
        if self.imported_flags > 0 || self.stripped_flags > 0 {
            parts.push(format!(
                "{} flag(s) ({} stripped)",
                self.imported_flags, self.stripped_flags
            ));
        }
        if self.imported_mods > 0 || self.skipped_mods > 0 {
            parts.push(format!(
                "{} mod file(s) ({} skipped)",
                self.imported_mods, self.skipped_mods
            ));
        }
        if self.imported_settings > 0 {
            parts.push(format!("{} setting(s)", self.imported_settings));
        }
        if self.imported_integrations {
            parts.push("integrations".into());
        }
        if self.imported_profiles > 0 {
            parts.push(format!("{} profile(s)", self.imported_profiles));
        }
        if self.imported_accounts > 0 {
            parts.push(format!("{} account(s)", self.imported_accounts));
        }
        let body = if parts.is_empty() {
            "no changes written".into()
        } else {
            parts.join(", ")
        };
        let mut msg = format!("Imported from {} [{}]: {body}.", self.source_label, self.mode);
        if let Some(bak) = &self.backup_dir {
            msg.push_str(&format!(" Snapshot saved to {}.", scrubber::scrub(&bak.display().to_string())));
        }
        if !self.warnings.is_empty() {
            msg.push_str(&format!(" Warnings: {}", self.warnings.join(" | ")));
        }
        msg
    }
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

/// Detects installed bootstrapper configs under parameterized `%LOCALAPPDATA%`, `%APPDATA%`, and optional `%USERPROFILE%`.
pub fn detect_sources_with_home(local_appdata: &Path, roaming_appdata: &Path, user_home: Option<&Path>) -> Vec<DetectedSource> {
    let mut found = Vec::new();
    if let Some(home) = user_home {
        let dot_ffm = home.join(".FFlagManager");
        if dot_ffm.is_dir() {
            if let Some(src) = probe_dir_source(SourceKind::FfmRfm, "FFM (.FFlagManager)", &dot_ffm, None) {
                found.push(src);
            }
        }
    }
    for src in detect_sources_in(local_appdata, roaming_appdata) {
        if !found.iter().any(|existing| existing.root.eq_ignore_ascii_case_path(&src.root)) {
            found.push(src);
        }
    }
    found
}

/// Detects installed bootstrapper configs under parameterized `%LOCALAPPDATA%` and `%APPDATA%` roots.
/// Never reads real `%APPDATA%` unless passed by the caller, and never inspects development directories.
pub fn detect_sources_in(local_appdata: &Path, roaming_appdata: &Path) -> Vec<DetectedSource> {
    let mut found = Vec::new();

    for (kind, folder) in [
        (SourceKind::Bloxstrap, "Bloxstrap"),
        (SourceKind::Fishstrap, "Fishstrap"),
        (SourceKind::Voidstrap, "Voidstrap"),
        (SourceKind::Froststrap, "Froststrap"),
    ] {
        let dir = local_appdata.join(folder);
        if let Some(src) = probe_dir_source(kind, kind.display_name(), &dir, None) {
            found.push(src);
        }
    }

    let ms_roaming = roaming_appdata.join("Masterstrap");
    let ms_local = local_appdata.join("Masterstrap");
    if ms_roaming.is_dir() {
        let extra = ms_local.is_dir().then_some(ms_local);
        if let Some(src) = probe_dir_source(SourceKind::MasterStrap, "MasterStrap", &ms_roaming, extra) {
            found.push(src);
        }
    } else if ms_local.is_dir() {
        if let Some(src) = probe_dir_source(SourceKind::MasterStrap, "MasterStrap", &ms_local, None) {
            found.push(src);
        }
    }

    let es_primary = local_appdata.join("ExploitStrap");
    let es_alt = local_appdata.join("MrExStrap");
    if es_primary.is_dir() {
        let extra = es_alt.is_dir().then_some(es_alt);
        if let Some(src) = probe_dir_source(SourceKind::ExploitStrap, "ExploitStrap", &es_primary, extra) {
            found.push(src);
        }
    } else if es_alt.is_dir() {
        if let Some(src) = probe_dir_source(SourceKind::ExploitStrap, "ExploitStrap (MrExStrap)", &es_alt, None) {
            found.push(src);
        }
    }

    for (label, candidate) in [
        ("FFM (RobloxFastFlagManager)", roaming_appdata.join("RobloxFastFlagManager")),
        ("FFM (Local\\FFM)", local_appdata.join("FFM")),
        ("RFM (Roaming\\RFM)", roaming_appdata.join("RFM")),
    ] {
        if candidate.is_dir() {
            if let Some(src) = probe_dir_source(SourceKind::FfmRfm, label, &candidate, None) {
                found.push(src);
            }
        }
    }

    found
}

/// Detects importable categories from a user-selected directory or `.json` file.
pub fn detect_custom_source(path: &Path) -> Option<DetectedSource> {
    if path.is_file() {
        let ext_ok = path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("json"));
        if !ext_ok {
            return None;
        }
        let obj = read_json_object(path)?;
        let fname = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("custom.json")
            .to_ascii_lowercase();
        let mut avail = ImportSelection::default();
        if fname == "integrations.json" {
            avail.integrations = true;
        } else if fname == "accounts.json" {
            avail.accounts = true;
        } else if fname == "settings.json" || is_bootstrapper_settings_object(&obj) {
            avail.settings_and_fps = true;
            if has_integration_fields_in_settings(&obj) {
                avail.integrations = true;
            }
            if has_version_profiles_in_settings(&obj) {
                avail.version_profiles = true;
            }
        } else {
            avail.fast_flags = true;
        }
        if !avail.any() {
            return None;
        }
        let summary = avail.summary_labels().join(", ");
        return Some(DetectedSource {
            kind: SourceKind::Custom,
            label: format!(
                "Custom ({})",
                path.file_name().map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned())
            ),
            root: path.to_path_buf(),
            extra_root: None,
            available: avail,
            summary,
        });
    }
    if path.is_dir() {
        let label = path
            .file_name()
            .map(|n| format!("Custom ({})", n.to_string_lossy()))
            .unwrap_or_else(|| "Custom".into());
        return probe_dir_source(SourceKind::Custom, &label, path, None);
    }
    None
}

/// Returns detected sources on first run (`settings.json` absent), else an empty list.
pub fn should_offer_first_run_with_home(
    muttstrap_app_dir: &Path,
    local_appdata: &Path,
    roaming_appdata: &Path,
    user_home: Option<&Path>,
) -> Vec<DetectedSource> {
    if muttstrap_app_dir.join("settings.json").exists() {
        return Vec::new();
    }
    detect_sources_with_home(local_appdata, roaming_appdata, user_home)
}

/// Returns detected sources on first run (`settings.json` absent), else an empty list.
#[cfg(test)]
pub fn should_offer_first_run(
    muttstrap_app_dir: &Path,
    local_appdata: &Path,
    roaming_appdata: &Path,
) -> Vec<DetectedSource> {
    should_offer_first_run_with_home(muttstrap_app_dir, local_appdata, roaming_appdata, None)
}

pub fn detect_sources_env() -> Vec<DetectedSource> {
    let local = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_default();
    let roaming = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_default();
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    detect_sources_with_home(&local, &roaming, home.as_deref())
}

fn probe_dir_source(
    kind: SourceKind,
    label: &str,
    root: &Path,
    extra_root: Option<PathBuf>,
) -> Option<DetectedSource> {
    if !root.is_dir() {
        return None;
    }
    let mut avail = ImportSelection::default();
    let roots: Vec<&Path> = std::iter::once(root).chain(extra_root.as_deref()).collect();

    for r in &roots {
        if !find_flag_files_for(kind, r).is_empty()
            || (kind == SourceKind::FfmRfm
                && (find_ci_file(r, "user_flags.json").is_some() || find_ci_file(r, "presets.json").is_some()))
        {
            avail.fast_flags = true;
        }
        if has_importable_mods_in(r) {
            avail.mods = true;
        }
        if let Some(settings_path) = find_ci_file(r, "settings.json") {
            if let Some(obj) = read_json_object(&settings_path) {
                avail.settings_and_fps = true;
                if has_integration_fields_in_settings(&obj) {
                    avail.integrations = true;
                }
                if has_version_profiles_in_settings(&obj) {
                    avail.version_profiles = true;
                }
            }
        }
        if find_ci_file(r, "integrations.json").is_some() {
            avail.integrations = true;
        }
        if find_ci_dir(r, "FastFlagProfiles").is_some_and(|d| has_json_files(&d))
            || find_ci_file(r, "version-profiles.json").is_some()
        {
            avail.version_profiles = true;
        }
        if find_ci_file(r, "accounts.json").is_some() {
            avail.accounts = true;
        }
    }

    if !avail.any() {
        return None;
    }

    let summary = avail.summary_labels().join(", ");
    Some(DetectedSource {
        kind,
        label: label.to_owned(),
        root: root.to_path_buf(),
        extra_root,
        available: avail,
        summary,
    })
}

fn find_ci_file(dir: &Path, name: &str) -> Option<PathBuf> {
    let direct = dir.join(name);
    if direct.is_file() {
        return Some(direct);
    }
    let Ok(entries) = fs::read_dir(dir) else { return None };
    entries.flatten().find_map(|e| {
        let p = e.path();
        (p.is_file()
            && p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(name)))
        .then_some(p)
    })
}

fn find_ci_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    let direct = dir.join(name);
    if direct.is_dir() {
        return Some(direct);
    }
    let Ok(entries) = fs::read_dir(dir) else { return None };
    entries.flatten().find_map(|e| {
        let p = e.path();
        (p.is_dir()
            && p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(name)))
        .then_some(p)
    })
}

fn has_json_files(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else { return false };
    entries.flatten().any(|e| {
        let p = e.path();
        p.is_file()
            && p.extension()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("json"))
    })
}

fn mods_roots(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for name in ["Modifications", "Mods"] {
        if let Some(d) = find_ci_dir(root, name) {
            out.push(d);
        }
    }
    out
}

fn has_importable_mods_in(root: &Path) -> bool {
    mods_roots(root)
        .into_iter()
        .any(|d| !collect_safe_mod_files(&d).0.is_empty())
}

pub(crate) fn find_flag_files_for(kind: SourceKind, root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if p.is_file() && !files.iter().any(|x: &PathBuf| x.eq_ignore_ascii_case_path(&p)) {
            files.push(p);
        }
    };

    if let Some(mods) = find_ci_dir(root, "Modifications") {
        if let Some(cs) = find_ci_dir(&mods, "ClientSettings") {
            if let Some(f) = find_ci_file(&cs, "ClientAppSettings.json") {
                push_unique(f);
            }
        }
    }
    for name in ["fastflags.json", "SavedFlags.json", "ClientAppSettings.json", "flags.json"] {
        if let Some(f) = find_ci_file(root, name) {
            push_unique(f);
        }
    }
    if let Some(ffp) = find_ci_dir(root, "FastFlagProfiles") {
        if let Ok(entries) = fs::read_dir(&ffp) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_file()
                    && p.extension()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| s.eq_ignore_ascii_case("json"))
                {
                    push_unique(p);
                }
            }
        }
    }
    if matches!(kind, SourceKind::FfmRfm | SourceKind::Custom) {
        if let Some(presets) = find_ci_dir(root, "presets") {
            if let Ok(entries) = fs::read_dir(&presets) {
                for e in entries.flatten() {
                    let p = e.path();
                    if p.is_file()
                        && p.extension()
                            .and_then(|s| s.to_str())
                            .is_some_and(|s| s.eq_ignore_ascii_case("json"))
                    {
                        push_unique(p);
                    }
                }
            }
        }
        if kind == SourceKind::FfmRfm {
            if let Ok(entries) = fs::read_dir(root) {
                for e in entries.flatten() {
                    let p = e.path();
                    if !p.is_file()
                        || !p
                            .extension()
                            .and_then(|s| s.to_str())
                            .is_some_and(|s| s.eq_ignore_ascii_case("json"))
                    {
                        continue;
                    }
                    let fname = p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if matches!(
                        fname.as_str(),
                        "settings.json"
                            | "accounts.json"
                            | "integrations.json"
                            | "user_flags.json"
                            | "presets.json"
                            | "flag_defaults.json"
                            | "fflags_history.json"
                            | "known_flags.json"
                    ) || fname.starts_with("offsets_cache")
                    {
                        continue;
                    }
                    if let Some(obj) = read_json_object(&p) {
                        if !is_bootstrapper_settings_object(&obj) && obj.values().any(|v| !v.is_object() && !v.is_array()) {
                            push_unique(p);
                        }
                    }
                }
            }
        }
    }
    files
}

trait PathEqIgnoreCase {
    fn eq_ignore_ascii_case_path(&self, other: &Path) -> bool;
}

impl PathEqIgnoreCase for PathBuf {
    fn eq_ignore_ascii_case_path(&self, other: &Path) -> bool {
        self.to_string_lossy()
            .eq_ignore_ascii_case(&other.to_string_lossy())
    }
}

fn read_json_object(path: &Path) -> Option<Map<String, Value>> {
    let bytes = fs::read(path).ok()?;
    let b = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    match serde_json::from_slice::<Value>(b).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

fn is_bootstrapper_settings_object(obj: &Map<String, Value>) -> bool {
    const MARKERS: [&str; 9] = [
        "UseFastFlagManager",
        "BootstrapperStyle",
        "MultiInstanceEnabled",
        "EnablePrivacyMode",
        "EnableActivityTracking",
        "allowManageFastFlags",
        "forceLiveClientChannelEnabled",
        "isProtocolInterceptionEnabled",
        "VersionProfiles",
    ];
    MARKERS.iter().any(|k| obj.contains_key(*k))
}

fn has_integration_fields_in_settings(obj: &Map<String, Value>) -> bool {
    const KEYS: [&str; 6] = [
        "EnableActivityTracking",
        "UseDiscordRichPresence",
        "ShowServerDetails",
        "UseDisableAppPatch",
        "ShowAccountOnRichPresence",
        "CustomIntegrations",
    ];
    KEYS.iter().any(|k| obj.contains_key(*k))
}

fn has_version_profiles_in_settings(obj: &Map<String, Value>) -> bool {
    obj.get("VersionProfiles")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
        || (obj.get("UseCustomVersion").and_then(Value::as_bool) == Some(true)
            && obj
                .get("CustomVersionGuid")
                .and_then(Value::as_str)
                .is_some_and(is_valid_version_guid))
}

pub fn is_valid_version_guid(s: &str) -> bool {
    s.strip_prefix("version-").is_some_and(|h| {
        (8..=32).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

fn sanitize_profile_id(raw: &str, fallback_idx: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(48)
        .collect();
    if cleaned.is_empty() {
        format!("imported-{fallback_idx}")
    } else {
        cleaned
    }
}

/// Returns true if `name` is one of the forbidden `*SenderRate*` or `FPS_FLAGS` flags.
pub fn is_forbidden_imported_flag(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.contains("senderrate") {
        return true;
    }
    if EXPLICIT_FORBIDDEN_FLAGS
        .iter()
        .any(|f| f.eq_ignore_ascii_case(name))
    {
        return true;
    }
    FPS_FLAGS.iter().any(|f| f.eq_ignore_ascii_case(name))
}

/// Sanitizes an imported flag map: validates flag names, coerces scalar JSON values Bloxstrap-style,
/// and strips all `*SenderRate*` and `FPS_FLAGS`. Returns `(kept_list, stripped_count)`.
pub fn sanitize_imported_flags(raw: &Map<String, Value>) -> (flag_editor::List, usize) {
    let mut list = flag_editor::List::new();
    let mut stripped = 0usize;
    for (k, v) in raw {
        let name = k.trim();
        if name.is_empty() || flag_editor::validate_name(name).is_err() {
            stripped += 1;
            continue;
        }
        if is_forbidden_imported_flag(name) {
            stripped += 1;
            continue;
        }
        let text = match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(true) => "True".into(),
            Value::Bool(false) => "False".into(),
            _ => continue,
        };
        if text.is_empty() {
            continue;
        }
        flag_editor::upsert(&mut list, name, &text);
    }
    (list, stripped)
}

/// Checks whether a relative mod path (e.g. `content\fonts\my.ttf`) is safe to import.
pub fn is_safe_mod_rel_path(rel: &Path) -> bool {
    if rel.as_os_str().is_empty() || rel.is_absolute() {
        return false;
    }
    let mut segs = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => segs.push(s.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return false,
        }
    }
    if segs.is_empty() {
        return false;
    }
    let normalized = segs.join("\\").to_ascii_lowercase();
    if FORBIDDEN_MOD_EXACT.iter().any(|f| normalized == *f) {
        return false;
    }
    if FORBIDDEN_MOD_EXTS.iter().any(|ext| normalized.ends_with(ext)) {
        return false;
    }
    true
}

fn collect_safe_mod_files(mods_root: &Path) -> (Vec<(PathBuf, PathBuf)>, usize) {
    let mut safe = Vec::new();
    let mut skipped = 0usize;
    let Ok(root_meta) = fs::symlink_metadata(mods_root) else {
        return (safe, skipped);
    };
    if !root_meta.is_dir() || is_reparse_or_symlink(&root_meta) {
        return (safe, skipped);
    }
    let mut stack = vec![mods_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                skipped += 1;
                continue;
            };
            if is_reparse_or_symlink(&meta) {
                skipped += 1;
                continue;
            }
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file() {
                let Ok(rel) = p.strip_prefix(mods_root) else {
                    skipped += 1;
                    continue;
                };
                if is_safe_mod_rel_path(rel) {
                    let rel_owned = rel.to_path_buf();
                    safe.push((p, rel_owned));
                } else {
                    skipped += 1;
                }
            }
        }
    }
    (safe, skipped)
}

/// DPAPI codec trait so unit tests can either run real Win32 DPAPI or inject a deterministic mock.
pub trait DpapiCodec {
    fn protect(&self, plaintext: &[u8], entropy: Option<&[u8]>) -> Result<String, String>;
    fn unprotect(&self, b64: &str, entropy: Option<&[u8]>) -> Result<Vec<u8>, String>;
}

pub struct Win32DpapiCodec;

impl DpapiCodec for Win32DpapiCodec {
    fn protect(&self, plaintext: &[u8], entropy: Option<&[u8]>) -> Result<String, String> {
        let protected = win32_dpapi_protect(plaintext, entropy)?;
        Ok(base64::engine::general_purpose::STANDARD.encode(protected))
    }

    fn unprotect(&self, b64: &str, entropy: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| format!("invalid base64: {e}"))?;
        win32_dpapi_unprotect(&raw, entropy)
    }
}

fn win32_dpapi_protect(plaintext: &[u8], entropy: Option<&[u8]>) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CRYPT_INTEGER_BLOB};

    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(plaintext.len()).map_err(|_| "payload too large".to_string())?,
        pbData: plaintext.as_ptr() as *mut u8,
    };
    let entropy_blob = entropy.map(|e| CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(e.len()).unwrap_or(0),
        pbData: e.as_ptr() as *mut u8,
    });
    let entropy_ptr = entropy_blob
        .as_ref()
        .map_or(std::ptr::null(), |b| b as *const CRYPT_INTEGER_BLOB);
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: input/entropy blobs point to live slices for the synchronous call; output buffer is
    // copied and released with LocalFree immediately afterwards.
    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            std::ptr::null(),
            entropy_ptr,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 || out_blob.pbData.is_null() {
        return Err("CryptProtectData failed".into());
    }
    // SAFETY: Win32 guarantees `out_blob.pbData` has `cbData` readable bytes allocated via LocalAlloc.
    let result = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) }.to_vec();
    unsafe { LocalFree(out_blob.pbData as *mut _) };
    Ok(result)
}

fn win32_dpapi_unprotect(ciphertext: &[u8], entropy: Option<&[u8]>) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CryptUnprotectData, CRYPT_INTEGER_BLOB};

    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(ciphertext.len()).map_err(|_| "payload too large".to_string())?,
        pbData: ciphertext.as_ptr() as *mut u8,
    };
    let entropy_blob = entropy.map(|e| CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(e.len()).unwrap_or(0),
        pbData: e.as_ptr() as *mut u8,
    });
    let entropy_ptr = entropy_blob
        .as_ref()
        .map_or(std::ptr::null(), |b| b as *const CRYPT_INTEGER_BLOB);
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: input/entropy blobs point to live slices for the synchronous call; output buffer is
    // copied and released with LocalFree immediately afterwards.
    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            std::ptr::null_mut(),
            entropy_ptr,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 || out_blob.pbData.is_null() {
        return Err("CryptUnprotectData failed".into());
    }
    // SAFETY: Win32 guarantees `out_blob.pbData` has `cbData` readable bytes allocated via LocalAlloc.
    let result = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) }.to_vec();
    unsafe { LocalFree(out_blob.pbData as *mut _) };
    Ok(result)
}

/// Executes the import into `dest_app_dir` (`%APPDATA%\Muttstrap` in production, temp dir in tests).
pub fn execute_import(
    source: &DetectedSource,
    selection: &ImportSelection,
    mode: ImportMode,
    dest_app_dir: &Path,
) -> Result<ImportReport, String> {
    execute_import_with_codec(source, selection, mode, dest_app_dir, &Win32DpapiCodec)
}

pub fn execute_import_with_codec(
    source: &DetectedSource,
    selection: &ImportSelection,
    mode: ImportMode,
    dest_app_dir: &Path,
    dpapi: &dyn DpapiCodec,
) -> Result<ImportReport, String> {
    if !selection.any() {
        return Err("Select at least one category to import.".into());
    }
    fs::create_dir_all(dest_app_dir)
        .map_err(|e| format!("Cannot create {}: {e}", dest_app_dir.display()))?;

    let mut report = ImportReport {
        source_label: source.label.clone(),
        mode: mode.as_str().into(),
        ..Default::default()
    };

    if mode == ImportMode::Replace {
        let backup_dir = create_replace_snapshot(dest_app_dir)?;
        report.backup_dir = Some(backup_dir);
    }

    if selection.fast_flags {
        import_fast_flags(source, mode, dest_app_dir, &mut report)?;
    }
    if selection.mods {
        import_mods(source, mode, dest_app_dir, &mut report)?;
    }
    if selection.settings_and_fps {
        import_settings_and_fps(source, mode, dest_app_dir, &mut report)?;
    }
    if selection.integrations {
        import_integrations(source, mode, dest_app_dir, &mut report)?;
    }
    if selection.version_profiles {
        import_version_profiles(source, mode, dest_app_dir, &mut report)?;
    }
    if selection.accounts {
        import_accounts(source, mode, dest_app_dir, dpapi, &mut report)?;
    }

    let summary = report.format_summary();
    log::line("Importer", &summary);
    Ok(report)
}

fn create_replace_snapshot(dest_app_dir: &Path) -> Result<PathBuf, String> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let seq = BACKUP_SEQ.fetch_add(1, Ordering::SeqCst);
    let mut backup_dir = dest_app_dir.join(format!("ImportBackup-{ts}"));
    if backup_dir.exists() {
        backup_dir = dest_app_dir.join(format!("ImportBackup-{ts}-{seq}"));
    }
    fs::create_dir_all(&backup_dir)
        .map_err(|e| format!("Cannot create backup folder {}: {e}", backup_dir.display()))?;

    for file_name in [
        "settings.json",
        "fastflags.json",
        "integrations.json",
        "version-profiles.json",
        "accounts.json",
        "mods-settings.json",
        "user-presets.json",
    ] {
        let src = dest_app_dir.join(file_name);
        if src.is_file() {
            fs::copy(&src, backup_dir.join(file_name))
                .map_err(|e| format!("Cannot snapshot {file_name}: {e}"))?;
        }
    }
    for dir_name in ["Mods", "FastFlagProfiles"] {
        let src_dir = dest_app_dir.join(dir_name);
        if src_dir.is_dir() {
            copy_dir_no_follow(&src_dir, &backup_dir.join(dir_name))?;
        }
    }
    Ok(backup_dir)
}

fn copy_dir_no_follow(src: &Path, dst: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(src).map_err(|e| e.to_string())?;
    if !meta.is_dir() || is_reparse_or_symlink(&meta) {
        return Ok(());
    }
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(src).map_err(|e| e.to_string())?.flatten() {
        let p = entry.path();
        let m = fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
        if is_reparse_or_symlink(&m) {
            continue;
        }
        let target = dst.join(entry.file_name());
        if m.is_dir() {
            copy_dir_no_follow(&p, &target)?;
        } else if m.is_file() {
            fs::copy(&p, &target).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn source_dirs(source: &DetectedSource) -> Vec<&Path> {
    if source.root.is_file() {
        vec![]
    } else {
        std::iter::once(source.root.as_path())
            .chain(source.extra_root.as_deref())
            .collect()
    }
}

fn import_fast_flags(
    source: &DetectedSource,
    mode: ImportMode,
    dest_app_dir: &Path,
    report: &mut ImportReport,
) -> Result<(), String> {
    let files = if source.root.is_file() {
        vec![source.root.clone()]
    } else {
        let mut all = Vec::new();
        for dir in source_dirs(source) {
            all.extend(find_flag_files_for(source.kind, dir));
        }
        all
    };

    let mut imported_raw = Map::new();
    for f in files {
        if let Some(obj) = read_json_object(&f) {
            for (k, v) in obj {
                imported_raw.insert(k, v);
            }
        }
    }
    // FFM's real user_flags.json (array format) and discrete presets.json -> user-presets.json
    if source.kind == SourceKind::FfmRfm && !source.root.is_file() {
        let user_presets_dest = dest_app_dir.join("user-presets.json");
        if mode == ImportMode::Replace && user_presets_dest.is_file() {
            let _ = fs::remove_file(&user_presets_dest);
        }
        for dir in source_dirs(source) {
            if let Some(uf) = find_ci_file(dir, "user_flags.json") {
                if let Ok(bytes) = fs::read(&uf) {
                    for entry in crate::ffm_bridge::parse_user_flags(&bytes) {
                        imported_raw.insert(entry.name, Value::String(entry.value));
                    }
                }
            }
            if let Some(pf) = find_ci_file(dir, "presets.json") {
                if let Ok(bytes) = fs::read(&pf) {
                    for preset in crate::ffm_bridge::parse_presets(&bytes) {
                        let up = crate::presets::UserPreset {
                            id: format!("ffm-{}", preset.id),
                            name: preset.name,
                            color: preset.color,
                            source: "ffm_import".into(),
                            created_at: preset.added_at,
                            flags: preset.flags,
                            ..Default::default()
                        };
                        if mode == ImportMode::Merge
                            && crate::presets::load_user_presets(&user_presets_dest)
                                .iter()
                                .any(|e| e.id.eq_ignore_ascii_case(&up.id))
                        {
                            continue;
                        }
                        let _ = crate::presets::save_user_preset(&user_presets_dest, up);
                    }
                }
            }
        }
    }
    let (sanitized, stripped) = sanitize_imported_flags(&imported_raw);
    report.stripped_flags += stripped;

    let dest_path = dest_app_dir.join("fastflags.json");
    let mut final_list = if mode == ImportMode::Replace {
        flag_editor::List::new()
    } else {
        match fs::read_to_string(&dest_path) {
            Ok(txt) => match flag_editor::parse_import(&txt) {
                Ok(existing) => existing,
                Err(_) => {
                    return Err("Existing fastflags.json is unreadable; refusing to overwrite.".into());
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => flag_editor::List::new(),
            Err(e) => return Err(format!("Cannot read fastflags.json: {e}")),
        }
    };

    let mut added_or_updated = 0usize;
    for (name, value) in sanitized {
        let exists = final_list.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name));
        match mode {
            ImportMode::Merge if exists => {}
            _ => {
                flag_editor::upsert(&mut final_list, &name, &value);
                added_or_updated += 1;
            }
        }
    }

    let json = flag_editor::to_json(&final_list);
    flag_editor::write_user_flags(&dest_path, &json, None)
        .map_err(|e| format!("Failed writing fastflags.json: {e}"))?;
    let active_id =
        crate::version_profiles::ProfilesState::load(&crate::version_profiles::state_path(dest_app_dir))
            .active_profile_id;
    let _ = crate::version_profiles::save_profile_flags(dest_app_dir, &active_id, &json);
    report.imported_flags = added_or_updated;
    Ok(())
}

fn import_mods(
    source: &DetectedSource,
    mode: ImportMode,
    dest_app_dir: &Path,
    report: &mut ImportReport,
) -> Result<(), String> {
    let dest_mods = dest_app_dir.join("Mods");
    if mode == ImportMode::Replace && dest_mods.exists() {
        fs::remove_dir_all(&dest_mods)
            .map_err(|e| format!("Cannot clear Mods directory during Replace: {e}"))?;
    }
    fs::create_dir_all(&dest_mods).map_err(|e| format!("Cannot create Mods folder: {e}"))?;

    for dir in source_dirs(source) {
        for mod_root in mods_roots(dir) {
            let (safe_files, skipped) = collect_safe_mod_files(&mod_root);
            report.skipped_mods += skipped;
            for (src_file, rel) in safe_files {
                let dst = dest_mods.join(&rel);
                if mode == ImportMode::Merge && dst.exists() {
                    continue;
                }
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                fs::copy(&src_file, &dst).map_err(|e| format!("Cannot copy mod {}: {e}", rel.display()))?;
                report.imported_mods += 1;
            }
        }
    }
    Ok(())
}

fn import_settings_and_fps(
    source: &DetectedSource,
    mode: ImportMode,
    dest_app_dir: &Path,
    report: &mut ImportReport,
) -> Result<(), String> {
    let mut mapped = Map::new();

    if source.root.is_file() {
        if let Some(obj) = read_json_object(&source.root) {
            map_settings_object(source.kind, &obj, &mut mapped);
        }
    } else {
        for dir in source_dirs(source) {
            if let Some(sp) = find_ci_file(dir, "settings.json") {
                if let Some(obj) = read_json_object(&sp) {
                    map_settings_object(source.kind, &obj, &mut mapped);
                }
            }
            // Extract FPS limit from ClientAppSettings.json if not already provided by Settings.json
            if !mapped.contains_key("unlock240GlobalFpsRequested") {
                for ff in find_flag_files_for(source.kind, dir) {
                    if let Some(obj) = read_json_object(&ff) {
                        if let Some(fps) = extract_fps_from_flags(&obj) {
                            mapped.insert("unlock240GlobalFpsRequested".into(), Value::from(fps));
                            mapped.insert("unlock240GlobalFpsExplicitlySaved".into(), Value::Bool(true));
                            break;
                        }
                    }
                }
            }
        }
    }

    if !mapped.is_empty() {
        let dest_settings = dest_app_dir.join("settings.json");
        let mut disk = if mode == ImportMode::Replace {
            Map::new()
        } else {
            read_existing_object_strict(&dest_settings, "settings.json")?
        };
        let mut count = 0usize;
        for (k, v) in mapped {
            match mode {
                ImportMode::Merge if disk.contains_key(&k) => {}
                _ => {
                    disk.insert(k, v);
                    count += 1;
                }
            }
        }
        let bytes = serde_json::to_vec(&Value::Object(disk)).map_err(|e| e.to_string())?;
        settings::write_atomic(&dest_settings, &bytes).map_err(|e| e.to_string())?;
        report.imported_settings += count;
    }

    Ok(())
}

fn read_existing_object_strict(path: &Path, label: &str) -> Result<Map<String, Value>, String> {
    match fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(format!("Cannot read existing {label}: {e}")),
        Ok(bytes) => {
            let b = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
            match serde_json::from_slice::<Value>(b) {
                Ok(Value::Object(m)) => Ok(m),
                _ => Err(format!("Existing {label} is unreadable; left untouched.")),
            }
        }
    }
}

/// ExploitStrap's `WindowTilingLayout` (enum name or its index) as a Muttstrap tile layout label.
fn exploitstrap_tile_layout(raw: Option<&Value>) -> &'static str {
    // ExploitStrap enum order: Auto, Grid2x2, Grid3x3, Grid1x2, Grid2x1, Grid1x3, Grid3x1
    const BY_INDEX: [&str; 7] = ["Auto", "2x2", "3x3", "1x2", "2x1", "1x3", "3x1"];
    match raw {
        Some(Value::String(name)) => crate::window_tiler::TileLayout::from_label(name).label(),
        Some(Value::Number(n)) => n.as_u64().and_then(|i| BY_INDEX.get(i as usize).copied()).unwrap_or("Auto"),
        _ => "Auto",
    }
}

fn map_settings_object(kind: SourceKind, src: &Map<String, Value>, out: &mut Map<String, Value>) {
    if kind == SourceKind::MasterStrap || src.contains_key("allowManageFastFlags") {
        for key in MASTERSTRAP_SAFE_SETTINGS_KEYS {
            if let Some(v) = src.get(key) {
                out.insert(key.into(), v.clone());
            }
        }
        if let Some(loc) = out.get("locale").and_then(Value::as_str) {
            out.insert("locale".into(), Value::String(normalize_locale(loc)));
        }
        return;
    }

    // Bloxstrap / Fishstrap / Voidstrap / Froststrap / ExploitStrap PascalCase Settings.json
    let copy_bool = |src_key: &str, dst_key: &str, out: &mut Map<String, Value>| {
        if let Some(b) = src.get(src_key).and_then(Value::as_bool) {
            out.insert(dst_key.into(), Value::Bool(b));
        }
    };
    copy_bool("UseFastFlagManager", "allowManageFastFlags", out);
    copy_bool("CheckForUpdates", "checkForUpdates", out);
    copy_bool("MultiInstanceEnabled", "multiInstanceEnabled", out);
    copy_bool("EnablePrivacyMode", "enablePrivacyMode", out);
    copy_bool("EnableStreamMode", "enableStreamMode", out);
    // ExploitStrap keeps tiling as on/off + layout; Muttstrap stores only the layout (empty = off).
    copy_bool("ConfirmLaunches", "confirmLaunches", out);
    copy_bool("BackgroundUpdatesEnabled", "backgroundUpdatesEnabled", out);
    if src.get("WindowTilingEnabled").and_then(Value::as_bool) == Some(true) {
        out.insert("windowTileLayout".into(), Value::String(exploitstrap_tile_layout(src.get("WindowTilingLayout")).into()));
    }

    // Real FFM (~/.FFlagManager/settings.json) snake_case keys
    copy_bool("close_to_tray", "minimizeToTray", out);
    copy_bool("offset_discovery_enabled", "liveFastFlagInjectionEnabled", out);
    if src.get("fps_unlocker_enabled").and_then(Value::as_bool) == Some(true) {
        out.insert("unlock240GlobalFpsRequested".into(), Value::from(9999));
        out.insert("unlock240GlobalFpsExplicitlySaved".into(), Value::Bool(true));
    }

    if let Some(loc) = src
        .get("Locale")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("nil"))
    {
        out.insert("locale".into(), Value::String(normalize_locale(loc)));
    }
    if let Some(theme) = src
        .get("SelectedThemePreset")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.insert("themePreset".into(), Value::String(theme.to_owned()));
    }
    for fps_key in [
        "Unlock240GlobalFpsRequested",
        "FpsLimit",
        "FramerateLimit",
        "MaxFps",
        "TargetFps",
    ] {
        if let Some(n) = src.get(fps_key).and_then(Value::as_i64) {
            if n > 0 {
                out.insert("unlock240GlobalFpsRequested".into(), Value::from(n.clamp(1, 9999)));
                out.insert("unlock240GlobalFpsExplicitlySaved".into(), Value::Bool(true));
                break;
            }
        }
    }
}

fn normalize_locale(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ph" | "fil" => "fil".into(),
        "zh" | "zh-cn" | "zh-hans" => "zh-Hans".into(),
        "zh-tw" => "zh-TW".into(),
        "es-es" => "es-ES".into(),
        "ar-ae" => "ar-AE".into(),
        other if !other.is_empty() => raw.trim().to_owned(),
        _ => "en".into(),
    }
}

fn extract_fps_from_flags(obj: &Map<String, Value>) -> Option<i64> {
    for key in ["DFIntTaskSchedulerTargetFps", "TaskSchedulerTargetFps"] {
        for (k, v) in obj {
            if k.eq_ignore_ascii_case(key) {
                let parsed = match v {
                    Value::Number(n) => n.as_i64(),
                    Value::String(s) => s.trim().parse::<i64>().ok(),
                    _ => None,
                };
                if let Some(n) = parsed.filter(|&n| n > 0) {
                    return Some(n.clamp(1, 9999));
                }
            }
        }
    }
    None
}

fn import_integrations(
    source: &DetectedSource,
    mode: ImportMode,
    dest_app_dir: &Path,
    report: &mut ImportReport,
) -> Result<(), String> {
    let mut imported: Option<Integrations> = None;

    if source.root.is_file() {
        if let Some(obj) = read_json_object(&source.root) {
            imported = parse_integrations_from_value(&Value::Object(obj));
        }
    } else {
        for dir in source_dirs(source) {
            if let Some(p) = find_ci_file(dir, "integrations.json") {
                if let Ok(bytes) = fs::read(&p) {
                    let b = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
                    if let Ok(val) = serde_json::from_slice::<Value>(b) {
                        imported = parse_integrations_from_value(&val);
                        if imported.is_some() {
                            break;
                        }
                    }
                }
            }
            if imported.is_none() {
                if let Some(sp) = find_ci_file(dir, "settings.json") {
                    if let Some(obj) = read_json_object(&sp) {
                        if has_integration_fields_in_settings(&obj) {
                            imported = parse_integrations_from_settings(&obj);
                        }
                    }
                }
            }
        }
    }

    let Some(src_int) = imported else {
        return Ok(());
    };

    let dest_path = dest_app_dir.join("integrations.json");
    let final_int = if mode == ImportMode::Replace || !dest_path.exists() {
        src_int
    } else {
        let existing = match fs::read(&dest_path) {
            Ok(bytes) => {
                let b = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
                serde_json::from_slice::<Integrations>(b)
                    .map_err(|_| "Existing integrations.json is unreadable; left untouched.".to_string())?
            }
            Err(e) => return Err(format!("Cannot read existing integrations.json: {e}")),
        };
        match mode {
            ImportMode::Merge => {
                let mut merged = existing;
                for ci in src_int.custom_integrations {
                    if !merged
                        .custom_integrations
                        .iter()
                        .any(|e| e.name.eq_ignore_ascii_case(&ci.name) && e.location.eq_ignore_ascii_case(&ci.location))
                    {
                        merged.custom_integrations.push(ci);
                    }
                }
                merged
            }
            ImportMode::Overwrite => {
                let mut out = src_int;
                for ci in existing.custom_integrations {
                    if !out
                        .custom_integrations
                        .iter()
                        .any(|e| e.name.eq_ignore_ascii_case(&ci.name) && e.location.eq_ignore_ascii_case(&ci.location))
                    {
                        out.custom_integrations.push(ci);
                    }
                }
                out
            }
            ImportMode::Replace => unreachable!(),
        }
    };

    let bytes = serde_json::to_vec_pretty(&final_int).map_err(|e| e.to_string())?;
    settings::write_atomic(&dest_path, &bytes).map_err(|e| e.to_string())?;
    report.imported_integrations = true;
    Ok(())
}

fn parse_integrations_from_value(val: &Value) -> Option<Integrations> {
    serde_json::from_value::<Integrations>(val.clone()).ok()
}

fn parse_integrations_from_settings(obj: &Map<String, Value>) -> Option<Integrations> {
    let mut out = Integrations::default();
    if let Some(b) = obj.get("EnableActivityTracking").and_then(Value::as_bool) {
        out.enable_activity_tracking = b;
    }
    if let Some(b) = obj.get("ShowServerDetails").and_then(Value::as_bool) {
        out.show_server_details = b;
    }
    if let Some(b) = obj.get("UseDisableAppPatch").and_then(Value::as_bool) {
        out.use_disable_app_patch = b;
    }
    if let Some(b) = obj.get("UseDiscordRichPresence").and_then(Value::as_bool) {
        out.use_discord_rich_presence = b;
    }
    if let Some(hide_btn) = obj.get("HideRPCButtons").and_then(Value::as_bool) {
        out.allow_activity_joining = !hide_btn;
    }
    if let Some(b) = obj.get("ShowAccountOnRichPresence").and_then(Value::as_bool) {
        out.show_account_on_rich_presence = b;
    }
    if let Some(arr) = obj.get("CustomIntegrations").and_then(Value::as_array) {
        for item in arr {
            let name = item.get("Name").or_else(|| item.get("name")).and_then(Value::as_str).unwrap_or("").trim();
            let location = item.get("Location").or_else(|| item.get("location")).and_then(Value::as_str).unwrap_or("").trim();
            if name.is_empty() || location.is_empty() {
                continue;
            }
            let launch_args = item
                .get("LaunchArgs")
                .or_else(|| item.get("launchArgs"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let auto_close = item
                .get("AutoClose")
                .or_else(|| item.get("autoClose"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            out.custom_integrations.push(CustomIntegration {
                name: name.to_owned(),
                location: location.to_owned(),
                launch_args,
                auto_close,
            });
        }
    }
    Some(out)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ImportedProfilesState {
    active_profile_id: String,
    active_install_profile_id: String,
    active_install_version_guid: String,
    profiles: Vec<ImportedVersionProfile>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ImportedVersionProfile {
    id: String,
    name: String,
    pinned_version_guid: Option<String>,
    installed_version_guid: Option<String>,
    channel: String,
}

fn import_version_profiles(
    source: &DetectedSource,
    mode: ImportMode,
    dest_app_dir: &Path,
    report: &mut ImportReport,
) -> Result<(), String> {
    let mut imported_profiles = Vec::new();
    let mut imported_active = String::new();
    let mut profile_flag_files: BTreeMap<String, PathBuf> = BTreeMap::new();

    for dir in source_dirs(source) {
        if let Some(sp) = find_ci_file(dir, "settings.json") {
            if let Some(obj) = read_json_object(&sp) {
                if let Some(act) = obj.get("ActiveVersionProfileId").and_then(Value::as_str) {
                    if !act.is_empty() {
                        imported_active = sanitize_profile_id(act, 0);
                    }
                }
                if let Some(arr) = obj.get("VersionProfiles").and_then(Value::as_array) {
                    for (idx, item) in arr.iter().enumerate() {
                        let raw_id = item.get("Id").or_else(|| item.get("id")).and_then(Value::as_str).unwrap_or("");
                        let id = sanitize_profile_id(raw_id, idx + 1);
                        let name = item.get("Name").or_else(|| item.get("name")).and_then(Value::as_str).unwrap_or("Imported").to_owned();
                        let pin = item
                            .get("VersionGuid")
                            .or_else(|| item.get("pinnedVersionGuid"))
                            .and_then(Value::as_str)
                            .filter(|g| is_valid_version_guid(g))
                            .map(str::to_owned);
                        imported_profiles.push(ImportedVersionProfile {
                            id,
                            name,
                            pinned_version_guid: pin,
                            installed_version_guid: None,
                            channel: "LIVE".into(),
                        });
                    }
                }
                if imported_profiles.is_empty()
                    && obj.get("UseCustomVersion").and_then(Value::as_bool) == Some(true)
                {
                    if let Some(pin) = obj
                        .get("CustomVersionGuid")
                        .and_then(Value::as_str)
                        .filter(|g| is_valid_version_guid(g))
                    {
                        imported_profiles.push(ImportedVersionProfile {
                            id: "imported-pinned".into(),
                            name: "Imported Pinned".into(),
                            pinned_version_guid: Some(pin.to_owned()),
                            installed_version_guid: None,
                            channel: "LIVE".into(),
                        });
                    }
                }
            }
        }
        if let Some(vp_path) = find_ci_file(dir, "version-profiles.json") {
            if let Ok(bytes) = fs::read(&vp_path) {
                let b = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
                if let Ok(st) = serde_json::from_slice::<ImportedProfilesState>(b) {
                    if imported_active.is_empty() && !st.active_profile_id.is_empty() {
                        imported_active = sanitize_profile_id(&st.active_profile_id, 0);
                    }
                    for mut p in st.profiles {
                        p.id = sanitize_profile_id(&p.id, imported_profiles.len() + 1);
                        p.pinned_version_guid = p.pinned_version_guid.filter(|g| is_valid_version_guid(g));
                        imported_profiles.push(p);
                    }
                }
            }
        }
        if let Some(ffp) = find_ci_dir(dir, "FastFlagProfiles") {
            if let Ok(entries) = fs::read_dir(&ffp) {
                for e in entries.flatten() {
                    let p = e.path();
                    if p.is_file()
                        && p.extension()
                            .and_then(|s| s.to_str())
                            .is_some_and(|s| s.eq_ignore_ascii_case("json"))
                    {
                        if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                            profile_flag_files.insert(sanitize_profile_id(stem, 0), p);
                        }
                    }
                }
            }
        }
    }

    if imported_profiles.is_empty() && profile_flag_files.is_empty() {
        return Ok(());
    }

    let dest_vp = dest_app_dir.join("version-profiles.json");
    let mut state = if mode == ImportMode::Replace || !dest_vp.exists() {
        ImportedProfilesState {
            active_profile_id: "live-builtin".into(),
            active_install_profile_id: String::new(),
            active_install_version_guid: String::new(),
            profiles: vec![ImportedVersionProfile {
                id: "live-builtin".into(),
                name: "Latest (LIVE)".into(),
                pinned_version_guid: None,
                installed_version_guid: None,
                channel: "LIVE".into(),
            }],
        }
    } else {
        let bytes = fs::read(&dest_vp).map_err(|e| format!("Cannot read version-profiles.json: {e}"))?;
        let b = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
        serde_json::from_slice::<ImportedProfilesState>(b)
            .map_err(|_| "Existing version-profiles.json is unreadable; left untouched.".to_string())?
    };

    for p in imported_profiles {
        if let Some(existing) = state.profiles.iter_mut().find(|e| e.id.eq_ignore_ascii_case(&p.id)) {
            if mode != ImportMode::Merge {
                *existing = p;
                report.imported_profiles += 1;
            }
        } else {
            state.profiles.push(p);
            report.imported_profiles += 1;
        }
    }
    if !imported_active.is_empty()
        && mode != ImportMode::Merge
        && state.profiles.iter().any(|p| p.id.eq_ignore_ascii_case(&imported_active))
    {
        state.active_profile_id = imported_active;
    }

    let vp_bytes = serde_json::to_vec_pretty(&state).map_err(|e| e.to_string())?;
    settings::write_atomic(&dest_vp, &vp_bytes).map_err(|e| e.to_string())?;

    let dest_ffp = dest_app_dir.join("FastFlagProfiles");
    if mode == ImportMode::Replace && dest_ffp.exists() {
        let _ = fs::remove_dir_all(&dest_ffp);
    }
    fs::create_dir_all(&dest_ffp).map_err(|e| e.to_string())?;
    for (id, src_file) in profile_flag_files {
        let dst = dest_ffp.join(format!("{id}.json"));
        if mode == ImportMode::Merge && dst.exists() {
            continue;
        }
        if let Some(obj) = read_json_object(&src_file) {
            let (sanitized, stripped) = sanitize_imported_flags(&obj);
            report.stripped_flags += stripped;
            let text = flag_editor::to_json(&sanitized);
            settings::write_atomic(&dst, text.as_bytes()).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct MuttstrapAccountInner {
    selected: i64,
    accounts: Vec<MuttstrapAccountEntry>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct MuttstrapAccountEntry {
    id: i64,
    name: String,
    display: String,
    cookie: String,
    version_profile_id: Option<String>,
    note: String,
}

fn import_accounts(
    source: &DetectedSource,
    mode: ImportMode,
    dest_app_dir: &Path,
    dpapi: &dyn DpapiCodec,
    report: &mut ImportReport,
) -> Result<(), String> {
    let mut incoming: Vec<MuttstrapAccountEntry> = Vec::new();
    let mut incoming_selected: i64 = 0;

    let candidate_files: Vec<PathBuf> = if source.root.is_file() {
        vec![source.root.clone()]
    } else {
        source_dirs(source)
            .into_iter()
            .filter_map(|d| find_ci_file(d, "accounts.json"))
            .collect()
    };

    for path in candidate_files {
        let Some(obj) = read_json_object(&path) else { continue };
        // MasterStrap / Muttstrap envelope: {"data": "..."} or {"version": 1, "data": "..."}
        if let Some(b64) = obj.get("data").and_then(Value::as_str) {
            let entropy = if obj.get("version").and_then(Value::as_i64) == Some(1) {
                Some(MUTTSTRAP_ACCOUNT_ENTROPY)
            } else {
                None
            };
            let dec = dpapi
                .unprotect(b64, entropy)
                .or_else(|_| dpapi.unprotect(b64, None));
            match dec {
                Ok(bytes) => {
                    if let Ok(inner) = serde_json::from_slice::<MuttstrapAccountInner>(&bytes) {
                        if incoming_selected == 0 {
                            incoming_selected = inner.selected;
                        }
                        incoming.extend(inner.accounts);
                    }
                }
                Err(_) => {
                    report.warnings.push("Could not decrypt source accounts.json (foreign Windows user/PC or corrupt DPAPI blob).".into());
                }
            }
        }
        // ExploitStrap format: {"Accounts": [{"UserId", "Username", "DisplayName", "Alias", "EncryptedCookieB64", "VersionProfileId"}]}
        if let Some(arr) = obj
            .get("Accounts")
            .or_else(|| obj.get("accounts"))
            .and_then(Value::as_array)
        {
            for item in arr {
                let b64 = item
                    .get("EncryptedCookieB64")
                    .or_else(|| item.get("encryptedCookieB64"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if b64.is_empty() {
                    continue;
                }
                match dpapi.unprotect(b64, Some(EXPLOITSTRAP_ACCOUNT_ENTROPY)) {
                    Ok(plain_bytes) => {
                        let cookie = String::from_utf8_lossy(&plain_bytes).trim().to_owned();
                        if cookie.is_empty() {
                            continue;
                        }
                        let id = item
                            .get("UserId")
                            .or_else(|| item.get("userId"))
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        let name = item
                            .get("Username")
                            .or_else(|| item.get("username"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let display = item
                            .get("DisplayName")
                            .or_else(|| item.get("displayName"))
                            .and_then(Value::as_str)
                            .unwrap_or(&name)
                            .to_owned();
                        let note = item
                            .get("Alias")
                            .or_else(|| item.get("alias"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let vp = item
                            .get("VersionProfileId")
                            .or_else(|| item.get("versionProfileId"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        incoming.push(MuttstrapAccountEntry {
                            id,
                            name,
                            display,
                            cookie,
                            version_profile_id: vp,
                            note,
                        });
                    }
                    Err(_) => {
                        report.warnings.push("Skipped an ExploitStrap account whose DPAPI blob could not be decrypted.".into());
                    }
                }
            }
        }
    }

    if incoming.is_empty() {
        return Ok(());
    }

    let dest_path = dest_app_dir.join("accounts.json");
    let mut store_inner = if mode == ImportMode::Replace || !dest_path.exists() {
        MuttstrapAccountInner::default()
    } else {
        let obj = read_existing_object_strict(&dest_path, "accounts.json")?;
        let b64 = obj
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| "Existing accounts.json is unreadable; left untouched.".to_string())?;
        let entropy = if obj.get("version").and_then(Value::as_i64) == Some(1) {
            Some(MUTTSTRAP_ACCOUNT_ENTROPY)
        } else {
            None
        };
        let bytes = dpapi
            .unprotect(b64, entropy)
            .map_err(|_| "Existing accounts.json could not be decrypted; left untouched.".to_string())?;
        serde_json::from_slice::<MuttstrapAccountInner>(&bytes)
            .map_err(|_| "Existing accounts.json inner payload is corrupt; left untouched.".to_string())?
    };

    let mut added = 0usize;
    for acct in incoming {
        if acct.cookie.contains('\r') || acct.cookie.contains('\n') || acct.cookie.contains('\0') {
            continue;
        }
        if let Some(existing) = store_inner
            .accounts
            .iter_mut()
            .find(|a| (a.id != 0 && a.id == acct.id) || (!acct.name.is_empty() && a.name.eq_ignore_ascii_case(&acct.name)))
        {
            if mode != ImportMode::Merge {
                *existing = acct;
                added += 1;
            }
        } else {
            store_inner.accounts.push(acct);
            added += 1;
        }
    }

    if store_inner.selected == 0 {
        store_inner.selected = if incoming_selected != 0 {
            incoming_selected
        } else {
            store_inner.accounts.first().map_or(0, |a| a.id)
        };
    }

    let inner_bytes = serde_json::to_vec(&store_inner).map_err(|e| e.to_string())?;
    let protected_b64 = dpapi.protect(&inner_bytes, Some(MUTTSTRAP_ACCOUNT_ENTROPY))?;
    let envelope = serde_json::json!({
        "version": 1,
        "data": protected_b64,
    });
    let out_bytes = serde_json::to_vec_pretty(&envelope).map_err(|e| e.to_string())?;
    settings::write_atomic(&dest_path, &out_bytes).map_err(|e| e.to_string())?;
    report.imported_accounts = added;
    Ok(())
}

pub const STREAM_MODE_KEY: &str = "enableStreamMode";

/// Copies SettingsBridge toggles (`PrivacyMode`, `StreamMode`) into `store` (used before footer Save).
pub fn sync_settings_bridge_to_store(app: &AppWindow, store: &Settings) {
    let sb = app.global::<SettingsBridge>();
    let priv_on = sb.get_privacy_mode();
    if store.get_bool(privacy::SETTING_KEY, false) != priv_on {
        store.set(privacy::SETTING_KEY, Value::Bool(priv_on));
    }
    let stream_on = sb.get_stream_mode();
    if store.get_bool(STREAM_MODE_KEY, false) != stream_on {
        store.set(STREAM_MODE_KEY, Value::Bool(stream_on));
    }
}

fn to_ui_source_item(s: &DetectedSource) -> ImportSourceItem {
    ImportSourceItem {
        label: s.label.clone().into(),
        summary: s.summary.clone().into(),
        path_display: scrubber::scrub(&s.root.display().to_string()).into(),
        avail_fast_flags: s.available.fast_flags,
        avail_mods: s.available.mods,
        avail_settings_fps: s.available.settings_and_fps,
        avail_integrations: s.available.integrations,
        avail_version_profiles: s.available.version_profiles,
        avail_accounts: s.available.accounts,
    }
}

fn apply_selection_to_ui(sb: &SettingsBridge, sel: &ImportSelection) {
    sb.set_cat_fast_flags(sel.fast_flags);
    sb.set_cat_mods(sel.mods);
    sb.set_cat_settings_fps(sel.settings_and_fps);
    sb.set_cat_integrations(sel.integrations);
    sb.set_cat_version_profiles(sel.version_profiles);
    sb.set_cat_accounts(sel.accounts);
}

fn publish_sources(app: &AppWindow, list: &[DetectedSource], select_idx: Option<usize>) {
    let sb = app.global::<SettingsBridge>();
    let items: Vec<ImportSourceItem> = list.iter().map(to_ui_source_item).collect();
    sb.set_sources(slint::ModelRc::new(slint::VecModel::from(items)));
    if let Some(idx) = select_idx.filter(|&i| i < list.len()) {
        sb.set_selected_source_idx(idx as i32);
        apply_selection_to_ui(&sb, &ImportSelection::safe_defaults(&list[idx].available));
    } else if !list.is_empty() {
        sb.set_selected_source_idx(0);
        apply_selection_to_ui(&sb, &ImportSelection::safe_defaults(&list[0].available));
    } else {
        sb.set_selected_source_idx(-1);
        apply_selection_to_ui(&sb, &ImportSelection::default());
    }
}

fn refresh_sizes_async(weak: slint::Weak<AppWindow>) {
    std::thread::spawn(move || {
        let sizes = cleanup::estimate_sizes(&cleanup::CleanupRoots::from_env());
        let _ = weak.upgrade_in_event_loop(move |app| {
            let sb = app.global::<SettingsBridge>();
            sb.set_size_logs(cleanup::format_bytes(sizes.logs_bytes).into());
            sb.set_size_http(cleanup::format_bytes(sizes.http_cache_bytes).into());
            sb.set_size_shaders(cleanup::format_bytes(sizes.shader_cache_bytes).into());
            sb.set_size_temp(cleanup::format_bytes(sizes.temp_roblox_bytes).into());
            sb.set_size_downloads(cleanup::format_bytes(sizes.downloads_cache_bytes).into());
        });
    });
}

fn reload_store_from_disk(store: &Settings) {
    let path = settings::Settings::default_path();
    if let Some(disk_obj) = read_json_object(&path) {
        for (k, v) in disk_obj {
            store.set(&k, v);
        }
    }
}

/// Wires SettingsPage's `PrivacyMode`, `StreamMode`, Selective Disk Cleanup, First-Run prompt,
/// and Automatic + Selective Multi-Bootstrapper Importer.
pub fn wire_settings_ui(app: &AppWindow, store: &Arc<Settings>) {
    let sb = app.global::<SettingsBridge>();
    sb.set_privacy_mode(store.get_bool(privacy::SETTING_KEY, false));
    sb.set_stream_mode(store.get_bool(STREAM_MODE_KEY, false));

    let sources_state: Arc<Mutex<Vec<DetectedSource>>> = Arc::new(Mutex::new(Vec::new()));

    {
        let store = store.clone();
        sb.on_privacy_mode_toggled(move |on| {
            store.set(privacy::SETTING_KEY, Value::Bool(on));
            let _ = store.save();
        });
    }
    {
        let weak = app.as_weak();
        let store = store.clone();
        sb.on_stream_mode_toggled(move |on| {
            store.set(STREAM_MODE_KEY, Value::Bool(on));
            let _ = store.save();
            if let Some(a) = weak.upgrade() {
                a.global::<crate::IntegrationsExtra>().set_stream_mode(on);
            }
        });
    }

    // Selective Disk Cleanup wiring
    {
        let weak = app.as_weak();
        sb.on_open_cleanup(move || {
            let Some(app) = weak.upgrade() else { return };
            app.global::<SettingsBridge>().set_cleanup_open(true);
            refresh_sizes_async(weak.clone());
        });
    }
    {
        let weak = app.as_weak();
        sb.on_refresh_cleanup_sizes(move || {
            refresh_sizes_async(weak.clone());
        });
    }
    {
        let weak = app.as_weak();
        sb.on_run_cleanup(move || {
            let Some(app) = weak.upgrade() else { return };
            let sb = app.global::<SettingsBridge>();
            if sb.get_cleanup_busy() {
                return;
            }
            let opts = cleanup::CleanupOptions {
                logs: sb.get_clean_logs(),
                http_cache: sb.get_clean_http(),
                shader_cache: sb.get_clean_shaders(),
                temp_roblox: sb.get_clean_temp(),
                downloads_cache: sb.get_clean_downloads(),
                preserve_in_game_settings: sb.get_preserve_gbs(),
                preserve_fast_flags: sb.get_preserve_flags(),
            };
            sb.set_cleanup_busy(true);
            sb.set_cleanup_status("Cleaning selected caches...".into());
            let weak_bg = weak.clone();
            std::thread::spawn(move || {
                let res = cleanup::run_default(&opts);
                let sizes = cleanup::estimate_sizes(&cleanup::CleanupRoots::from_env());
                let status = format!(
                    "Cleaned {} dir(s), {} file(s) ({}); preserved {} config(s).",
                    res.deleted_directories,
                    res.deleted_files,
                    cleanup::format_bytes(res.freed_bytes),
                    res.preserved_files
                );
                let _ = weak_bg.upgrade_in_event_loop(move |app| {
                    let sb = app.global::<SettingsBridge>();
                    sb.set_cleanup_busy(false);
                    sb.set_cleanup_status(status.into());
                    sb.set_size_logs(cleanup::format_bytes(sizes.logs_bytes).into());
                    sb.set_size_http(cleanup::format_bytes(sizes.http_cache_bytes).into());
                    sb.set_size_shaders(cleanup::format_bytes(sizes.shader_cache_bytes).into());
                    sb.set_size_temp(cleanup::format_bytes(sizes.temp_roblox_bytes).into());
                    sb.set_size_downloads(cleanup::format_bytes(sizes.downloads_cache_bytes).into());
                });
            });
        });
    }

    // FFM Companion Bridge status + quick actions
    let sync_ffm_ui = |app: &AppWindow, store: &Settings| {
        let sb = app.global::<SettingsBridge>();
        let st = crate::ffm_bridge::refresh_status(store);
        let primary_label = if store.switch(settings::PRIMARY_INJECTOR_FFM) {
            "Primary: FFM"
        } else {
            "Primary: Muttstrap"
        };
        let (badge, detail, connected) = if st.running {
            let mode = if st.settings.enforcement_mode.is_empty() {
                "active"
            } else {
                st.settings.enforcement_mode.as_str()
            };
            (
                "Connected — Companion Mode",
                format!(
                    "FFM.exe running ({mode}) • {primary_label} • {} enabled flag(s) • {} preset(s) • Live memory {}",
                    st.enabled_flag_count,
                    st.preset_count,
                    if crate::ffm_bridge::should_yield_live_memory(store, &st) {
                        "yielded to FFM"
                    } else {
                        "forced on Muttstrap"
                    }
                ),
                true,
            )
        } else if st.installed {
            (
                "Installed (Idle)",
                format!(
                    "Detected ~/.FFlagManager • {primary_label} • {} enabled flag(s) • {} preset(s) • Ready to merge & reuse offsets",
                    st.enabled_flag_count, st.preset_count
                ),
                true,
            )
        } else {
            (
                "Not Installed (Standalone)",
                format!(
                    "{primary_label} • Optional — Muttstrap injects FastFlags in memory standalone. Install FFM (~/.FFlagManager) only if you want companion mode."
                ),
                false,
            )
        };
        sb.set_ffm_status_badge(badge.into());
        sb.set_ffm_status_detail(detail.into());
        sb.set_ffm_connected(connected);
        sb.set_ffm_protocol_conflict(crate::ffm_bridge::has_protocol_conflict(store, &st));
        sb.set_ffm_claims_protocol(crate::ffm_bridge::ffm_claims_protocol(&st));
        sb.set_ffm_running(st.running);
        let attention = st.installed && !store.switch(settings::FFM_NOTICE_ACK);
        sb.set_ffm_attention(attention);
        app.global::<crate::NavState>().set_settings_alert(attention);
    };
    if !cfg!(test) {
        sync_ffm_ui(app, store);
    }
    {
        let weak = app.as_weak();
        let store_r = store.clone();
        sb.on_refresh_ffm_companion(move || {
            if let Some(app) = weak.upgrade() {
                sync_ffm_ui(&app, &store_r);
                flag_editor::refresh_rows(&app, &store_r);
                crate::presets::refresh_user_and_ffm_presets(&app, &store_r);
                log::refresh_console_stats(&app, &store_r);
            }
        });
    }
    {
        let weak = app.as_weak();
        let sources_state = sources_state.clone();
        sb.on_import_from_ffm(move || {
            let Some(app) = weak.upgrade() else { return };
            let sb = app.global::<SettingsBridge>();
            sb.set_importer_expanded(true);
            let found = detect_sources_env();
            let ffm_idx = found.iter().position(|s| s.kind == SourceKind::FfmRfm);
            *sources_state.lock().unwrap() = found.clone();
            publish_sources(&app, &found, ffm_idx);
            if ffm_idx.is_some() {
                sb.set_import_status("Selected FFM (~/.FFlagManager). Review categories and click Import.".into());
            } else {
                sb.set_import_status("No ~/.FFlagManager installation detected.".into());
            }
        });
    }
    {
        let weak = app.as_weak();
        let store_p = store.clone();
        // FFM card switch "Muttstrap opens Roblox links": applied at once (no Save needed), and counts
        // as the user having dealt with the FFM notice
        sb.on_set_link_handler(move |on| {
            if let Some(app) = weak.upgrade() {
                app.global::<crate::Prefs>().set_protocol_interception(on);
                store_p.set(settings::PROTOCOL_INTERCEPTION.0, Value::Bool(on));
                store_p.set(settings::FFM_NOTICE_ACK.0, Value::Bool(true));
                let _ = store_p.save();
                if on {
                    crate::links::register_handler_takeover(&store_p);
                } else {
                    crate::links::register_handler(&store_p);
                }
                crate::ffm_bridge::publish_heartbeat(&store_p, true);
                sync_ffm_ui(&app, &store_p);
                let who = if on { "Muttstrap" } else { "FFM / Roblox" };
                log::line("Links", &format!("Roblox links now open with {who}."));
            }
        });
    }
    {
        let weak = app.as_weak();
        let store_a = store.clone();
        sb.on_ack_ffm_notice(move || {
            store_a.set(settings::FFM_NOTICE_ACK.0, Value::Bool(true));
            let _ = store_a.save();
            if let Some(app) = weak.upgrade() {
                sync_ffm_ui(&app, &store_a);
            }
        });
    }

    // Importer wiring
    {
        let weak = app.as_weak();
        let sources_state = sources_state.clone();
        sb.on_scan_sources(move || {
            let Some(app) = weak.upgrade() else { return };
            let sb = app.global::<SettingsBridge>();
            sb.set_importer_expanded(true);
            sb.set_import_status("Scanning for installed bootstrappers...".into());
            let weak_bg = weak.clone();
            let sources_bg = sources_state.clone();
            std::thread::spawn(move || {
                let found = detect_sources_env();
                let count = found.len();
                *sources_bg.lock().unwrap() = found.clone();
                let _ = weak_bg.upgrade_in_event_loop(move |app| {
                    publish_sources(&app, &found, None);
                    let msg = if count == 0 {
                        "No external bootstrapper configs detected.".into()
                    } else {
                        format!("Found {count} bootstrapper config(s).")
                    };
                    app.global::<SettingsBridge>().set_import_status(msg.into());
                });
            });
        });
    }
    {
        let weak = app.as_weak();
        let sources_state = sources_state.clone();
        sb.on_select_source(move |idx| {
            let Some(app) = weak.upgrade() else { return };
            let guard = sources_state.lock().unwrap();
            let sb = app.global::<SettingsBridge>();
            if let Ok(u) = usize::try_from(idx) {
                if let Some(src) = guard.get(u) {
                    sb.set_selected_source_idx(idx);
                    apply_selection_to_ui(&sb, &ImportSelection::safe_defaults(&src.available));
                }
            }
        });
    }
    {
        let weak = app.as_weak();
        let sources_state = sources_state.clone();
        sb.on_load_custom_path(move |raw| {
            let Some(app) = weak.upgrade() else { return };
            let trimmed = raw.trim().trim_matches('"');
            let sb = app.global::<SettingsBridge>();
            if trimmed.is_empty() {
                sb.set_import_status("Enter a folder or .json file path first.".into());
                return;
            }
            let Some(src) = detect_custom_source(Path::new(trimmed)) else {
                sb.set_import_status("Path not found or no recognized bootstrapper files inside.".into());
                return;
            };
            let mut guard = sources_state.lock().unwrap();
            guard.retain(|s| s.kind != SourceKind::Custom || s.root != src.root);
            guard.push(src);
            let idx = guard.len() - 1;
            let list = guard.clone();
            drop(guard);
            sb.set_importer_expanded(true);
            publish_sources(&app, &list, Some(idx));
            sb.set_import_status("Loaded custom source.".into());
        });
    }
    {
        let weak = app.as_weak();
        sb.on_accept_first_run(move || {
            let Some(app) = weak.upgrade() else { return };
            let sb = app.global::<SettingsBridge>();
            sb.set_first_run_offer(false);
            sb.set_importer_expanded(true);
            app.set_current_page(13);
        });
    }
    {
        let weak = app.as_weak();
        sb.on_dismiss_first_run(move || {
            if let Some(app) = weak.upgrade() {
                app.global::<SettingsBridge>().set_first_run_offer(false);
            }
        });
    }
    {
        let weak = app.as_weak();
        let sources_state = sources_state.clone();
        let store = store.clone();
        sb.on_run_import(move || {
            let Some(app) = weak.upgrade() else { return };
            let sb = app.global::<SettingsBridge>();
            if sb.get_import_busy() {
                return;
            }
            let idx = sb.get_selected_source_idx();
            let maybe_src = usize::try_from(idx)
                .ok()
                .and_then(|u| sources_state.lock().unwrap().get(u).cloned());
            let Some(src) = maybe_src else {
                sb.set_import_status("Scan or load a source path first.".into());
                return;
            };
            let sel = ImportSelection {
                fast_flags: sb.get_cat_fast_flags() && src.available.fast_flags,
                mods: sb.get_cat_mods() && src.available.mods,
                settings_and_fps: sb.get_cat_settings_fps() && src.available.settings_and_fps,
                integrations: sb.get_cat_integrations() && src.available.integrations,
                version_profiles: sb.get_cat_version_profiles() && src.available.version_profiles,
                accounts: sb.get_cat_accounts() && src.available.accounts,
            };
            if !sel.any() {
                sb.set_import_status("Select at least one available category to import.".into());
                return;
            }
            let mode = match sb.get_import_mode() {
                1 => ImportMode::Overwrite,
                2 => ImportMode::Replace,
                _ => ImportMode::Merge,
            };
            sb.set_import_busy(true);
            sb.set_import_status("Importing...".into());
            let weak_bg = weak.clone();
            let store_bg = store.clone();
            std::thread::spawn(move || {
                let res = execute_import(&src, &sel, mode, &settings::app_dir());
                let _ = weak_bg.upgrade_in_event_loop(move |app| {
                    let sb = app.global::<SettingsBridge>();
                    sb.set_import_busy(false);
                    match res {
                        Ok(report) => {
                            if sel.settings_and_fps {
                                reload_store_from_disk(&store_bg);
                                prefs::load(&app, &store_bg);
                                sb.set_privacy_mode(store_bg.get_bool(privacy::SETTING_KEY, false));
                                let stream_on = store_bg.get_bool(STREAM_MODE_KEY, false);
                                sb.set_stream_mode(stream_on);
                                app.global::<crate::IntegrationsExtra>().set_stream_mode(stream_on);
                            }
                            if sel.fast_flags {
                                flag_editor::wire(&app, &store_bg);
                                crate::presets::refresh_user_and_ffm_presets(&app, &store_bg);
                            }
                            if sel.integrations {
                                integrations::wire(&app, &store_bg);
                            }
                            flag_editor::refresh_count(&app, &store_bg);
                            log::refresh_console_stats(&app, &store_bg);
                            sb.set_first_run_offer(false);
                            sb.set_import_status(report.format_summary().into());
                        }
                        Err(e) => {
                            sb.set_import_status(format!("Import failed: {e}").into());
                        }
                    }
                });
            });
        });
    }

    // First-run auto-offer when settings.json does not yet exist
    if std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none()
        && !settings::Settings::default_path().exists()
    {
        let weak_bg = app.as_weak();
        let sources_bg = sources_state;
        std::thread::spawn(move || {
            let local = std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_default();
            let roaming = std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_default();
            let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
            let found = should_offer_first_run_with_home(&settings::app_dir(), &local, &roaming, home.as_deref());
            if found.is_empty() {
                return;
            }
            let names: Vec<String> = found.iter().map(|s| s.label.clone()).collect();
            let summary = format!(
                "Found {} — open Review & Import to migrate FastFlags, Mods, or Settings.",
                names.join(", ")
            );
            *sources_bg.lock().unwrap() = found.clone();
            let _ = weak_bg.upgrade_in_event_loop(move |app| {
                publish_sources(&app, &found, Some(0));
                let sb = app.global::<SettingsBridge>();
                sb.set_first_run_summary(summary.into());
                sb.set_first_run_offer(true);
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_fixture(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("muttstrap-importer-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn detects_all_seven_bootstrapper_layouts_and_custom() {
        let base = mk_fixture("detect7");
        let local = base.join("Local");
        let roaming = base.join("Roaming");
        let dest = roaming.join("Muttstrap");

        // 1-4: Bloxstrap, Fishstrap, Voidstrap, Froststrap
        for name in ["Bloxstrap", "Fishstrap", "Voidstrap", "Froststrap"] {
            let cs = local.join(name).join("Modifications").join("ClientSettings");
            fs::create_dir_all(&cs).unwrap();
            fs::write(
                local.join(name).join("Settings.json"),
                r#"{"UseFastFlagManager":true,"EnableActivityTracking":true}"#,
            )
            .unwrap();
            fs::write(cs.join("ClientAppSettings.json"), r#"{"FFlagFast":"True"}"#).unwrap();
        }
        // 5: MasterStrap
        let ms = roaming.join("Masterstrap");
        fs::create_dir_all(ms.join("Mods").join("content")).unwrap();
        fs::write(ms.join("settings.json"), r#"{"allowManageFastFlags":true}"#).unwrap();
        fs::write(ms.join("fastflags.json"), r#"{"FFlagMs":true}"#).unwrap();
        fs::write(ms.join("Mods").join("content").join("font.ttf"), b"ttf").unwrap();
        fs::write(ms.join("integrations.json"), r#"{"enableActivityTracking":true}"#).unwrap();
        fs::write(ms.join("accounts.json"), r#"{"data":"abc"}"#).unwrap();

        // 6: ExploitStrap (MrExStrap)
        let es = local.join("MrExStrap");
        fs::create_dir_all(es.join("FastFlagProfiles")).unwrap();
        fs::write(
            es.join("Settings.json"),
            r#"{"UseFastFlagManager":true,"VersionProfiles":[{"Id":"p1","Name":"Pinned","VersionGuid":"version-1234567890abcdef"}]}"#,
        )
        .unwrap();
        fs::write(es.join("FastFlagProfiles").join("p1.json"), r#"{"FFlagEs":"True"}"#).unwrap();
        fs::write(es.join("Accounts.json"), r#"{"Accounts":[]}"#).unwrap();

        // 7: FFM / RFM
        let ffm = roaming.join("RobloxFastFlagManager");
        fs::create_dir_all(&ffm).unwrap();
        fs::write(ffm.join("fastflags.json"), r#"{"FFlagFfm":"True"}"#).unwrap();

        let detected = detect_sources_in(&local, &roaming);
        let kinds: Vec<SourceKind> = detected.iter().map(|s| s.kind).collect();
        assert_eq!(
            kinds,
            vec![
                SourceKind::Bloxstrap,
                SourceKind::Fishstrap,
                SourceKind::Voidstrap,
                SourceKind::Froststrap,
                SourceKind::MasterStrap,
                SourceKind::ExploitStrap,
                SourceKind::FfmRfm,
            ]
        );

        // First run offers import when dest/settings.json is absent, stops once created
        assert_eq!(should_offer_first_run(&dest, &local, &roaming).len(), 7);
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("settings.json"), "{}").unwrap();
        assert!(should_offer_first_run(&dest, &local, &roaming).is_empty());

        // Custom file detection
        let custom_json = base.join("my_flags.json");
        fs::write(&custom_json, r#"{"FFlagCustom":"True"}"#).unwrap();
        let custom = detect_custom_source(&custom_json).unwrap();
        assert_eq!(custom.kind, SourceKind::Custom);
        assert!(custom.available.fast_flags);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn merge_overwrite_replace_modes_backup_and_strip_sender_rates_and_unsafe_mods() {
        let base = mk_fixture("modes");
        let local = base.join("Local");
        let roaming = base.join("Roaming");
        let dest = roaming.join("Muttstrap");

        // Source: Bloxstrap with forbidden flags + unsafe mod files
        let bs = local.join("Bloxstrap");
        let cs = bs.join("Modifications").join("ClientSettings");
        fs::create_dir_all(&cs).unwrap();
        fs::create_dir_all(bs.join("Modifications").join("content").join("fonts")).unwrap();
        fs::write(
            bs.join("Settings.json"),
            r#"{"UseFastFlagManager":false,"EnablePrivacyMode":true,"EnableStreamMode":true,"Locale":"ph","FpsLimit":240}"#,
        )
        .unwrap();
        fs::write(
            cs.join("ClientAppSettings.json"),
            r#"{"FFlagConflict":"Imported","FFlagNew":"True","DFIntDataSenderRate":"999","S2PhysicsSenderRate":"38760","DFIntCustomSenderRateHack":"1","DFIntTaskSchedulerTargetFps":"144"}"#,
        )
        .unwrap();
        fs::write(bs.join("Modifications").join("content").join("fonts").join("Custom.ttf"), b"font").unwrap();
        fs::write(bs.join("Modifications").join("evil.dll"), b"mz").unwrap();

        let src = detect_sources_in(&local, &roaming).into_iter().next().unwrap();
        let mut sel = ImportSelection::safe_defaults(&src.available);
        assert!(!sel.accounts, "accounts must default to false");
        sel.mods = true;

        // Seed existing dest files
        fs::create_dir_all(dest.join("Mods")).unwrap();
        fs::write(dest.join("fastflags.json"), r#"{"FFlagConflict": "Existing", "FFlagKeep": "True"}"#).unwrap();
        fs::write(dest.join("settings.json"), r#"{"allowManageFastFlags":true,"customKeep":"yes"}"#).unwrap();
        fs::write(dest.join("Mods").join("old.txt"), b"old-mod").unwrap();

        // 1. Merge: keeps existing conflict value & strips sender rates/FPS flags & skips evil.dll/ClientAppSettings.json
        let r_merge = execute_import(&src, &sel, ImportMode::Merge, &dest).unwrap();
        assert!(r_merge.backup_dir.is_none());
        assert_eq!(r_merge.stripped_flags, 4);
        let ff_merge: Value = serde_json::from_str(&fs::read_to_string(dest.join("fastflags.json")).unwrap()).unwrap();
        assert_eq!(ff_merge["FFlagConflict"], "Existing");
        assert_eq!(ff_merge["FFlagNew"], "True");
        assert_eq!(ff_merge["FFlagKeep"], "True");
        assert!(ff_merge.get("DFIntDataSenderRate").is_none());
        assert!(ff_merge.get("S2PhysicsSenderRate").is_none());
        assert!(ff_merge.get("DFIntCustomSenderRateHack").is_none());
        assert!(ff_merge.get("DFIntTaskSchedulerTargetFps").is_none());
        let set_merge: Value = serde_json::from_str(&fs::read_to_string(dest.join("settings.json")).unwrap()).unwrap();
        assert_eq!(set_merge["allowManageFastFlags"], true, "Merge keeps existing setting");
        assert_eq!(set_merge["enablePrivacyMode"], true);
        assert_eq!(set_merge["enableStreamMode"], true);
        assert_eq!(set_merge["locale"], "fil");
        assert_eq!(set_merge["unlock240GlobalFpsRequested"], 240);
        assert!(dest.join("Mods").join("content").join("fonts").join("Custom.ttf").is_file());
        assert!(!dest.join("Mods").join("evil.dll").exists());
        assert!(!dest.join("Mods").join("ClientSettings").join("ClientAppSettings.json").exists());
        assert!(dest.join("Mods").join("old.txt").is_file());

        // 2. Overwrite: imported wins on conflict, non-conflicting Muttstrap keys kept
        execute_import(&src, &sel, ImportMode::Overwrite, &dest).unwrap();
        let ff_over: Value = serde_json::from_str(&fs::read_to_string(dest.join("fastflags.json")).unwrap()).unwrap();
        assert_eq!(ff_over["FFlagConflict"], "Imported");
        assert_eq!(ff_over["FFlagKeep"], "True");
        let set_over: Value = serde_json::from_str(&fs::read_to_string(dest.join("settings.json")).unwrap()).unwrap();
        assert_eq!(set_over["allowManageFastFlags"], false);
        assert_eq!(set_over["customKeep"], "yes");

        // 3. Replace: creates ImportBackup-* snapshot, then replaces selected categories
        let r_rep = execute_import(&src, &sel, ImportMode::Replace, &dest).unwrap();
        let bak = r_rep.backup_dir.expect("Replace must create backup snapshot");
        assert!(bak.join("fastflags.json").is_file());
        assert!(bak.join("settings.json").is_file());
        assert!(bak.join("Mods").join("old.txt").is_file());
        let ff_rep: Value = serde_json::from_str(&fs::read_to_string(dest.join("fastflags.json")).unwrap()).unwrap();
        assert!(ff_rep.get("FFlagKeep").is_none());
        assert!(!dest.join("Mods").join("old.txt").exists());
        assert!(dest.join("Mods").join("content").join("fonts").join("Custom.ttf").is_file());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn win32_dpapi_rewrap_imports_exploitstrap_and_masterstrap_accounts() {
        let base = mk_fixture("dpapi");
        let local = base.join("Local");
        let roaming = base.join("Roaming");
        let dest = roaming.join("Muttstrap");

        let codec = Win32DpapiCodec;
        let es_dir = local.join("ExploitStrap");
        fs::create_dir_all(&es_dir).unwrap();
        let enc_cookie = codec
            .protect(b"_|WARNING:-DO-NOT-SHARE-THIS.--test-cookie", Some(EXPLOITSTRAP_ACCOUNT_ENTROPY))
            .unwrap();
        fs::write(
            es_dir.join("Accounts.json"),
            serde_json::json!({
                "Accounts": [{
                    "Id": "1",
                    "UserId": 42,
                    "Username": "builder",
                    "DisplayName": "Builder",
                    "Alias": "Main",
                    "EncryptedCookieB64": enc_cookie,
                    "VersionProfileId": ""
                }]
            })
            .to_string(),
        )
        .unwrap();

        let src = detect_sources_in(&local, &roaming).into_iter().next().unwrap();
        let sel = ImportSelection {
            accounts: true,
            ..Default::default()
        };
        let rep = execute_import(&src, &sel, ImportMode::Merge, &dest).unwrap();
        assert_eq!(rep.imported_accounts, 1);

        let dest_obj = read_json_object(&dest.join("accounts.json")).unwrap();
        assert_eq!(dest_obj.get("version").and_then(Value::as_i64), Some(1));
        let b64 = dest_obj.get("data").and_then(Value::as_str).unwrap();
        let dec = codec.unprotect(b64, Some(MUTTSTRAP_ACCOUNT_ENTROPY)).unwrap();
        let inner: MuttstrapAccountInner = serde_json::from_slice(&dec).unwrap();
        assert_eq!(inner.accounts.len(), 1);
        assert_eq!(inner.accounts[0].id, 42);
        assert_eq!(inner.accounts[0].name, "builder");
        assert_eq!(inner.accounts[0].cookie, "_|WARNING:-DO-NOT-SHARE-THIS.--test-cookie");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn mod_path_safety_rejects_traversal_and_protected_targets() {
        assert!(is_safe_mod_rel_path(Path::new(r"content\fonts\Custom.ttf")));
        assert!(!is_safe_mod_rel_path(Path::new(r"ClientSettings\ClientAppSettings.json")));
        assert!(!is_safe_mod_rel_path(Path::new(r"clientsettings/clientappsettings.json")));
        assert!(!is_safe_mod_rel_path(Path::new(r"..\outside.txt")));
        assert!(!is_safe_mod_rel_path(Path::new("payload.exe")));
        assert!(!is_safe_mod_rel_path(Path::new("hook.dll")));
        assert!(!is_safe_mod_rel_path(Path::new("AppSettings.xml")));
    }

    #[test]
    fn masterstrap_null_entropy_accounts_rewrapped_and_corrupt_dest_protected() {
        let base = mk_fixture("ms-dpapi");
        let local = base.join("Local");
        let roaming = base.join("Roaming");
        let dest = roaming.join("Muttstrap");

        let codec = Win32DpapiCodec;
        let ms_dir = roaming.join("Masterstrap");
        fs::create_dir_all(&ms_dir).unwrap();
        let inner_json = serde_json::json!({
            "selected": 99,
            "accounts": [{
                "id": 99,
                "name": "ms_user",
                "display": "MS User",
                "cookie": "_|WARNING:-DO-NOT-SHARE-THIS.--ms-cookie",
                "versionProfileId": null,
                "note": ""
            }]
        })
        .to_string();
        let b64 = codec.protect(inner_json.as_bytes(), None).unwrap();
        fs::write(ms_dir.join("accounts.json"), serde_json::json!({"data": b64}).to_string()).unwrap();

        let src = detect_sources_in(&local, &roaming).into_iter().next().unwrap();
        let sel = ImportSelection {
            accounts: true,
            ..Default::default()
        };

        // Corrupt destination accounts.json must never be overwritten in Merge/Overwrite mode
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("accounts.json"), "{corrupt").unwrap();
        assert!(execute_import(&src, &sel, ImportMode::Merge, &dest).is_err());
        assert_eq!(fs::read_to_string(dest.join("accounts.json")).unwrap(), "{corrupt");

        // Replace snapshots corrupt file and writes valid re-wrapped v1 DPAPI accounts.json
        let rep = execute_import(&src, &sel, ImportMode::Replace, &dest).unwrap();
        assert!(rep.backup_dir.unwrap().join("accounts.json").is_file());
        let obj = read_json_object(&dest.join("accounts.json")).unwrap();
        assert_eq!(obj.get("version").and_then(Value::as_i64), Some(1));
        let dec = codec
            .unprotect(obj.get("data").and_then(Value::as_str).unwrap(), Some(MUTTSTRAP_ACCOUNT_ENTROPY))
            .unwrap();
        let inner: MuttstrapAccountInner = serde_json::from_slice(&dec).unwrap();
        assert_eq!(inner.selected, 99);
        assert_eq!(inner.accounts[0].name, "ms_user");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn settings_bridge_toggles_and_open_versions_manager_compile() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let base = mk_fixture("ui-bridge");
        let store = Arc::new(Settings::open(base.join("settings.json")));
        wire_settings_ui(&app, &store);
        let sb = app.global::<SettingsBridge>();
        sb.invoke_privacy_mode_toggled(true);
        sb.invoke_stream_mode_toggled(true);
        assert!(store.get_bool(privacy::SETTING_KEY, false));
        assert!(store.get_bool(STREAM_MODE_KEY, false));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn importer_detects_dot_fflagmanager_and_imports_discrete_presets_and_real_settings() {
        let base = mk_fixture("dot-fflagmanager");
        let local = base.join("Local");
        let roaming = base.join("Roaming");
        let home = base.join("Home");
        let dest = base.join("Dest");
        let ffm = home.join(".FFlagManager");
        fs::create_dir_all(&ffm).unwrap();
        fs::create_dir_all(&local).unwrap();
        fs::create_dir_all(&roaming).unwrap();

        fs::write(
            ffm.join("settings.json"),
            r#"{"close_to_tray":true,"fps_unlocker_enabled":true,"offset_discovery_enabled":true}"#,
        )
        .unwrap();
        fs::write(
            ffm.join("user_flags.json"),
            r#"[{"name":"DFlagDebugSkyGray","value":"True","type":"bool","enabled":true},{"name":"FFlagOff","value":"True","type":"bool","enabled":false}]"#,
        )
        .unwrap();
        fs::write(
            ffm.join("presets.json"),
            r##"[
                {"id":"ffm-1","name":"Comp A","color":"#00d4aa","added_at":1700000000,"flags":[{"name":"FFlagA","value":"True","type":"bool"}]},
                {"id":"ffm-2","name":"Comp B","color":"#ff6fb5","added_at":1700000001,"flags":[{"name":"FFlagB","value":"False","type":"bool"}]}
            ]"##,
        )
        .unwrap();

        let sources = detect_sources_with_home(&local, &roaming, Some(&home));
        let ffm_src = sources
            .iter()
            .find(|s| s.kind == SourceKind::FfmRfm && s.root == ffm)
            .expect("must detect ~/.FFlagManager as FfmRfm");

        let sel = ImportSelection {
            fast_flags: true,
            settings_and_fps: true,
            ..Default::default()
        };
        let _rep = execute_import(ffm_src, &sel, ImportMode::Overwrite, &dest).expect("import should succeed");

        let imported_flags: serde_json::Map<String, Value> =
            serde_json::from_str(&fs::read_to_string(dest.join("fastflags.json")).unwrap()).unwrap();
        assert_eq!(imported_flags.get("DFFlagDebugSkyGray").and_then(Value::as_str), Some("True"));
        assert!(!imported_flags.contains_key("FFlagOff"));
        // Presets must NOT be flattened into fastflags.json — they go into user-presets.json
        assert!(!imported_flags.contains_key("FFlagA"));
        let user_presets = crate::presets::load_user_presets(&dest.join("user-presets.json"));
        assert_eq!(user_presets.len(), 2);

        let imported_settings: serde_json::Map<String, Value> =
            serde_json::from_str(&fs::read_to_string(dest.join("settings.json")).unwrap()).unwrap();
        assert_eq!(imported_settings.get("minimizeToTray").and_then(Value::as_bool), Some(true));
        assert_eq!(imported_settings.get("unlock240GlobalFpsRequested").and_then(Value::as_i64), Some(9999));
        assert_eq!(imported_settings.get("unlock240GlobalFpsExplicitlySaved").and_then(Value::as_bool), Some(true));
        assert_eq!(imported_settings.get("liveFastFlagInjectionEnabled").and_then(Value::as_bool), Some(true));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn exploitstrap_tiling_and_launch_switches_map_to_muttstrap_keys() {
        let src: Map<String, Value> = serde_json::from_str(
            r#"{"UseFastFlagManager":true,"WindowTilingEnabled":true,"WindowTilingLayout":"Grid3x1","ConfirmLaunches":true}"#,
        )
        .unwrap();
        let mut out = Map::new();
        map_settings_object(SourceKind::Bloxstrap, &src, &mut out);
        assert_eq!(out.get("windowTileLayout").and_then(Value::as_str), Some("3x1"));
        assert!(!out.contains_key("windowTilingEnabled"));
        assert_eq!(out.get("confirmLaunches").and_then(Value::as_bool), Some(true));

        assert_eq!(exploitstrap_tile_layout(Some(&Value::from(1))), "2x2");
        assert_eq!(exploitstrap_tile_layout(Some(&Value::from(99))), "Auto");
        let off: Map<String, Value> = serde_json::from_str(r#"{"UseFastFlagManager":true,"WindowTilingEnabled":false}"#).unwrap();
        let mut out = Map::new();
        map_settings_object(SourceKind::Bloxstrap, &off, &mut out);
        assert!(!out.contains_key("windowTileLayout"));
    }
}
