//! Mods engine: reversible `OriginalFiles` sync, `ClientAppSettings.json` / path-traversal guard,
//! conflict guard, custom font (`families/*.json`), and `ModsPage` UI wiring.
//! Safety: zero external unpinned downloads (no `cocajola.com`), zero memory writes.
use crate::fastflags::{self, Flags};
use crate::log;
use crate::settings::{self, Settings};
use crate::{roblox, AppWindow, ModsPrefs};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const LOG_CAT: &str = "Mods";
const MAX_SETTINGS_BYTES: u64 = 256 * 1024;
const CURSOR_OPTIONS: [&str; 4] = ["Default", "From 2006", "From 2013", "Custom"];
const SHIFTLOCK_OPTIONS: [&str; 3] = ["Default", "Muttstrap", "Custom"];
const EMOJI_OPTIONS: [&str; 5] = ["Default", "Catmoji", "Windows 11", "Windows 10", "Windows 8.1"];
const BUILTIN_FONT_PRESETS: [&str; 5] = ["Default", "Minecraft", "Genshin Impact", "Mario", "Squid Game"];
/// Fonts that ship with Windows 10/11, offered by name in the font picker (files in %WINDIR%\Fonts).
/// Only the ones actually present are listed.
const WINDOWS_FONTS: [(&str, &str); 18] = [
    ("Arial", "arial.ttf"),
    ("Segoe UI", "segoeui.ttf"),
    ("Calibri", "calibri.ttf"),
    ("Comic Sans MS", "comic.ttf"),
    ("Consolas", "consola.ttf"),
    ("Verdana", "verdana.ttf"),
    ("Tahoma", "tahoma.ttf"),
    ("Trebuchet MS", "trebuc.ttf"),
    ("Georgia", "georgia.ttf"),
    ("Impact", "impact.ttf"),
    ("Times New Roman", "times.ttf"),
    ("Bahnschrift", "bahnschrift.ttf"),
    ("Ink Free", "Inkfree.ttf"),
    ("Segoe Script", "segoesc.ttf"),
    ("Segoe Print", "segoepr.ttf"),
    ("Gabriola", "Gabriola.ttf"),
    ("Palatino Linotype", "pala.ttf"),
    ("Lucida Console", "lucon.ttf"),
];

fn windows_font_file(name: &str) -> Option<PathBuf> {
    let (_, file) = WINDOWS_FONTS.iter().find(|(n, _)| n.eq_ignore_ascii_case(name))?;
    Some(PathBuf::from(std::env::var_os("WINDIR")?).join("Fonts").join(file))
}

/// One picker row: the saved value, the name shown, and the family its preview is drawn with.
fn font_choice(value: &str, mods_root: &Path) -> crate::FontChoice {
    let v = value.trim();
    let choice = |label: &str, family: &str, note: &str| crate::FontChoice {
        value: v.into(),
        label: label.into(),
        family: family.into(),
        note: note.into(),
    };
    if v.is_empty() || v.eq_ignore_ascii_case("default") {
        return crate::FontChoice { value: "Default".into(), label: "Default".into(), family: "".into(), note: "Roblox font".into() };
    }
    if let Some((name, _)) = WINDOWS_FONTS.iter().find(|(n, _)| n.eq_ignore_ascii_case(v)) {
        return choice(name, name, "Windows");
    }
    let family = font_candidates(v, mods_root)
        .into_iter()
        .find(|c| c.is_file() && has_font_ext(c))
        .and_then(|f| crate::font_preview::family_of(&f))
        .unwrap_or_default();
    if BUILTIN_FONT_PRESETS.iter().any(|p| p.eq_ignore_ascii_case(v)) {
        return choice(v, &family, "Preset");
    }
    let stem = Path::new(v).file_stem().map_or_else(|| v.to_owned(), |s| s.to_string_lossy().into_owned());
    choice(if family.is_empty() { &stem } else { &family }, &family, "Your file")
}

/// Fills the font picker and shows `current` as the selection.
fn show_font_choices(app: &AppWindow, mods_root: &Path, current: &str) {
    let p = app.global::<ModsPrefs>();
    let choices: Vec<crate::FontChoice> =
        available_font_candidates(mods_root).iter().map(|v| font_choice(v, mods_root)).collect();
    p.set_font_choices(ModelRc::from(Rc::new(VecModel::from(choices))));
    let shown = font_choice(current, mods_root);
    p.set_custom_font(shown.value);
    p.set_custom_font_label(shown.label);
    p.set_custom_font_family(shown.family);
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct ModsSettings {
    pub custom_font_path: String,
    pub cursor_type: String,
    pub shiftlock_name: String,
    pub old_avatar_editor_background: bool,
    pub old_character_sounds: bool,
    pub classic_death_sound: bool,
    pub emoji_type: String,
    pub fullbright: bool,
    pub dark_texture_rivals: bool,
    pub rainbow_ui: bool,
    pub lighting_overlays: bool,
    pub brightness: f64,
    pub motion_blur: bool,
    pub server_details: bool,
}

impl Default for ModsSettings {
    fn default() -> Self {
        Self {
            custom_font_path: String::new(),
            cursor_type: "Default".into(),
            shiftlock_name: "Default".into(),
            old_avatar_editor_background: false,
            old_character_sounds: false,
            classic_death_sound: false,
            emoji_type: "Default".into(),
            fullbright: false,
            dark_texture_rivals: false,
            rainbow_ui: false,
            lighting_overlays: false,
            brightness: 50.0,
            motion_blur: false,
            server_details: false,
        }
    }
}

impl ModsSettings {
    pub fn normalize(&mut self) {
        if self.custom_font_path.trim().eq_ignore_ascii_case("default") {
            self.custom_font_path.clear();
        } else {
            self.custom_font_path = self.custom_font_path.trim().to_owned();
        }
        if self.cursor_type.trim().is_empty() {
            self.cursor_type = "Default".into();
        }
        if self.shiftlock_name.trim().is_empty() {
            self.shiftlock_name = "Default".into();
        }
        if self.emoji_type.trim().is_empty() {
            self.emoji_type = "Default".into();
        }
        if !self.brightness.is_finite() {
            self.brightness = 50.0;
        }
        self.brightness = self.brightness.clamp(0.0, 100.0);
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ManifestEntry {
    pub rel_path: String,
    pub had_original: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct ModManifest {
    pub files: BTreeMap<String, ManifestEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModConflict {
    pub rel_path: String,
    pub builtin_source: String,
    pub manual_path: PathBuf,
    pub winner: &'static str,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModSyncReport {
    pub applied: usize,
    pub restored: usize,
    pub skipped_forbidden: Vec<String>,
    pub conflicts: Vec<ModConflict>,
    pub font_families_rewritten: usize,
}

pub fn mods_dir() -> PathBuf {
    settings::app_dir().join("Mods")
}

pub fn settings_path() -> PathBuf {
    settings::app_dir().join("mods-settings.json")
}

pub fn cursor_pack_dir() -> PathBuf {
    settings::app_dir().join("CursorPack")
}

/// Picked fonts are copied here so the choice survives the user deleting or moving the original.
pub fn font_pack_dir() -> PathBuf {
    settings::app_dir().join("FontPack")
}

const ASSET_CURSOR_2006_ARROW: &[u8] = include_bytes!("../assets/builtin_mods/cursor_2006_arrow.png");
const ASSET_CURSOR_2006_FAR: &[u8] = include_bytes!("../assets/builtin_mods/cursor_2006_far.png");
const ASSET_CURSOR_2013_ARROW: &[u8] = include_bytes!("../assets/builtin_mods/cursor_2013_arrow.png");
const ASSET_CURSOR_2013_FAR: &[u8] = include_bytes!("../assets/builtin_mods/cursor_2013_far.png");
const ASSET_SHIFTLOCK_MUTTSTRAP: &[u8] = include_bytes!("../assets/builtin_mods/shiftlock_muttstrap.png");
const ASSET_CLASSIC_OUCH: &[u8] = include_bytes!("../assets/builtin_mods/classic_ouch.ogg");
// Bloxstrap's own mod resources (MIT, see THIRD_PARTY_NOTICES.md): old avatar editor place and 2010s character sounds
const ASSET_OLD_AVATAR_BG: &[u8] = include_bytes!("../assets/builtin_mods/old_avatar_background.rbxl");
const ASSET_OLD_WALK: &[u8] = include_bytes!("../assets/builtin_mods/old_walk.mp3");
const ASSET_OLD_JUMP: &[u8] = include_bytes!("../assets/builtin_mods/old_jump.mp3");
const ASSET_OLD_GET_UP: &[u8] = include_bytes!("../assets/builtin_mods/old_get_up.mp3");
const ASSET_EMPTY_SOUND: &[u8] = include_bytes!("../assets/builtin_mods/empty.mp3");

/// Materializes clean bundled PNG cursors, shiftlock, sounds and the old avatar place into `root`
/// without overwriting any pre-existing user-customized files.
pub const BUNDLED_ASSET_COUNT: usize = 11;

pub fn materialize_bundled_assets(root: &Path) -> io::Result<usize> {
    let assets: [(&str, &[u8]); BUNDLED_ASSET_COUNT] = [
        ("CursorPack/From2006/ArrowCursor.png", ASSET_CURSOR_2006_ARROW),
        ("CursorPack/From2006/ArrowFarCursor.png", ASSET_CURSOR_2006_FAR),
        ("CursorPack/From2013/ArrowCursor.png", ASSET_CURSOR_2013_ARROW),
        ("CursorPack/From2013/ArrowFarCursor.png", ASSET_CURSOR_2013_FAR),
        ("CursorPack/Shiftlock/Muttstrap.png", ASSET_SHIFTLOCK_MUTTSTRAP),
        ("Sounds/classic_ouch.ogg", ASSET_CLASSIC_OUCH),
        ("Avatar/OldAvatarBackground.rbxl", ASSET_OLD_AVATAR_BG),
        ("Sounds/OldWalk.mp3", ASSET_OLD_WALK),
        ("Sounds/OldJump.mp3", ASSET_OLD_JUMP),
        ("Sounds/OldGetUp.mp3", ASSET_OLD_GET_UP),
        ("Sounds/Empty.mp3", ASSET_EMPTY_SOUND),
    ];
    let mut written = 0usize;
    for (rel, bytes) in assets {
        let dst = root.join(rel);
        if dst.is_file() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        settings::write_atomic(&dst, bytes)?;
        written += 1;
    }
    Ok(written)
}

pub fn builtin_mods_dir() -> PathBuf {
    settings::app_dir().join("BuiltInMods")
}

/// Emoji fonts Bloxstrap publishes (bloxstraplabs/rbxcustom-fontemojis). Fetched on first use and
/// installed only when the SHA-256 matches, so a changed or tampered file never lands in Roblox.
const EMOJI_BASE_URL: &str =
    "https://github.com/bloxstraplabs/rbxcustom-fontemojis/releases/download/my-phone-is-78-percent/";
const EMOJI_MAX_BYTES: u64 = 8 * 1024 * 1024;
const EMOJI_USER_AGENT: &str = concat!("Muttstrap/", env!("CARGO_PKG_VERSION"));
/// (option, file in `BuiltInMods\Emoji`, release asset, SHA-256)
const EMOJI_FONTS: [(&str, &str, &str, &str); 4] = [
    ("catmoji", "Catmoji.ttf", "Catmoji.ttf", "58d781ff4800ab10144a6fc0bb30479881f5048ecd57196148c9ab791fdab622"),
    ("windows 11", "Windows11.ttf", "Win1122H2SegoeUIEmoji.ttf", "4e3cec7d1995b6d74102c0b4669e4507ac35cbf9a9830a93ac14c6e40dfe36a9"),
    ("windows 10", "Windows10.ttf", "Win10April2018SegoeUIEmoji.ttf", "7c0244dd8eeb7c6bdecdfc3f9e59833527fc18a66d0295ce47339069692a2b4f"),
    ("windows 8.1", "Windows81.ttf", "Win8.1SegoeUIEmoji.ttf", "86be288eed6561684be645f671409210c914815e3833a0fc3b587cbf64c03928"),
];
static EMOJI_FETCHING: AtomicBool = AtomicBool::new(false);

/// `(local file, release asset, sha256)` for an emoji option; `None` for "Default".
fn emoji_font(option: &str) -> Option<(&'static str, &'static str, &'static str)> {
    let key = option.trim().to_ascii_lowercase();
    EMOJI_FONTS.iter().find(|(o, ..)| *o == key).map(|(_, local, remote, sha)| (*local, *remote, *sha))
}

/// True once the font for a non-default emoji option sits in `BuiltInMods\Emoji`.
pub fn emoji_font_ready(builtin_root: &Path, option: &str) -> bool {
    emoji_font(option).is_some_and(|(local, ..)| builtin_root.join("Emoji").join(local).is_file())
}

fn verify_emoji_font(bytes: &[u8], sha256_hex: &str) -> Result<(), String> {
    let got: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
    if !got.eq_ignore_ascii_case(sha256_hex) {
        return Err("Emoji font download did not match its pinned checksum; nothing was installed".into());
    }
    if !is_valid_font_bytes(bytes) {
        return Err("Downloaded emoji file is not a font; nothing was installed".into());
    }
    Ok(())
}

/// Puts the font for `option` into `BuiltInMods\Emoji`, downloading and verifying it once when missing.
pub fn ensure_emoji_font(builtin_root: &Path, option: &str) -> Result<(), String> {
    let Some((local, remote, sha)) = emoji_font(option) else { return Ok(()) };
    let dest = builtin_root.join("Emoji").join(local);
    if dest.is_file() {
        return Ok(());
    }
    let url = format!("{EMOJI_BASE_URL}{remote}");
    let agent = crate::http::build_agent(&url, EMOJI_USER_AGENT, Duration::from_secs(10), Duration::from_secs(60));
    let resp = agent.get(&url).call().map_err(|e| format!("Emoji font download failed: {e}"))?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .take(EMOJI_MAX_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Emoji font download failed: {e}"))?;
    verify_emoji_font(&bytes, sha)?;
    settings::write_atomic(&dest, &bytes).map_err(|e| format!("Cannot save emoji font: {e}"))
}

pub fn state_dir(build_dir: &Path) -> PathBuf {
    build_dir.join(".muttstrap-mods")
}

pub fn manifest_path(build_dir: &Path) -> PathBuf {
    state_dir(build_dir).join("manifest.json")
}

pub fn originals_dir(build_dir: &Path) -> PathBuf {
    state_dir(build_dir).join("OriginalFiles")
}

enum Disk {
    Missing,
    Read(ModsSettings),
    Unreadable,
}

fn read_settings_disk(path: &Path) -> Disk {
    let len = match fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Disk::Missing,
        Err(_) => return Disk::Unreadable,
    };
    if len == 0 {
        return Disk::Missing;
    }
    if len > MAX_SETTINGS_BYTES {
        return Disk::Unreadable;
    }
    let Ok(bytes) = fs::read(path) else {
        return Disk::Unreadable;
    };
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    match serde_json::from_slice::<Option<ModsSettings>>(body) {
        Ok(Some(mut v)) => {
            v.normalize();
            Disk::Read(v)
        }
        Ok(None) => Disk::Missing,
        Err(_) => Disk::Unreadable,
    }
}

pub fn load_settings(path: &Path) -> ModsSettings {
    match read_settings_disk(path) {
        Disk::Read(v) => v,
        _ => ModsSettings::default(),
    }
}

pub fn save_settings(path: &Path, next: &ModsSettings) -> Result<(), String> {
    let mut normalized = next.clone();
    normalized.normalize();
    let disk = read_settings_disk(path);
    if matches!(disk, Disk::Unreadable) {
        return Err("mods-settings.json is unreadable; left untouched".into());
    }
    if let Disk::Read(existing) = &disk {
        if existing == &normalized {
            return Ok(());
        }
    }
    let bytes = serde_json::to_vec_pretty(&normalized).map_err(|e| e.to_string())?;
    settings::write_atomic(path, &bytes).map_err(|e| e.to_string())
}

/// Hard protection guard: blocks `ClientSettings\ClientAppSettings.json` (any casing),
/// `AppSettings.xml`, executables/libraries/locks/meshes/backups, metadata markers,
/// and any `..` or rooted/drive path.
pub fn is_forbidden_mod_target(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return true;
    }
    let slash = trimmed.replace('\\', "/");
    if slash.starts_with('/') || slash.contains(':') {
        return true;
    }
    let p = Path::new(&slash);
    if p.is_absolute() {
        return true;
    }
    let mut segments: Vec<String> = Vec::new();
    for seg in slash.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return true;
        }
        segments.push(seg.to_ascii_lowercase());
    }
    if segments.is_empty() {
        return true;
    }
    if !p.components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir)) {
        return true;
    }
    let joined = segments.join("/");
    let file_name = segments.last().map(String::as_str).unwrap_or("");
    if segments[0] == ".muttstrap-mods" {
        return true;
    }
    if joined == "clientsettings/clientappsettings.json" || file_name == "clientappsettings.json" {
        return true;
    }
    if file_name == "appsettings.xml" || file_name == "readme.txt" || file_name == ".legacy-mods-migrated" {
        return true;
    }
    [".exe", ".dll", ".lock", ".mesh", ".bak"].iter().any(|ext| file_name.ends_with(ext))
}

fn normalize_key(rel: &str) -> String {
    rel.replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/")
        .to_ascii_lowercase()
}

fn normalize_rel(rel: &str) -> String {
    rel.replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// Checks if a file is a symlink or directory reparse point to prevent directory escape.
fn is_reparse_or_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

type ManualFilesMap = BTreeMap<String, (String, PathBuf)>;

fn collect_manual_files(mods_root: &Path) -> Result<(ManualFilesMap, Vec<String>), String> {
    let mut out = BTreeMap::new();
    let mut skipped = Vec::new();
    if !mods_root.is_dir() {
        return Ok((out, skipped));
    }
    let mut stack = vec![mods_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|e| format!("Cannot read {}: {e}", dir.display()))?;
        for entry in entries.flatten() {
            let p = entry.path();
            if is_reparse_or_symlink(&p) {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            if !p.is_file() {
                continue;
            }
            let Ok(rel) = p.strip_prefix(mods_root) else { continue };
            let rel_str = normalize_rel(&rel.to_string_lossy());
            if is_forbidden_mod_target(&rel_str) {
                skipped.push(rel_str);
                continue;
            }
            out.insert(normalize_key(&rel_str), (rel_str, p));
        }
    }
    Ok((out, skipped))
}

fn builtin_targets_for(settings: &ModsSettings) -> Vec<(String, &'static str)> {
    let mut targets = Vec::new();
    if !settings.custom_font_path.trim().is_empty() && !settings.custom_font_path.eq_ignore_ascii_case("default") {
        targets.push(("content/fonts/CustomFont.ttf".into(), "Custom Font"));
    }
    let cur = settings.cursor_type.trim();
    if !cur.is_empty() && !cur.eq_ignore_ascii_case("default") {
        targets.push(("content/textures/Cursors/KeyboardMouse/ArrowCursor.png".into(), "Classic Cursor"));
        targets.push(("content/textures/Cursors/KeyboardMouse/ArrowFarCursor.png".into(), "Classic Cursor"));
    }
    let sl = settings.shiftlock_name.trim();
    if !sl.is_empty() && !sl.eq_ignore_ascii_case("default") {
        targets.push(("content/textures/MouseLockedCursor.png".into(), "Custom Shiftlock"));
    }
    if settings.old_avatar_editor_background {
        targets.push(("ExtraContent/places/Mobile.rbxl".into(), "Old Avatar Editor Background"));
    }
    if settings.classic_death_sound {
        targets.push(("content/sounds/ouch.ogg".into(), "Classic Death Sound"));
    }
    if settings.old_character_sounds {
        for name in [
            "action_footsteps_plastic.mp3",
            "action_jump.mp3",
            "action_get_up.mp3",
            "action_falling.mp3",
            "action_jump_land.mp3",
            "action_swim.mp3",
            "impact_water.mp3",
        ] {
            targets.push((format!("content/sounds/{name}"), "Old Character Sounds"));
        }
    }
    let emoji = settings.emoji_type.trim();
    if !emoji.is_empty() && !emoji.eq_ignore_ascii_case("default") {
        targets.push(("content/fonts/TwemojiMozilla.ttf".into(), "Emoji Pack"));
    }
    targets
}

/// Conflict Guard: detects when a built-in mod option and a manual file in `Mods\` target
/// the same relative path. Built-in options win deterministically so UI selections remain predictable.
pub fn detect_mod_conflicts(mods_root: &Path, settings: &ModsSettings) -> Result<Vec<ModConflict>, String> {
    let (manual, _) = collect_manual_files(mods_root)?;
    let mut conflicts = Vec::new();
    let custom_font_active =
        !settings.custom_font_path.trim().is_empty() && !settings.custom_font_path.eq_ignore_ascii_case("default");

    for (rel, source) in builtin_targets_for(settings) {
        let key = normalize_key(&rel);
        if let Some((_, manual_path)) = manual.get(&key) {
            conflicts.push(ModConflict {
                rel_path: rel,
                builtin_source: source.into(),
                manual_path: manual_path.clone(),
                winner: "built-in",
            });
        }
    }
    if custom_font_active {
        for (key, (rel, manual_path)) in &manual {
            if key.starts_with("content/fonts/families/") && key.ends_with(".json") {
                conflicts.push(ModConflict {
                    rel_path: rel.clone(),
                    builtin_source: "Custom Font (families/*.json)".into(),
                    manual_path: manual_path.clone(),
                    winner: "built-in",
                });
            }
        }
    }
    Ok(conflicts)
}

pub fn format_conflict_warning(conflicts: &[ModConflict]) -> String {
    if conflicts.is_empty() {
        return String::new();
    }
    let items: Vec<String> = conflicts
        .iter()
        .take(3)
        .map(|c| format!("{} ({} overrides Mods\\)", c.rel_path, c.builtin_source))
        .collect();
    let extra = conflicts.len().saturating_sub(3);
    if extra > 0 {
        format!("Conflict detected: {} (+{extra} more; winner: built-in)", items.join("; "))
    } else {
        format!("Conflict detected: {} (winner: built-in)", items.join("; "))
    }
}

/// Validates font magic bytes (TrueType `0x00010000` / `true`, OpenType `OTTO`, TrueType collection `ttcf`).
pub fn is_valid_font_bytes(bytes: &[u8]) -> bool {
    if bytes.len() < 12 {
        return false;
    }
    matches!(&bytes[..4], b"\x00\x01\x00\x00" | b"OTTO" | b"ttcf" | b"true")
}

/// Validates PNG header and decodability.
pub fn is_valid_png(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n") && image::load_from_memory(bytes).is_ok()
}

/// Imports a custom shiftlock PNG into `%APPDATA%\Muttstrap\CursorPack\CustomShiftlock.png`.
pub fn import_custom_shiftlock(src: &Path, pack_dir: &Path) -> Result<PathBuf, String> {
    let bytes = fs::read(src).map_err(|e| format!("Cannot read {}: {e}", src.display()))?;
    if !is_valid_png(&bytes) {
        return Err("Custom shiftlock must be a valid PNG image".into());
    }
    let dest = pack_dir.join("CustomShiftlock.png");
    settings::write_atomic(&dest, &bytes).map_err(|e| format!("Cannot save custom shiftlock: {e}"))?;
    Ok(dest)
}

/// Imports a custom cursor PNG as both Roblox cursors (CursorPack\Custom\ArrowCursor.png and ArrowFarCursor.png).
pub fn import_custom_cursor(src: &Path, pack_dir: &Path) -> Result<(), String> {
    let bytes = fs::read(src).map_err(|e| format!("Cannot read {}: {e}", src.display()))?;
    if !is_valid_png(&bytes) {
        return Err("Custom cursor must be a valid PNG image".into());
    }
    for name in ["ArrowCursor.png", "ArrowFarCursor.png"] {
        settings::write_atomic(&pack_dir.join("Custom").join(name), &bytes)
            .map_err(|e| format!("Cannot save custom cursor: {e}"))?;
    }
    Ok(())
}

/// Returns embedded 32x32 cursor PNG bytes for built-in classic cursor styles when no local PNG override exists.
fn builtin_cursor_png(style: &str, far: bool) -> Vec<u8> {
    let is_2006 = style.eq_ignore_ascii_case("from 2006") || style.eq_ignore_ascii_case("from2006");
    match (is_2006, far) {
        (true, false) => ASSET_CURSOR_2006_ARROW.to_vec(),
        (true, true) => ASSET_CURSOR_2006_FAR.to_vec(),
        (false, false) => ASSET_CURSOR_2013_ARROW.to_vec(),
        (false, true) => ASSET_CURSOR_2013_FAR.to_vec(),
    }
}

/// Returns embedded 32x32 shiftlock crosshair PNG bytes.
fn builtin_shiftlock_png() -> Vec<u8> {
    ASSET_SHIFTLOCK_MUTTSTRAP.to_vec()
}

fn has_font_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ttf") || e.eq_ignore_ascii_case("otf"))
}

/// Validates a picked `.ttf`/`.otf` and copies it into `pack_dir` (kept as-is when already there).
pub fn import_custom_font(src: &Path, pack_dir: &Path) -> Result<PathBuf, String> {
    if !has_font_ext(src) || !src.is_file() {
        return Err("Select an existing .ttf or .otf font file".into());
    }
    let bytes = fs::read(src).map_err(|e| format!("Cannot read font file: {e}"))?;
    if !is_valid_font_bytes(&bytes) {
        return Err("Selected file is not a valid TrueType/OpenType font".into());
    }
    let Some(name) = src.file_name() else {
        return Err("Select an existing .ttf or .otf font file".into());
    };
    let dest = pack_dir.join(name);
    if fs::canonicalize(src).ok() != fs::canonicalize(&dest).ok() {
        settings::write_atomic(&dest, &bytes).map_err(|e| format!("Cannot save custom font: {e}"))?;
    }
    Ok(dest)
}

fn resolve_font_bytes(spec: &str, mods_root: &Path) -> Result<Option<Vec<u8>>, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        return Ok(None);
    }
    for cand in font_candidates(trimmed, mods_root) {
        if cand.is_file() {
            if !has_font_ext(&cand) {
                return Err(format!("Font must be .ttf or .otf: {}", cand.display()));
            }
            let bytes = fs::read(&cand).map_err(|e| format!("Cannot read font {}: {e}", cand.display()))?;
            if !is_valid_font_bytes(&bytes) {
                return Err(format!("Invalid font header in {}", cand.display()));
            }
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}

/// Where a font spec (full path, file name, or preset name) may live, in lookup order.
fn font_candidates(trimmed: &str, mods_root: &Path) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let p = PathBuf::from(trimmed);
    if p.is_file() {
        candidates.push(p);
    } else {
        candidates.push(mods_root.join(trimmed));
        candidates.push(mods_root.join("Fonts").join(trimmed));
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(PathBuf::from(local).join("Microsoft").join("Windows").join("Fonts").join(trimmed));
        }
        if let Some(win) = std::env::var_os("WINDIR") {
            candidates.push(PathBuf::from(win).join("Fonts").join(trimmed));
        }
        // Map friendly preset names to common bundled/Windows font files if placed in Mods\Fonts\
        let slug = match trimmed.to_ascii_lowercase().as_str() {
            "minecraft" => Some("Minecraft.ttf"),
            "genshin impact" => Some("GenshinImpact.ttf"),
            "mario" => Some("Mario.ttf"),
            "squid game" => Some("SquidGame.ttf"),
            _ => None,
        };
        if let Some(s) = slug {
            candidates.push(mods_root.join(s));
            candidates.push(mods_root.join("Fonts").join(s));
            candidates.push(builtin_mods_dir().join("Font").join(s));
        }
        if let Some(win_font) = windows_font_file(trimmed) {
            candidates.push(win_font);
        }
    }
    candidates
}

/// Rewrites `faces[].assetId` -> `"rbxasset://fonts/CustomFont.ttf"` in a Roblox font family JSON.
pub fn rewrite_font_family_json(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let mut doc: serde_json::Value = serde_json::from_slice(body).map_err(|e| format!("Invalid font family JSON: {e}"))?;
    let Some(obj) = doc.as_object_mut() else {
        return Err("Font family JSON root must be an object".into());
    };
    if let Some(faces) = obj.get_mut("faces").and_then(|v| v.as_array_mut()) {
        for face in faces {
            if let Some(face_obj) = face.as_object_mut() {
                face_obj.insert("assetId".into(), serde_json::Value::String("rbxasset://fonts/CustomFont.ttf".into()));
            }
        }
    }
    serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())
}

fn load_manifest(path: &Path) -> ModManifest {
    let Ok(bytes) = fs::read(path) else {
        return ModManifest::default();
    };
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    serde_json::from_slice(body).unwrap_or_default()
}

fn prune_empty_parents(start: Option<&Path>, stop_at: &Path) {
    let mut cur = start.map(Path::to_path_buf);
    while let Some(dir) = cur {
        if dir == stop_at || !dir.starts_with(stop_at) {
            break;
        }
        let is_empty = fs::read_dir(&dir).is_ok_and(|mut it| it.next().is_none());
        if !is_empty {
            break;
        }
        if fs::remove_dir(&dir).is_err() {
            break;
        }
        cur = dir.parent().map(Path::to_path_buf);
    }
}

/// Restores a single tracked entry from `OriginalFiles` (or deletes it if newly added).
fn restore_entry(build_dir: &Path, orig_dir: &Path, entry: &ManifestEntry) -> Result<(), String> {
    let target = build_dir.join(&entry.rel_path);
    let backup = orig_dir.join(&entry.rel_path);
    if entry.had_original && backup.is_file() {
        let bytes = fs::read(&backup).map_err(|e| format!("Cannot read backup {}: {e}", backup.display()))?;
        settings::write_atomic(&target, &bytes).map_err(|e| format!("Cannot restore {}: {e}", target.display()))?;
        let _ = fs::remove_file(&backup);
        prune_empty_parents(backup.parent(), orig_dir);
    } else if target.is_file() {
        fs::remove_file(&target).map_err(|e| format!("Cannot delete added mod {}: {e}", target.display()))?;
        prune_empty_parents(target.parent(), build_dir);
        if backup.is_file() {
            let _ = fs::remove_file(&backup);
        }
    }
    Ok(())
}

/// Applies all desired manual + built-in mods to `build_dir` with reversible `OriginalFiles` backups,
/// and restores any previously tracked files that are no longer active.
pub fn sync_mods(
    build_dir: &Path,
    mods_root: &Path,
    cursor_root: &Path,
    settings: &ModsSettings,
) -> Result<ModSyncReport, String> {
    if !build_dir.is_dir() {
        return Err(format!("Roblox build directory not found: {}", build_dir.display()));
    }
    let mut report = ModSyncReport::default();
    let (manual, skipped) = collect_manual_files(mods_root)?;
    report.skipped_forbidden = skipped;
    report.conflicts = detect_mod_conflicts(mods_root, settings)?;

    let mut wanted: BTreeMap<String, (String, Vec<u8>)> = BTreeMap::new();
    for (key, (rel, path)) in manual {
        let bytes = fs::read(&path).map_err(|e| format!("Cannot read mod {}: {e}", path.display()))?;
        wanted.insert(key, (rel, bytes));
    }

    // Built-in Classic Cursors
    let cur = settings.cursor_type.trim();
    if !cur.is_empty() && !cur.eq_ignore_ascii_case("default") {
        let folder = if cur.eq_ignore_ascii_case("from 2006") || cur.eq_ignore_ascii_case("from2006") {
            "From2006"
        } else if cur.eq_ignore_ascii_case("from 2013") || cur.eq_ignore_ascii_case("from2013") {
            "From2013"
        } else {
            cur
        };
        for (idx, fname) in ["ArrowCursor.png", "ArrowFarCursor.png"].iter().enumerate() {
            let custom_path = cursor_root.join(folder).join(fname);
            let builtin_path = builtin_mods_dir().join("CursorPack").join(folder).join(fname);
            let disk_cand = if custom_path.is_file() {
                Some(custom_path)
            } else if builtin_path.is_file() {
                Some(builtin_path)
            } else {
                None
            };
            let bytes = match disk_cand {
                Some(ref p) => {
                    let b = fs::read(p).map_err(|e| format!("Cannot read {}: {e}", p.display()))?;
                    if is_valid_png(&b) {
                        b
                    } else if cur.eq_ignore_ascii_case("custom") {
                        log::line(LOG_CAT, &format!("Skipping invalid cursor PNG: {}", p.display()));
                        continue;
                    } else {
                        log::line(LOG_CAT, &format!("Invalid cursor PNG {}; falling back to bundled.", p.display()));
                        builtin_cursor_png(cur, idx == 1)
                    }
                }
                None if cur.eq_ignore_ascii_case("custom") => continue,
                None => builtin_cursor_png(cur, idx == 1),
            };
            let rel = format!("content/textures/Cursors/KeyboardMouse/{fname}");
            wanted.insert(normalize_key(&rel), (rel, bytes));
        }
    }

    // Built-in / Custom Shiftlock
    let sl = settings.shiftlock_name.trim();
    if !sl.is_empty() && !sl.eq_ignore_ascii_case("default") {
        let custom_sl = cursor_root.join("CustomShiftlock.png");
        let bytes = if sl.eq_ignore_ascii_case("custom") {
            match custom_sl.is_file().then(|| fs::read(&custom_sl)).transpose().map_err(|e| e.to_string())? {
                Some(b) if is_valid_png(&b) => Some(b),
                Some(_) => {
                    log::line(LOG_CAT, "Skipping invalid CustomShiftlock.png (not a valid PNG).");
                    None
                }
                None => None,
            }
        } else {
            let preset_sl = cursor_root.join("Shiftlock").join(format!("{sl}.png"));
            let builtin_sl = builtin_mods_dir().join("CursorPack").join("Shiftlock").join(format!("{sl}.png"));
            let disk_cand = if preset_sl.is_file() {
                Some(preset_sl)
            } else if builtin_sl.is_file() {
                Some(builtin_sl)
            } else {
                None
            };
            match disk_cand {
                Some(ref p) => {
                    let b = fs::read(p).map_err(|e| e.to_string())?;
                    if is_valid_png(&b) {
                        Some(b)
                    } else {
                        log::line(LOG_CAT, &format!("Invalid shiftlock PNG {}; falling back to bundled.", p.display()));
                        Some(builtin_shiftlock_png())
                    }
                }
                None => Some(builtin_shiftlock_png()),
            }
        };
        if let Some(bytes) = bytes {
            let rel = "content/textures/MouseLockedCursor.png".to_owned();
            wanted.insert(normalize_key(&rel), (rel, bytes));
        }
    }

    // Local optional packs (Old Avatar Background, Sounds, Emoji) from BuiltInMods\ if present
    let builtin_root = builtin_mods_dir();
    if settings.old_avatar_editor_background {
        let src = builtin_root.join("Avatar").join("OldAvatarBackground.rbxl");
        if src.is_file() {
            let rel = "ExtraContent/places/Mobile.rbxl".to_owned();
            let bytes = fs::read(&src).map_err(|e| format!("Cannot read {}: {e}", src.display()))?;
            wanted.insert(normalize_key(&rel), (rel, bytes));
        }
    }
    if settings.classic_death_sound {
        let custom_ouch = builtin_root.join("Sounds").join("classic_ouch.ogg");
        let bytes = if custom_ouch.is_file() {
            let b = fs::read(&custom_ouch).map_err(|e| format!("Cannot read {}: {e}", custom_ouch.display()))?;
            if b.starts_with(b"OggS") {
                b
            } else {
                log::line(LOG_CAT, "Custom classic_ouch.ogg is not a valid Ogg file; falling back to bundled.");
                ASSET_CLASSIC_OUCH.to_vec()
            }
        } else {
            ASSET_CLASSIC_OUCH.to_vec()
        };
        if bytes.starts_with(b"OggS") {
            let rel = "content/sounds/ouch.ogg".to_owned();
            wanted.insert(normalize_key(&rel), (rel, bytes));
        }
    }
    if settings.old_character_sounds {
        let sound_map = [
            ("action_footsteps_plastic.mp3", "OldWalk.mp3"),
            ("action_jump.mp3", "OldJump.mp3"),
            ("action_get_up.mp3", "OldGetUp.mp3"),
            ("action_falling.mp3", "Empty.mp3"),
            ("action_jump_land.mp3", "Empty.mp3"),
            ("action_swim.mp3", "Empty.mp3"),
            ("impact_water.mp3", "Empty.mp3"),
        ];
        for (target_name, src_name) in sound_map {
            let src = builtin_root.join("Sounds").join(src_name);
            if src.is_file() {
                let rel = format!("content/sounds/{target_name}");
                let bytes = fs::read(&src).map_err(|e| format!("Cannot read {}: {e}", src.display()))?;
                wanted.insert(normalize_key(&rel), (rel, bytes));
            }
        }
    }
    let emoji = settings.emoji_type.trim();
    if !emoji.is_empty() && !emoji.eq_ignore_ascii_case("default") {
        if let Some((f, ..)) = emoji_font(emoji) {
            if let Err(e) = ensure_emoji_font(&builtin_root, emoji) {
                log::line(LOG_CAT, &e);
            }
            let src = builtin_root.join("Emoji").join(f);
            if src.is_file() {
                let rel = "content/fonts/TwemojiMozilla.ttf".to_owned();
                let bytes = fs::read(&src).map_err(|e| format!("Cannot read {}: {e}", src.display()))?;
                wanted.insert(normalize_key(&rel), (rel, bytes));
            }
        }
    }

    // Custom Font: copy CustomFont.ttf and rewrite content/fonts/families/*.json
    if let Some(font_bytes) = resolve_font_bytes(&settings.custom_font_path, mods_root)? {
        let rel = "content/fonts/CustomFont.ttf".to_owned();
        wanted.insert(normalize_key(&rel), (rel, font_bytes));
    }

    let man_path = manifest_path(build_dir);
    let orig_dir = originals_dir(build_dir);
    let mut manifest = load_manifest(&man_path);

    // If CustomFont.ttf is wanted, rewrite content/fonts/families/*.json (reading stock backup if already tracked!)
    let custom_font_wanted = wanted.contains_key("content/fonts/customfont.ttf");
    if custom_font_wanted {
        let families_dir = build_dir.join("content").join("fonts").join("families");
        if families_dir.is_dir() {
            let mut family_files: Vec<PathBuf> = fs::read_dir(&families_dir)
                .map_err(|e| format!("Cannot read {}: {e}", families_dir.display()))?
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("json")))
                .collect();
            family_files.sort();
            for fpath in family_files {
                let Some(fname) = fpath.file_name().and_then(|s| s.to_str()) else { continue };
                let rel = format!("content/fonts/families/{fname}");
                let key = normalize_key(&rel);
                let backup = orig_dir.join(&rel);
                // Read original from OriginalFiles if already backed up so re-syncs are idempotent.
                let source_bytes = if manifest.files.get(&key).is_some_and(|m| m.had_original) && backup.is_file() {
                    fs::read(&backup).map_err(|e| format!("Cannot read {}: {e}", backup.display()))?
                } else {
                    fs::read(&fpath).map_err(|e| format!("Cannot read {}: {e}", fpath.display()))?
                };
                if let Ok(rewritten) = rewrite_font_family_json(&source_bytes) {
                    wanted.insert(key, (rel, rewritten));
                    report.font_families_rewritten += 1;
                }
            }
        }
    }

    // Step 1: Restore any tracked file no longer in `wanted`
    let stale_keys: Vec<String> = manifest.files.keys().filter(|k| !wanted.contains_key(*k)).cloned().collect();
    for key in stale_keys {
        if let Some(entry) = manifest.files.remove(&key) {
            restore_entry(build_dir, &orig_dir, &entry)?;
            report.restored += 1;
        }
    }

    // Step 2: Back up originals (if not yet tracked) and write wanted files
    for (key, (rel, bytes)) in wanted {
        if is_forbidden_mod_target(&rel) {
            report.skipped_forbidden.push(rel);
            continue;
        }
        let target = build_dir.join(&rel);
        let backup = orig_dir.join(&rel);
        if let std::collections::btree_map::Entry::Vacant(entry) = manifest.files.entry(key) {
            let had_original = target.is_file();
            if had_original {
                let orig_bytes = fs::read(&target).map_err(|e| format!("Cannot read stock {}: {e}", target.display()))?;
                settings::write_atomic(&backup, &orig_bytes).map_err(|e| format!("Cannot back up {}: {e}", backup.display()))?;
            }
            entry.insert(ManifestEntry { rel_path: rel, had_original });
        }
        if fs::read(&target).ok().as_deref() != Some(bytes.as_slice()) {
            settings::write_atomic(&target, &bytes).map_err(|e| format!("Cannot write mod {}: {e}", target.display()))?;
        }
        report.applied += 1;
    }

    let man_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    settings::write_atomic(&man_path, &man_bytes).map_err(|e| format!("Cannot save mod manifest: {e}"))?;
    Ok(report)
}

/// Undoes every tracked modification on `build_dir` using `OriginalFiles`.
pub fn restore_mods(build_dir: &Path) -> Result<usize, String> {
    let man_path = manifest_path(build_dir);
    let orig_dir = originals_dir(build_dir);
    if !man_path.is_file() {
        return Ok(0);
    }
    let manifest = load_manifest(&man_path);
    let mut restored = 0;
    for entry in manifest.files.values() {
        restore_entry(build_dir, &orig_dir, entry)?;
        restored += 1;
    }
    let _ = fs::remove_file(&man_path);
    prune_empty_parents(Some(&orig_dir), &state_dir(build_dir));
    Ok(restored)
}

/// Syncs a custom mods root (e.g. `%APPDATA%\Muttstrap\StudioMods\`) into a target build folder.
pub fn sync_custom_dir(custom_mods_root: &Path, build_dir: &Path) -> Result<ModSyncReport, String> {
    sync_mods(build_dir, custom_mods_root, &cursor_pack_dir(), &ModsSettings::default())
}

/// Syncs active mods for the given Roblox player build on launch or explicit sync.
pub fn sync_for_build(build_dir: &Path) -> Result<ModSyncReport, String> {
    let _ = materialize_bundled_assets(&builtin_mods_dir());
    let settings = load_settings(&settings_path());
    let report = sync_mods(build_dir, &mods_dir(), &cursor_pack_dir(), &settings)?;
    for skipped in &report.skipped_forbidden {
        log::line(LOG_CAT, &format!("Blocked forbidden mod target: {skipped}"));
    }
    for conflict in &report.conflicts {
        log::line(
            LOG_CAT,
            &format!("Mod conflict on {}: {} overrides Mods\\ file", conflict.rel_path, conflict.builtin_source),
        );
    }
    log::line(
        LOG_CAT,
        &format!(
            "Mods synced: {} applied, {} restored, {} font families",
            report.applied, report.restored, report.font_families_rewritten
        ),
    );
    Ok(report)
}

/// Adds mod-driven FastFlags (`Fullbright`, `Motion Blur`, `Rainbow UI`).
pub fn merge_flags(settings: &ModsSettings, flags: &mut Flags) {
    if settings.fullbright {
        fastflags::put(flags, "FFlagDebugRenderForceFullbright", "True");
    }
    if settings.motion_blur {
        fastflags::put(flags, "FFlagDebugGraphicsDisableMotionBlur", "False");
    }
    if settings.rainbow_ui {
        fastflags::put(flags, "FFlagDebugDisplayUnthemedInstances", "True");
    }
}

/// Loads `mods-settings.json` for `fastflags::overlay` if present.
pub fn load_for_overlay() -> Option<ModsSettings> {
    let p = settings_path();
    p.is_file().then(|| load_settings(&p))
}

/// Discovers installed `.ttf`/`.otf` fonts in `%APPDATA%\Muttstrap\Mods` and Windows Fonts for the font picker.
pub fn available_font_candidates(mods_root: &Path) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for preset in BUILTIN_FONT_PRESETS {
        // a preset whose font file is not present would silently do nothing, so it is only listed once found
        let available = preset == "Default" || font_candidates(preset, mods_root).iter().any(|c| c.is_file());
        if available {
            seen.insert(preset.to_ascii_lowercase());
            out.push(preset.to_owned());
        }
    }
    for (name, _) in WINDOWS_FONTS {
        if windows_font_file(name).is_some_and(|p| p.is_file()) {
            out.push(name.to_owned());
        }
    }
    let mut scan = Vec::new();
    scan.push(font_pack_dir());
    scan.push(mods_root.to_path_buf());
    scan.push(mods_root.join("Fonts"));
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        scan.push(PathBuf::from(local).join("Microsoft").join("Windows").join("Fonts"));
    }
    let mut files = Vec::new();
    for dir in scan {
        if let Ok(rd) = fs::read_dir(dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_file() && has_font_ext(&p) {
                    let s = p.to_string_lossy().into_owned();
                    if seen.insert(s.to_ascii_lowercase()) {
                        files.push(s);
                    }
                }
            }
        }
    }
    files.sort();
    out.extend(files);
    out
}

fn show_ui(app: &AppWindow, s: &ModsSettings, mods_root: &Path) {
    let p = app.global::<ModsPrefs>();
    show_font_choices(app, mods_root, &s.custom_font_path);
    p.set_cursor_options(ModelRc::from(Rc::new(VecModel::from(
        CURSOR_OPTIONS.iter().map(|v| SharedString::from(*v)).collect::<Vec<_>>(),
    ))));
    p.set_shiftlock_options(ModelRc::from(Rc::new(VecModel::from(
        SHIFTLOCK_OPTIONS.iter().map(|v| SharedString::from(*v)).collect::<Vec<_>>(),
    ))));
    p.set_emoji_options(ModelRc::from(Rc::new(VecModel::from(
        EMOJI_OPTIONS.iter().map(|v| SharedString::from(*v)).collect::<Vec<_>>(),
    ))));

    p.set_cursor_type(s.cursor_type.as_str().into());
    p.set_shiftlock_name(s.shiftlock_name.as_str().into());
    p.set_old_avatar_bg(s.old_avatar_editor_background);
    p.set_old_sounds(s.old_character_sounds);
    p.set_classic_death_sound(s.classic_death_sound);
    p.set_emoji_type(s.emoji_type.as_str().into());
    p.set_fullbright(s.fullbright);
    p.set_dark_texture(s.dark_texture_rivals);
    p.set_rainbow_ui(s.rainbow_ui);
    p.set_lighting_overlays(s.lighting_overlays);
    p.set_brightness(s.brightness as f32);
    p.set_motion_blur(s.motion_blur);
    p.set_server_details(s.server_details);
    p.set_emoji_pack_ready(emoji_font_ready(&builtin_mods_dir(), &s.emoji_type));
    refresh_conflicts_ui(app, s, mods_root);
}

fn read_ui(app: &AppWindow) -> ModsSettings {
    let p = app.global::<ModsPrefs>();
    let font = p.get_custom_font().to_string();
    let mut s = ModsSettings {
        custom_font_path: if font.eq_ignore_ascii_case("default") { String::new() } else { font },
        cursor_type: p.get_cursor_type().to_string(),
        shiftlock_name: p.get_shiftlock_name().to_string(),
        old_avatar_editor_background: p.get_old_avatar_bg(),
        old_character_sounds: p.get_old_sounds(),
        classic_death_sound: p.get_classic_death_sound(),
        emoji_type: p.get_emoji_type().to_string(),
        fullbright: p.get_fullbright(),
        dark_texture_rivals: p.get_dark_texture(),
        rainbow_ui: p.get_rainbow_ui(),
        lighting_overlays: p.get_lighting_overlays(),
        brightness: f64::from(p.get_brightness()),
        motion_blur: p.get_motion_blur(),
        server_details: p.get_server_details(),
    };
    s.normalize();
    s
}

/// Shows whether the chosen emoji font is ready, and fetches it in the background when it is not.
fn refresh_emoji(app: &AppWindow, option: &str) {
    let root = builtin_mods_dir();
    let p = app.global::<ModsPrefs>();
    let ready = emoji_font_ready(&root, option);
    p.set_emoji_pack_ready(ready);
    if ready || emoji_font(option).is_none() || EMOJI_FETCHING.swap(true, Ordering::SeqCst) {
        return;
    }
    p.set_sync_status(format!("Downloading the {} emoji font…", option.trim()).into());
    let option = option.to_owned();
    let weak = app.as_weak();
    std::thread::spawn(move || {
        let result = ensure_emoji_font(&root, &option);
        EMOJI_FETCHING.store(false, Ordering::SeqCst);
        let _ = weak.upgrade_in_event_loop(move |app| {
            let p = app.global::<ModsPrefs>();
            match result {
                Ok(()) => p.set_sync_status(format!("{} emoji font ready.", option.trim()).into()),
                Err(e) => {
                    log::line(LOG_CAT, &e);
                    p.set_sync_status(e.into());
                }
            }
            // the selection may have changed while downloading
            refresh_emoji(&app, &p.get_emoji_type());
        });
    });
}

fn refresh_conflicts_ui(app: &AppWindow, s: &ModsSettings, mods_root: &Path) {
    let p = app.global::<ModsPrefs>();
    let warning = match detect_mod_conflicts(mods_root, s) {
        Ok(list) => format_conflict_warning(&list),
        Err(e) => e,
    };
    p.set_conflict_warning(warning.into());
}

pub fn save(app: &AppWindow) -> bool {
    let s = read_ui(app);
    if let Err(e) = save_settings(&settings_path(), &s) {
        log::line(LOG_CAT, &format!("Save failed: {e}"));
        return false;
    }
    true
}

pub fn wire(app: &AppWindow, store: &Arc<Settings>) {
    let initial = load_settings(&settings_path());
    show_ui(app, &initial, &mods_dir());

    let p = app.global::<ModsPrefs>();
    let weak = app.as_weak();
    let store_c = store.clone();
    p.on_changed(move || {
        let Some(app) = weak.upgrade() else { return };
        let s = read_ui(&app);
        refresh_conflicts_ui(&app, &s, &mods_dir());
        refresh_emoji(&app, &s.emoji_type);
        crate::flag_editor::refresh_count_with(&app, &store_c, Some(&s));
    });

    let weak = app.as_weak();
    p.on_remove_custom_font(move || {
        let Some(app) = weak.upgrade() else { return };
        let p = app.global::<ModsPrefs>();
        p.set_custom_font("Default".into());
        p.set_custom_font_label("Default".into());
        p.set_custom_font_family("".into());
        p.invoke_changed();
    });

    let weak = app.as_weak();
    p.on_apply_custom_font_path(move |raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return "Enter a .ttf or .otf file path".into();
        }
        let dest = match import_custom_font(Path::new(trimmed), &font_pack_dir()) {
            Ok(dest) => dest,
            Err(e) => return e.into(),
        };
        if let Some(app) = weak.upgrade() {
            show_font_choices(&app, &mods_dir(), &dest.to_string_lossy());
            app.global::<ModsPrefs>().invoke_changed();
        }
        "".into()
    });

    p.on_browse_path(|kind| {
        let picked = if kind == "custom-font" {
            crate::win::file_dialog::pick_file("Choose a font", "Fonts (*.ttf;*.otf)\0*.ttf;*.otf\0")
        } else {
            let title = if kind == "custom-cursor" { "Choose a cursor image" } else { "Choose a shiftlock image" };
            crate::win::file_dialog::pick_file(title, "PNG images (*.png)\0*.png\0")
        };
        picked.unwrap_or_default().into()
    });

    let weak = app.as_weak();
    p.on_apply_custom_cursor_path(move |raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return "Enter a .png file path".into();
        }
        if let Err(e) = import_custom_cursor(Path::new(trimmed), &cursor_pack_dir()) {
            return e.into();
        }
        if let Some(app) = weak.upgrade() {
            let p = app.global::<ModsPrefs>();
            p.set_cursor_type("Custom".into());
            p.invoke_changed();
        }
        "".into()
    });

    let weak = app.as_weak();
    p.on_apply_custom_shiftlock_path(move |raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return "Enter a .png file path".into();
        }
        if let Err(e) = import_custom_shiftlock(Path::new(trimmed), &cursor_pack_dir()) {
            return e.into();
        }
        if let Some(app) = weak.upgrade() {
            let p = app.global::<ModsPrefs>();
            p.set_shiftlock_name("Custom".into());
            p.invoke_changed();
        }
        "".into()
    });

    let weak = app.as_weak();
    p.on_sync_now(move || {
        let Some(app) = weak.upgrade() else { return };
        let s = read_ui(&app);
        let _ = save_settings(&settings_path(), &s);
        let p = app.global::<ModsPrefs>();
        let Some(exe) = roblox::find_player() else {
            p.set_sync_status("Roblox is not installed yet — settings saved for next launch.".into());
            return;
        };
        let Some(build_dir) = exe.parent() else { return };
        match sync_mods(build_dir, &mods_dir(), &cursor_pack_dir(), &s) {
            Ok(rep) => {
                p.set_sync_status(
                    format!("Synced {} mod file(s), restored {}, {} font families.", rep.applied, rep.restored, rep.font_families_rewritten)
                        .into(),
                );
                refresh_conflicts_ui(&app, &s, &mods_dir());
            }
            Err(e) => p.set_sync_status(format!("Mod sync failed: {e}").into()),
        }
    });

    let weak = app.as_weak();
    p.on_restore_originals(move || {
        let Some(app) = weak.upgrade() else { return };
        let p = app.global::<ModsPrefs>();
        let Some(exe) = roblox::find_player() else {
            p.set_sync_status("Roblox is not installed yet — nothing to restore.".into());
            return;
        };
        let Some(build_dir) = exe.parent() else { return };
        match restore_mods(build_dir) {
            Ok(n) => p.set_sync_status(format!("Restored {n} original Roblox file(s).").into()),
            Err(e) => p.set_sync_status(format!("Restore failed: {e}").into()),
        }
    });

    app.on_open_mods_folder(|| {
        let dir = mods_dir();
        let _ = fs::create_dir_all(&dir);
        let _ = std::process::Command::new("explorer").arg(&dir).spawn();
    });

    p.on_open_builtin_mods_folder(|| {
        let dir = builtin_mods_dir();
        let _ = materialize_bundled_assets(&dir);
        let _ = fs::create_dir_all(&dir);
        let _ = std::process::Command::new("explorer").arg(&dir).spawn();
    });

    let weak = app.as_weak();
    app.on_open_mods_help(move || {
        if let Some(app) = weak.upgrade() {
            app.global::<ModsPrefs>().set_dialog("help".into());
        }
    });

    let weak = app.as_weak();
    app.on_open_mods_compat(move || {
        if let Some(exe) = roblox::find_player() {
            if !open_file_properties(&exe, "Compatibility") {
                if let Some(app) = weak.upgrade() {
                    app.global::<ModsPrefs>().set_sync_status("Could not open Windows Compatibility dialog.".into());
                }
            }
        } else if let Some(app) = weak.upgrade() {
            app.global::<ModsPrefs>()
                .set_sync_status("Install/launch Roblox once to configure Compatibility settings.".into());
        }
    });
}

fn open_file_properties(path: &Path, page: &str) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{SHObjectProperties, SHOP_FILEPATH};
    let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let wide_page: Vec<u16> = page.encode_utf16().chain([0]).collect();
    // SAFETY: both pointers are NUL-terminated UTF-16 strings outliving the call.
    unsafe { SHObjectProperties(std::ptr::null_mut(), SHOP_FILEPATH as u32, wide_path.as_ptr(), wide_page.as_ptr()) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_cursor_import_writes_both_cursors_and_rejects_non_png() {
        let root = std::env::temp_dir().join(format!("muttstrap-cursor-{}", std::process::id()));
        let src = root.join("mine.png");
        fs::create_dir_all(&root).unwrap();
        fs::write(&src, ASSET_CURSOR_2013_ARROW).unwrap();
        import_custom_cursor(&src, &root.join("pack")).unwrap();
        for name in ["ArrowCursor.png", "ArrowFarCursor.png"] {
            assert_eq!(fs::read(root.join("pack").join("Custom").join(name)).unwrap(), ASSET_CURSOR_2013_ARROW);
        }
        fs::write(&src, b"nope").unwrap();
        assert!(import_custom_cursor(&src, &root.join("pack")).is_err());
        fs::remove_dir_all(&root).ok();
    }

    fn temp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("muttstrap-mods-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn forbidden_mod_targets_are_blocked() {
        for bad in [
            r"ClientSettings\ClientAppSettings.json",
            "clientsettings/clientappsettings.json",
            "CLIENTSETTINGS\\ClientAppSettings.JSON",
            "ClientAppSettings.json",
            "AppSettings.xml",
            "appsettings.xml",
            "RobloxPlayerBeta.exe",
            "content/bad.dll",
            "content/test.lock",
            "content/test.mesh",
            "content/test.bak",
            "content/file.muttstrap.bak",
            "README.txt",
            ".legacy-mods-migrated",
            "../evil.png",
            r"sub\..\..\evil.png",
            r"C:\Windows\System32\calc.exe",
            "/etc/passwd",
            ".muttstrap-mods/manifest.json",
            "",
        ] {
            assert!(is_forbidden_mod_target(bad), "expected blocked: {bad}");
        }
        for ok in [
            r"content\textures\Cursors\KeyboardMouse\ArrowCursor.png",
            "content/sky/sky512_bk.tex",
            "content/fonts/CustomFont.ttf",
            "ExtraContent/places/Mobile.rbxl",
        ] {
            assert!(!is_forbidden_mod_target(ok), "expected allowed: {ok}");
        }
    }

    #[test]
    fn sync_mods_apply_and_restore_is_byte_identical_and_protects_client_settings() {
        let root = temp("sync");
        let build = root.join("build");
        let mods = root.join("Mods");
        let pack = root.join("CursorPack");
        fs::create_dir_all(build.join("ClientSettings")).unwrap();
        fs::create_dir_all(build.join("content/textures")).unwrap();
        fs::create_dir_all(build.join("content/fonts/families")).unwrap();
        fs::create_dir_all(&mods).unwrap();

        let cas = build.join("ClientSettings/ClientAppSettings.json");
        let stock_cas = br#"{"FFlagOriginal":"True"}"#;
        fs::write(&cas, stock_cas).unwrap();

        let stock_tex = build.join("content/textures/existing.png");
        fs::write(&stock_tex, b"STOCK-PNG-BYTES").unwrap();

        let family_json = build.join("content/fonts/families/BuilderSans.json");
        let stock_family = br#"{"name":"BuilderSans","faces":[{"name":"Regular","assetId":"rbxasset://fonts/BuilderSans-Regular.ttf"}]}"#;
        fs::write(&family_json, stock_family).unwrap();

        // Put a valid manual mod + a forbidden ClientAppSettings.json + a traversal attempt + a real custom font
        fs::create_dir_all(mods.join("ClientSettings")).unwrap();
        fs::write(mods.join("ClientSettings/ClientAppSettings.json"), b"{\"Hacked\":true}").unwrap();
        fs::create_dir_all(mods.join("content/textures")).unwrap();
        fs::write(mods.join("content/textures/existing.png"), b"MODDED-PNG").unwrap();
        fs::write(mods.join("content/textures/new_file.png"), b"NEW-MOD-FILE").unwrap();

        let font_src = root.join("MyFont.ttf");
        fs::write(&font_src, b"\x00\x01\x00\x00DUMMY_TTF_BODY_12345").unwrap();
        let cfg = ModsSettings { custom_font_path: font_src.to_string_lossy().into(), ..Default::default() };

        let rep = sync_mods(&build, &mods, &pack, &cfg).unwrap();
        assert!(rep.skipped_forbidden.iter().any(|s| s.eq_ignore_ascii_case("ClientSettings/ClientAppSettings.json")));
        assert_eq!(fs::read(&cas).unwrap(), stock_cas, "ClientAppSettings.json must never be overwritten by Mods");
        assert_eq!(fs::read(&stock_tex).unwrap(), b"MODDED-PNG");
        assert_eq!(fs::read(build.join("content/textures/new_file.png")).unwrap(), b"NEW-MOD-FILE");
        assert_eq!(rep.font_families_rewritten, 1);
        let rewritten_family = fs::read_to_string(&family_json).unwrap();
        assert!(rewritten_family.contains("rbxasset://fonts/CustomFont.ttf"));

        // Restore removes new files and restores stock files byte-identically
        let restored = restore_mods(&build).unwrap();
        assert!(restored >= 3);
        assert_eq!(fs::read(&stock_tex).unwrap(), b"STOCK-PNG-BYTES");
        assert!(!build.join("content/textures/new_file.png").exists());
        assert!(!build.join("content/fonts/CustomFont.ttf").exists());
        assert_eq!(fs::read(&family_json).unwrap(), stock_family, "family json restored byte-for-byte");

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn conflict_guard_detects_overlapping_builtin_and_manual_mods() {
        let root = temp("conflict");
        let mods = root.join("Mods");
        let cursor_dir = mods.join("content/textures/Cursors/KeyboardMouse");
        fs::create_dir_all(&cursor_dir).unwrap();
        fs::write(cursor_dir.join("ArrowCursor.png"), b"MANUAL").unwrap();

        let cfg = ModsSettings { cursor_type: "From 2006".into(), ..Default::default() };
        let conflicts = detect_mod_conflicts(&mods, &cfg).unwrap();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].rel_path, "content/textures/Cursors/KeyboardMouse/ArrowCursor.png");
        assert_eq!(conflicts[0].winner, "built-in");
        assert!(format_conflict_warning(&conflicts).contains("Classic Cursor"));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn bundled_mod_assets_materialize_without_clobbering_custom_files() {
        let root = temp("bundled-assets");
        let builtin = root.join("BuiltInMods");
        let build = root.join("build");
        let mods = root.join("Mods");
        let pack = root.join("CursorPack");
        fs::create_dir_all(build.join("content/sounds")).unwrap();
        let stock_ouch = b"STOCK-ROBLOX-OUCH";
        fs::write(build.join("content/sounds/ouch.ogg"), stock_ouch).unwrap();

        let written = materialize_bundled_assets(&builtin).unwrap();
        assert_eq!(written, BUNDLED_ASSET_COUNT);
        assert!(fs::read(builtin.join("Avatar/OldAvatarBackground.rbxl")).unwrap().starts_with(b"<roblox!"));
        assert!(fs::read(builtin.join("Sounds/OldWalk.mp3")).unwrap().starts_with(b"ID3"));
        assert!(!emoji_font_ready(&builtin, "Catmoji"), "emoji fonts are fetched on demand, not bundled");
        let ogg_bytes = fs::read(builtin.join("Sounds/classic_ouch.ogg")).unwrap();
        assert!(ogg_bytes.starts_with(b"OggS"));
        assert!(ogg_bytes.windows(6).any(|w| w == b"vorbis"), "classic_ouch.ogg must be real Ogg Vorbis");
        assert!(fs::read(builtin.join("CursorPack/From2006/ArrowCursor.png")).unwrap().starts_with(b"\x89PNG"));

        // Corrupt custom cursor PNG must fall back to valid bundled PNG rather than copying corrupt bytes
        fs::create_dir_all(pack.join("From2006")).unwrap();
        fs::write(pack.join("From2006/ArrowCursor.png"), b"NOT-A-VALID-PNG").unwrap();
        let cfg_cur = ModsSettings { cursor_type: "From 2006".into(), ..Default::default() };
        let _ = sync_mods(&build, &mods, &pack, &cfg_cur).unwrap();
        let written_cur = fs::read(build.join("content/textures/Cursors/KeyboardMouse/ArrowCursor.png")).unwrap();
        assert!(is_valid_png(&written_cur), "corrupt custom PNG must fall back to bundled PNG");
        let _ = restore_mods(&build).unwrap();

        // a font already in BuiltInMods\Emoji counts as ready; "Default" never needs one
        fs::create_dir_all(builtin.join("Emoji")).unwrap();
        fs::write(builtin.join("Emoji/Windows11.ttf"), b"\x00\x01\x00\x00USER-FONT-BODY").unwrap();
        assert!(emoji_font_ready(&builtin, "Windows 11"));
        assert!(!emoji_font_ready(&builtin, "Default"));
        assert!(ensure_emoji_font(&builtin, "Windows 11").is_ok(), "present file needs no download");

        // Pre-existing custom user file must never be clobbered
        fs::write(builtin.join("Sounds/classic_ouch.ogg"), b"USER-CUSTOM-OUCH").unwrap();
        let written2 = materialize_bundled_assets(&builtin).unwrap();
        assert_eq!(written2, 0);
        assert_eq!(fs::read(builtin.join("Sounds/classic_ouch.ogg")).unwrap(), b"USER-CUSTOM-OUCH");

        // classic_death_sound overlays & restores content/sounds/ouch.ogg
        let cfg = ModsSettings { classic_death_sound: true, ..Default::default() };
        let rep = sync_mods(&build, &mods, &pack, &cfg).unwrap();
        assert!(rep.applied >= 1);
        assert!(fs::read(build.join("content/sounds/ouch.ogg")).unwrap().starts_with(b"OggS"));
        let _ = restore_mods(&build).unwrap();
        assert_eq!(fs::read(build.join("content/sounds/ouch.ogg")).unwrap(), stock_ouch);

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn emoji_downloads_are_accepted_only_with_the_pinned_checksum() {
        let font = b"\x00\x01\x00\x00TRUETYPE-BODY-1234".to_vec();
        let good: String = Sha256::digest(&font).iter().map(|b| format!("{b:02x}")).collect();
        assert!(verify_emoji_font(&font, &good).is_ok());
        assert!(verify_emoji_font(&font, &"0".repeat(64)).unwrap_err().contains("checksum"));
        let html = b"<html>rate limited</html>".to_vec();
        let html_sha: String = Sha256::digest(&html).iter().map(|b| format!("{b:02x}")).collect();
        assert!(verify_emoji_font(&html, &html_sha).unwrap_err().contains("not a font"));
        assert_eq!(emoji_font("Windows 8.1").map(|f| f.0), Some("Windows81.ttf"));
        assert!(emoji_font("Default").is_none());
        for (_, _, remote, sha) in EMOJI_FONTS {
            assert!(remote.ends_with(".ttf") && sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }

    /// Network check of the real Bloxstrap release asset: `cargo test emoji_font_downloads_live -- --ignored`.
    #[test]
    #[ignore]
    fn emoji_font_downloads_live() {
        let root = temp("emoji-live");
        ensure_emoji_font(&root, "Windows 8.1").unwrap();
        assert!(emoji_font_ready(&root, "Windows 8.1"));
        assert!(is_valid_font_bytes(&fs::read(root.join("Emoji/Windows81.ttf")).unwrap()));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn picked_font_is_copied_into_the_pack_and_bad_files_are_rejected() {
        let root = temp("font-import");
        let pack = root.join("FontPack");
        let src = root.join("Comic.ttf");
        fs::write(&src, b"\x00\x01\x00\x00TRUETYPE-BODY-1234").unwrap();

        let dest = import_custom_font(&src, &pack).unwrap();
        assert_eq!(dest, pack.join("Comic.ttf"));
        fs::remove_file(&src).unwrap();
        assert!(dest.is_file(), "copy must outlive the original");
        // re-importing the pack copy keeps it in place
        assert_eq!(import_custom_font(&dest, &pack).unwrap(), dest);

        let fake = root.join("fake.ttf");
        fs::write(&fake, b"this is not a font file").unwrap();
        assert!(import_custom_font(&fake, &pack).unwrap_err().contains("not a valid"));
        let wrong_ext = root.join("font.woff");
        fs::write(&wrong_ext, b"\x00\x01\x00\x00TRUETYPE-BODY-1234").unwrap();
        assert!(import_custom_font(&wrong_ext, &pack).is_err());
        assert!(import_custom_font(&root.join("missing.ttf"), &pack).is_err());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn font_presets_are_listed_only_when_their_file_exists() {
        let root = temp("font-presets");
        let mods = root.join("Mods");
        fs::create_dir_all(mods.join("Fonts")).unwrap();
        let listed = available_font_candidates(&mods);
        assert_eq!(listed.first().map(String::as_str), Some("Default"));
        assert!(!listed.iter().any(|f| f == "Minecraft"));

        fs::write(mods.join("Fonts/Minecraft.ttf"), b"\x00\x01\x00\x00TRUETYPE-BODY-1234").unwrap();
        assert!(available_font_candidates(&mods).iter().any(|f| f == "Minecraft"));
        assert!(resolve_font_bytes("Minecraft", &mods).unwrap().is_some());
        fs::remove_dir_all(&root).ok();
    }
}
