//! Isolated Roblox Studio (`WindowsStudio64`) bootstrapper.
//!
//! Safety invariants (informed by the FFM Studio-deletion lesson):
//! - Installs strictly under `%LOCALAPPDATA%\Muttstrap\studio\version-<guid>\`, completely isolated
//!   from Player builds (`%LOCALAPPDATA%\Muttstrap\version\`) and stock `%LOCALAPPDATA%\Roblox\Versions\`.
//! - Reuses `%LOCALAPPDATA%\Muttstrap\Downloads\` MD5 package cache to avoid duplicate downloads.
//! - Uses separate `%APPDATA%\Muttstrap\studio-fastflags.json` and `%APPDATA%\Muttstrap\StudioMods\`.
//! - Protocol registration for `roblox-studio` / `roblox-studio-auth` is strictly OPT-IN
//!   (`studioProtocolInterceptionEnabled`, default `false`).
use crate::settings::Settings;
use crate::{fastflags, http, install, links, log, mods, roblox, settings, win};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};

const LOG_CAT: &str = "Studio";
pub const STUDIO_EXE: &str = "RobloxStudioBeta.exe";
pub const STUDIO_SCHEMES: [&str; 2] = ["roblox-studio", "roblox-studio-auth"];
const STUDIO_VERSION_TIMEOUT: Duration = Duration::from_secs(20);
const APP_SETTINGS_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<Settings>\r\n\t<ContentFolder>content</ContentFolder>\r\n\t<BaseUrl>http://www.roblox.com</BaseUrl>\r\n</Settings>\r\n";

/// Studio package extraction table (mirrors Roblox Studio deployment layout).
const STUDIO_PACKAGE_FOLDERS: [(&str, &str); 26] = [
    ("RobloxStudio.zip", ""),
    ("Libraries.zip", ""),
    ("LibrariesQt5.zip", ""),
    ("redist.zip", ""),
    ("ApplicationConfig.zip", "ApplicationConfig"),
    ("BuiltInPlugins.zip", "BuiltInPlugins"),
    ("BuiltInStandalonePlugins.zip", "BuiltInStandalonePlugins"),
    ("Plugins.zip", "Plugins"),
    ("RibbonConfig.zip", "RibbonConfig"),
    ("StudioFonts.zip", "StudioFonts"),
    ("shaders.zip", "shaders"),
    ("ssl.zip", "ssl"),
    ("Qml.zip", "Qml"),
    ("content-avatar.zip", r"content\avatar"),
    ("content-configs.zip", r"content\configs"),
    ("content-fonts.zip", r"content\fonts"),
    ("content-sky.zip", r"content\sky"),
    ("content-sounds.zip", r"content\sounds"),
    ("content-textures2.zip", r"content\textures"),
    ("content-models.zip", r"content\models"),
    ("content-textures3.zip", r"PlatformContent\pc\textures"),
    ("content-terrain.zip", r"PlatformContent\pc\terrain"),
    ("content-platform-fonts.zip", r"PlatformContent\pc\fonts"),
    ("content-platform-dictionaries.zip", r"PlatformContent\pc\shared_compression_dictionaries"),
    ("extracontent-luapackages.zip", r"ExtraContent\LuaPackages"),
    ("extracontent-translations.zip", r"ExtraContent\translations"),
];

/// `%LOCALAPPDATA%\Muttstrap\studio`: isolated Roblox Studio builds.
pub fn studio_root() -> Option<PathBuf> {
    roblox::local_dir().map(|d| d.join("studio"))
}

/// Separate Studio FastFlags file (`%APPDATA%\Muttstrap\studio-fastflags.json`).
pub fn studio_flags_path() -> PathBuf {
    settings::app_dir().join("studio-fastflags.json")
}

/// Separate Studio Mods folder (`%APPDATA%\Muttstrap\StudioMods\`).
pub fn studio_mods_dir() -> PathBuf {
    settings::app_dir().join("StudioMods")
}

/// Maps a Studio manifest `.zip` filename to its relative destination folder.
pub fn studio_package_folder(name: &str) -> Option<String> {
    if let Some((_, f)) = STUDIO_PACKAGE_FOLDERS.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
        return Some((*f).to_owned());
    }
    let stem = name.strip_suffix(".zip")?;
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return None;
    }
    let folder = match (stem.strip_prefix("extracontent-"), stem.strip_prefix("content-")) {
        (Some(rest), _) => format!(r"ExtraContent\{rest}"),
        (None, Some(rest)) => format!(r"content\{rest}"),
        _ => String::new(),
    };
    Some(folder)
}

/// True when a Studio build folder has `RobloxStudioBeta.exe` and `AppSettings.xml`.
pub fn is_complete(dir: &Path) -> bool {
    dir.join(STUDIO_EXE).is_file() && dir.join(roblox::APP_SETTINGS).is_file()
}

/// Finds the newest complete isolated Studio build under `root`.
pub fn newest_studio_build(root: &Path) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in fs::read_dir(root).ok()?.flatten() {
        let dir = entry.path();
        let is_ver = entry.file_name().to_string_lossy().to_ascii_lowercase().starts_with("version-");
        if !is_ver || !is_complete(&dir) {
            continue;
        }
        let exe = dir.join(STUDIO_EXE);
        let Ok(modified) = fs::metadata(&exe).and_then(|m| m.modified()) else { continue };
        if best.as_ref().is_none_or(|(t, _)| modified >= *t) {
            best = Some((modified, exe));
        }
    }
    best.map(|(_, exe)| exe)
}

/// Finds Muttstrap's isolated `RobloxStudioBeta.exe`, falling back to stock `%LOCALAPPDATA%\Roblox\Versions`.
pub fn find_studio() -> Option<PathBuf> {
    if let Some(root) = studio_root() {
        if let Some(exe) = newest_studio_build(&root) {
            return Some(exe);
        }
    }
    let stock_versions = std::env::var_os("LOCALAPPDATA")
        .map(|l| PathBuf::from(l).join("Roblox").join("Versions"))?;
    newest_studio_build(&stock_versions)
}

/// Fetches the latest `WindowsStudio64` deployment GUID for `channel` (default `LIVE`).
pub fn latest_studio_version(channel: &str) -> Option<String> {
    let ch = if channel.trim().is_empty() { "LIVE" } else { channel.trim() };
    let urls = [
        format!("https://clientsettings.roblox.com/v2/client-version/WindowsStudio64/channel/{ch}"),
        format!("https://clientsettingscdn.roblox.com/v2/client-version/WindowsStudio64/channel/{ch}"),
        "https://clientsettings.roblox.com/v2/client-version/WindowsStudio64".to_owned(),
    ];
    for url in &urls {
        let agent = http::build_agent(url, "Roblox/WinInet", STUDIO_VERSION_TIMEOUT, STUDIO_VERSION_TIMEOUT);
        if let Ok(resp) = agent.get(url).call() {
            if let Ok(text) = resp.into_string() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(name) = v.get("clientVersionUpload").and_then(|x| x.as_str()) {
                        if install::is_valid_version_guid(name) {
                            return Some(name.to_owned());
                        }
                    }
                }
            }
        }
    }
    None
}

/// True when CLI args ask to launch Studio directly (`--launch-studio`) or pass a `roblox-studio:` URI.
pub fn parse_studio_cli(args: &[String]) -> Option<Vec<String>> {
    let mut is_studio = false;
    let mut forwarded = Vec::new();
    for a in args {
        let t = a.trim();
        let low = t.to_ascii_lowercase();
        if low == "--launch-studio" || low == "-studio" {
            is_studio = true;
        } else if low.starts_with("roblox-studio:") || low.starts_with("roblox-studio-auth:") {
            is_studio = true;
            forwarded.push(t.to_owned());
        }
    }
    is_studio.then_some(forwarded)
}

/// Registers or unregisters opt-in `roblox-studio:` and `roblox-studio-auth:` protocol handlers.
/// Only unregisters handlers that point to Muttstrap (never clobbers stock Roblox Studio).
pub fn sync_protocol_handler(store: &Settings) {
    let opted_in = store.get_bool("studioProtocolInterceptionEnabled", false);
    let Ok(exe) = std::env::current_exe() else { return };
    let exe_str = exe.to_string_lossy();
    for scheme in STUDIO_SCHEMES {
        let cmd_key = format!(r"Software\Classes\{scheme}\shell\open\command");
        if opted_in {
            for (k, n, v) in links::handler_values(scheme, &exe_str) {
                let _ = win::reparse::set_and_verify_hkcu_sz(&k, n, &v);
            }
        } else {
            let cur = win::reparse::query_hkcu_sz(&cmd_key, "");
            if cur.is_some_and(|c| c.to_ascii_lowercase().contains("muttstrap")) {
                let _ = win::reparse::delete_hkcu_tree(&format!(r"Software\Classes\{scheme}"));
            }
        }
    }
}

/// Writes `%APPDATA%\Muttstrap\studio-fastflags.json` (if present) into `<studio_build>\ClientSettings\ClientAppSettings.json`.
pub fn apply_studio_flags(build_dir: &Path) -> Result<usize, String> {
    let src = studio_flags_path();
    let user_json = fs::read_to_string(&src).unwrap_or_else(|_| "{}".into());
    let flags = fastflags::build_export(&user_json);
    let target = build_dir.join("ClientSettings").join("ClientAppSettings.json");
    fastflags::write_targets_verified(&[target], &fastflags::to_json(&flags))
}

/// Installs (if needed) and launches isolated Roblox Studio (`WindowsStudio64`).
pub fn launch(store: &Settings, args: &[String], report: &dyn Fn(&str)) -> Result<&'static str, String> {
    report("Checking Roblox Studio...");
    let root = studio_root().ok_or("LOCALAPPDATA is not set")?;
    fs::create_dir_all(&root).map_err(|e| format!("Cannot create studio root: {e}"))?;

    let latest = latest_studio_version("LIVE");
    let exe = if let Some(ver) = latest.as_deref() {
        let dir = root.join(ver);
        if is_complete(&dir) {
            dir.join(STUDIO_EXE)
        } else {
            report(&format!("Installing Roblox Studio ({ver})..."));
            let downloads = roblox::local_dir()
                .ok_or("LOCALAPPDATA is not set")?
                .join("Downloads");
            let cancel = AtomicBool::new(false);
            install::install_studio_build(ver, &dir, &downloads, &cancel, report)?;
            settings::write_atomic(&dir.join(roblox::APP_SETTINGS), APP_SETTINGS_XML.as_bytes())
                .map_err(|e| format!("Cannot write Studio AppSettings.xml: {e}"))?;
            dir.join(STUDIO_EXE)
        }
    } else {
        find_studio().ok_or("Roblox Studio API unreachable and no local Studio installation found.")?
    };

    if let Some(build_dir) = exe.parent() {
        if let Err(e) = apply_studio_flags(build_dir) {
            log::line(LOG_CAT, &format!("Studio ClientAppSettings.json write failed: {e}"));
        }
        let smods = studio_mods_dir();
        if smods.is_dir() {
            let _ = mods::sync_custom_dir(&smods, build_dir);
        }
    }

    report("Starting Roblox Studio...");
    let dir = exe.parent().ok_or("Studio path has no parent")?;
    let _ = store;
    Command::new(&exe)
        .args(args)
        .current_dir(dir)
        .spawn()
        .map_err(|e| format!("Roblox Studio did not start: {e}"))?;
    log::line(LOG_CAT, &format!("Launched Roblox Studio ({}).", exe.display()));
    Ok("Roblox Studio opened")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_studio_packages_and_parses_cli() {
        assert_eq!(studio_package_folder("RobloxStudio.zip").as_deref(), Some(""));
        assert_eq!(studio_package_folder("BuiltInPlugins.zip").as_deref(), Some("BuiltInPlugins"));
        assert_eq!(studio_package_folder("content-sky.zip").as_deref(), Some(r"content\sky"));
        assert_eq!(studio_package_folder("extracontent-custom.zip").as_deref(), Some(r"ExtraContent\custom"));
        assert_eq!(studio_package_folder("RobloxStudioInstaller.exe"), None);

        assert_eq!(parse_studio_cli(&["--launch-studio".into()]), Some(vec![]));
        assert_eq!(
            parse_studio_cli(&["roblox-studio:1+launchmode:edit".into()]),
            Some(vec!["roblox-studio:1+launchmode:edit".into()])
        );
        assert_eq!(parse_studio_cli(&["--main".into()]), None);
    }
}
