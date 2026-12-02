//! Selective Roblox & Muttstrap cache cleaner (`CleanupEngine`).
//! Supports selective checkboxes (`logs`, `http_cache`, `shader_cache`, `temp_roblox`, `downloads_cache`)
//! while preserving `GlobalBasicSettings_*.xml` and `ClientAppSettings.json` (<= 16 MiB) in memory
//! across directory cleans. Never spoofs MAC/MachineGuid and never touches browser cookies.

use crate::log;
use crate::roblox;
use crate::settings;
use std::collections::BTreeMap;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const MAX_PRESERVE_BYTES: u64 = 16 * 1024 * 1024;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanupOptions {
    pub logs: bool,
    pub http_cache: bool,
    pub shader_cache: bool,
    pub temp_roblox: bool,
    pub downloads_cache: bool,
    pub preserve_in_game_settings: bool,
    pub preserve_fast_flags: bool,
}

impl Default for CleanupOptions {
    fn default() -> Self {
        Self {
            logs: true,
            http_cache: true,
            shader_cache: true,
            temp_roblox: true,
            downloads_cache: false,
            preserve_in_game_settings: true,
            preserve_fast_flags: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CleanupRoots {
    pub local_roblox: Option<PathBuf>,
    pub roaming_roblox: Option<PathBuf>,
    pub local_muttstrap: Option<PathBuf>,
    pub temp_dir: PathBuf,
}

impl CleanupRoots {
    pub fn from_env() -> Self {
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let roaming = std::env::var_os("APPDATA").map(PathBuf::from);
        Self {
            local_roblox: local.map(|d| d.join("Roblox")),
            roaming_roblox: roaming.map(|d| d.join("Roblox")),
            local_muttstrap: roblox::local_dir(),
            temp_dir: std::env::temp_dir(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CleanupSizes {
    pub logs_bytes: u64,
    pub http_cache_bytes: u64,
    pub shader_cache_bytes: u64,
    pub temp_roblox_bytes: u64,
    pub downloads_cache_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CleanupResult {
    pub deleted_directories: usize,
    pub deleted_files: usize,
    pub freed_bytes: u64,
    pub preserved_files: usize,
    pub skipped: Vec<String>,
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

fn temp_roblox_dirs(temp_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(temp_dir) else { return out };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let lossy = name.to_string_lossy();
        if lossy.to_ascii_lowercase().starts_with("roblox") {
            let p = entry.path();
            if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir() && !is_reparse_or_symlink(&m)) {
                out.push(p);
            }
        }
    }
    out
}

fn target_dirs_for(opts: &CleanupOptions, roots: &CleanupRoots) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if opts.logs {
        if let Some(r) = &roots.local_roblox {
            dirs.push(r.join("logs"));
        }
        if let Some(r) = &roots.roaming_roblox {
            dirs.push(r.join("logs"));
        }
    }
    if opts.http_cache {
        if let Some(r) = &roots.local_roblox {
            dirs.push(r.join("http"));
        }
        if let Some(r) = &roots.roaming_roblox {
            dirs.push(r.join("http"));
        }
    }
    if opts.shader_cache {
        if let Some(r) = &roots.local_roblox {
            dirs.push(r.join("ShaderCache"));
            dirs.push(r.join("Shaders"));
        }
    }
    if opts.temp_roblox {
        dirs.extend(temp_roblox_dirs(&roots.temp_dir));
        if let Some(r) = &roots.local_roblox {
            dirs.push(r.join("Temp"));
        }
    }
    if opts.downloads_cache {
        if let Some(m) = &roots.local_muttstrap {
            dirs.push(m.join("Downloads"));
        }
        if let Some(r) = &roots.local_roblox {
            dirs.push(r.join("Downloads"));
        }
    }
    dirs
}

/// Estimates total bytes currently stored in each selectable cache category.
pub fn estimate_sizes(roots: &CleanupRoots) -> CleanupSizes {
    let sum_opts = |opts: CleanupOptions| -> u64 {
        target_dirs_for(&opts, roots)
            .into_iter()
            .map(|d| dir_size(&d))
            .sum()
    };
    let none = CleanupOptions {
        logs: false,
        http_cache: false,
        shader_cache: false,
        temp_roblox: false,
        downloads_cache: false,
        preserve_in_game_settings: false,
        preserve_fast_flags: false,
    };
    CleanupSizes {
        logs_bytes: sum_opts(CleanupOptions { logs: true, ..none.clone() }),
        http_cache_bytes: sum_opts(CleanupOptions { http_cache: true, ..none.clone() }),
        shader_cache_bytes: sum_opts(CleanupOptions { shader_cache: true, ..none.clone() }),
        temp_roblox_bytes: sum_opts(CleanupOptions { temp_roblox: true, ..none.clone() }),
        downloads_cache_bytes: sum_opts(CleanupOptions { downloads_cache: true, ..none }),
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn dir_size(root: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(root) else { return 0 };
    if !meta.is_dir() || is_reparse_or_symlink(&meta) {
        return 0;
    }
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(m) = fs::symlink_metadata(&p) else { continue };
            if is_reparse_or_symlink(&m) {
                continue;
            }
            if m.is_dir() {
                stack.push(p);
            } else if m.is_file() {
                total = total.saturating_add(m.len());
            }
        }
    }
    total
}

fn should_preserve_filename(name: &str, opts: &CleanupOptions) -> bool {
    let lower = name.to_ascii_lowercase();
    if opts.preserve_in_game_settings
        && lower.starts_with("globalbasicsettings_")
        && lower.ends_with(".xml")
    {
        return true;
    }
    if opts.preserve_fast_flags
        && (lower == "clientappsettings.json" || lower == "clientsettings.json")
    {
        return true;
    }
    false
}

fn snapshot_preserved(
    roots: &[&Path],
    opts: &CleanupOptions,
    messages: &mut Vec<String>,
) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut snapshot = BTreeMap::new();
    if !opts.preserve_in_game_settings && !opts.preserve_fast_flags {
        return snapshot;
    }
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(dir_meta) = fs::symlink_metadata(&dir) else { continue };
            if is_reparse_or_symlink(&dir_meta) {
                continue;
            }
            let Ok(entries) = fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let p = entry.path();
                let Ok(m) = fs::symlink_metadata(&p) else { continue };
                if is_reparse_or_symlink(&m) {
                    continue;
                }
                if m.is_dir() {
                    stack.push(p);
                } else if m.is_file() {
                    let Some(name) = p.file_name().and_then(|n| n.to_str()) else { continue };
                    if !should_preserve_filename(name, opts) {
                        continue;
                    }
                    if m.len() > MAX_PRESERVE_BYTES {
                        messages.push(format!(
                            "Skipped preserve for {} ({} MB > 16 MB cap)",
                            p.display(),
                            m.len() / (1024 * 1024)
                        ));
                        continue;
                    }
                    match fs::read(&p) {
                        Ok(bytes) => {
                            snapshot.insert(p, bytes);
                        }
                        Err(e) => {
                            messages.push(format!("Could not read {} for preserve: {e}", p.display()));
                        }
                    }
                }
            }
        }
    }
    snapshot
}

fn safe_delete_dir_contents(dir: &Path, result: &mut CleanupResult, messages: &mut Vec<String>) {
    let Ok(meta) = fs::symlink_metadata(dir) else { return };
    if !meta.is_dir() || is_reparse_or_symlink(&meta) {
        return;
    }
    let bytes = dir_size(dir);
    let file_count = count_files(dir);
    match remove_dir_no_follow(dir) {
        Ok(()) => {
            result.deleted_directories += 1;
            result.deleted_files += file_count;
            result.freed_bytes = result.freed_bytes.saturating_add(bytes);
            messages.push(format!("Cleaned {}", dir.display()));
        }
        Err(e) => {
            result.skipped.push(dir.display().to_string());
            messages.push(format!("Skipped {}: {e}", dir.display()));
        }
    }
}

fn count_files(root: &Path) -> usize {
    let mut count = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(m) = fs::symlink_metadata(&p) else { continue };
            if is_reparse_or_symlink(&m) {
                continue;
            }
            if m.is_dir() {
                stack.push(p);
            } else if m.is_file() {
                count += 1;
            }
        }
    }
    count
}

fn remove_dir_no_follow(dir: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if is_reparse_or_symlink(&meta) {
        return fs::remove_dir(dir);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        let m = fs::symlink_metadata(&p)?;
        if is_reparse_or_symlink(&m) {
            if m.is_dir() {
                let _ = fs::remove_dir(&p);
            } else {
                let _ = fs::remove_file(&p);
            }
            continue;
        }
        if m.is_dir() {
            remove_dir_no_follow(&p)?;
        } else {
            fs::remove_file(&p)?;
        }
    }
    fs::remove_dir(dir)
}

/// Runs selective cache cleanup using real environment paths and logs results to the Console.
/// Guards against deleting active caches while either `RobloxPlayerBeta.exe` or `RobloxStudioBeta.exe` is running.
pub fn run_default(opts: &CleanupOptions) -> CleanupResult {
    if crate::win::any_running(&[crate::roblox::PLAYER_EXE, crate::studio::STUDIO_EXE]) {
        let msg = "Skipped cleanup: close Roblox Player and Roblox Studio before cleaning caches.".to_owned();
        crate::log::line("Cleanup", &msg);
        return CleanupResult {
            skipped: vec![msg],
            ..Default::default()
        };
    }
    run_cleanup(opts, &CleanupRoots::from_env())
}

/// Runs selective cache cleanup against explicit roots (safe for isolated unit tests).
pub fn run_cleanup(opts: &CleanupOptions, roots: &CleanupRoots) -> CleanupResult {
    let mut messages = Vec::new();
    let mut result = CleanupResult::default();

    let targets = target_dirs_for(opts, roots);
    let mut scan_roots: Vec<&Path> = Vec::new();
    if let Some(r) = roots.local_roblox.as_deref() {
        scan_roots.push(r);
    }
    if let Some(r) = roots.roaming_roblox.as_deref() {
        scan_roots.push(r);
    }
    for t in &targets {
        if t.exists() && !scan_roots.iter().any(|r| t.starts_with(r)) {
            scan_roots.push(t.as_path());
        }
    }

    let preserved = snapshot_preserved(&scan_roots, opts, &mut messages);
    result.preserved_files = preserved.len();
    if !preserved.is_empty() {
        messages.push(format!("Held {} preserved config file(s) in memory.", preserved.len()));
    }

    for dir in &targets {
        safe_delete_dir_contents(dir, &mut result, &mut messages);
    }

    for (path, bytes) in preserved {
        if !path.exists() {
            if let Err(e) = settings::write_atomic(&path, &bytes) {
                messages.push(format!("Failed to restore {}: {e}", path.display()));
                result.skipped.push(path.display().to_string());
            } else {
                messages.push(format!("Restored {}", path.display()));
            }
        }
    }

    for msg in &messages {
        log::line("Cleanup", msg);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selective_cleanup_only_deletes_checked_categories_and_preserves_configs() {
        let base = std::env::temp_dir().join(format!("muttstrap-cleanup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        let local_roblox = base.join("Local").join("Roblox");
        let roaming_roblox = base.join("Roaming").join("Roblox");
        let local_muttstrap = base.join("Local").join("Muttstrap");
        let temp_dir = base.join("Temp");

        let logs = local_roblox.join("logs");
        let http = local_roblox.join("http");
        let shaders = local_roblox.join("ShaderCache");
        let temp_rbx = temp_dir.join("RobloxTemp123");
        let dl_cache = local_muttstrap.join("Downloads");
        let gbs = local_roblox.join("GlobalBasicSettings_13.xml");
        let cas_in_http = http.join("ClientAppSettings.json");
        let cas_std = local_roblox.join("ClientSettings").join("ClientAppSettings.json");
        let version_keep = local_muttstrap.join("version").join("version-keep").join("RobloxPlayerBeta.exe");

        for d in [&logs, &http, &shaders, &temp_rbx, &dl_cache, cas_std.parent().unwrap(), version_keep.parent().unwrap()] {
            fs::create_dir_all(d).unwrap();
        }
        fs::create_dir_all(&roaming_roblox).unwrap();

        fs::write(logs.join("a.log"), b"log-data").unwrap();
        fs::write(http.join("cache.bin"), b"http-data").unwrap();
        fs::write(&cas_in_http, br#"{"FFlagTest":"True"}"#).unwrap();
        fs::write(&gbs, b"<roblox>gbs</roblox>").unwrap();
        fs::write(&cas_std, br#"{"FFlagStd":"True"}"#).unwrap();
        fs::write(shaders.join("s.bin"), b"shader-data").unwrap();
        fs::write(temp_rbx.join("t.tmp"), b"temp-data").unwrap();
        fs::write(dl_cache.join("pkg1"), b"dl-data").unwrap();
        fs::write(&version_keep, b"exe").unwrap();

        let roots = CleanupRoots {
            local_roblox: Some(local_roblox.clone()),
            roaming_roblox: Some(roaming_roblox),
            local_muttstrap: Some(local_muttstrap),
            temp_dir,
        };

        let sizes = estimate_sizes(&roots);
        assert!(sizes.logs_bytes > 0);
        assert!(sizes.http_cache_bytes > 0);
        assert!(sizes.shader_cache_bytes > 0);
        assert!(sizes.temp_roblox_bytes > 0);
        assert!(sizes.downloads_cache_bytes > 0);

        let opts = CleanupOptions {
            logs: true,
            http_cache: true,
            shader_cache: false,
            temp_roblox: true,
            downloads_cache: false,
            preserve_in_game_settings: true,
            preserve_fast_flags: true,
        };
        let res = run_cleanup(&opts, &roots);
        assert_eq!(res.preserved_files, 3);
        assert!(!logs.exists());
        assert!(!http.join("cache.bin").exists());
        assert!(!temp_rbx.exists());
        // unchecked categories stay untouched
        assert!(shaders.join("s.bin").is_file());
        assert!(dl_cache.join("pkg1").is_file());
        assert!(version_keep.is_file());
        // preserved files restored/kept
        assert_eq!(fs::read(&gbs).unwrap(), b"<roblox>gbs</roblox>");
        assert_eq!(fs::read(&cas_std).unwrap(), br#"{"FFlagStd":"True"}"#);
        assert_eq!(fs::read(&cas_in_http).unwrap(), br#"{"FFlagTest":"True"}"#);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn skips_preserving_files_larger_than_16mib() {
        let base = std::env::temp_dir().join(format!("muttstrap-cleanup-cap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let logs = base.join("Local").join("Roblox").join("logs");
        fs::create_dir_all(&logs).unwrap();
        let huge = logs.join("ClientAppSettings.json");
        let f = fs::File::create(&huge).unwrap();
        f.set_len(MAX_PRESERVE_BYTES + 1).unwrap();
        drop(f);

        let roots = CleanupRoots {
            local_roblox: Some(base.join("Local").join("Roblox")),
            roaming_roblox: None,
            local_muttstrap: None,
            temp_dir: base.join("Temp"),
        };
        let opts = CleanupOptions {
            logs: true,
            http_cache: false,
            shader_cache: false,
            temp_roblox: false,
            downloads_cache: false,
            preserve_in_game_settings: true,
            preserve_fast_flags: true,
        };
        let res = run_cleanup(&opts, &roots);
        assert_eq!(res.preserved_files, 0);
        assert!(!huge.exists());
        let _ = fs::remove_dir_all(&base);
    }
}
