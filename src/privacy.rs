//! Privacy Mode: truncates `RobloxCookies.dat` under `%LOCALAPPDATA%\Roblox\LocalStorage`
//! and `Muttstrap\{version,ParkedVersions}` to 0 bytes before launch when `enablePrivacyMode` is true.
//! Does NOT spoof MAC/HWID/MachineGuid and does NOT touch browser SQLite cookie databases.

use crate::log;
use crate::roblox;
use crate::settings::Settings;
use std::collections::BTreeSet;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const SETTING_KEY: &str = "enablePrivacyMode";
pub const COOKIE_FILE_NAME: &str = "RobloxCookies.dat";
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

/// Enumerates candidate `RobloxCookies.dat` paths without following symlinks or junctions.
pub fn candidate_paths(
    local_appdata: Option<&Path>,
    versions_root: Option<&Path>,
    parked_root: Option<&Path>,
) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();

    let mut push_unique = |p: PathBuf| {
        let key = p.to_string_lossy().to_ascii_lowercase();
        if seen.insert(key) {
            out.push(p);
        }
    };

    if let Some(local) = local_appdata.filter(|p| !p.as_os_str().is_empty()) {
        push_unique(local.join("Roblox").join("LocalStorage").join(COOKIE_FILE_NAME));
    }

    for root in [versions_root, parked_root].into_iter().flatten() {
        if root.as_os_str().is_empty() || !root.is_dir() {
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
                let Ok(meta) = fs::symlink_metadata(&p) else { continue };
                if is_reparse_or_symlink(&meta) {
                    continue;
                }
                if meta.is_dir() {
                    stack.push(p);
                } else if meta.is_file()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case(COOKIE_FILE_NAME))
                {
                    push_unique(p);
                }
            }
        }
    }

    out
}

/// Truncates every existing `RobloxCookies.dat` under the given roots to 0 bytes (best-effort).
/// Returns the number of files truncated.
pub fn truncate_cookies_in(
    local_appdata: Option<&Path>,
    versions_root: Option<&Path>,
    parked_root: Option<&Path>,
) -> usize {
    let mut truncated = 0usize;
    for path in candidate_paths(local_appdata, versions_root, parked_root) {
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if !meta.is_file() || is_reparse_or_symlink(&meta) {
            continue;
        }
        match fs::OpenOptions::new().write(true).truncate(true).open(&path) {
            Ok(_) => {
                truncated += 1;
                log::line("PrivacyMode", &format!("Truncated {}", path.display()));
            }
            Err(e) => {
                log::line("PrivacyMode", &format!("Could not truncate {}: {e}", path.display()));
            }
        }
    }
    truncated
}

/// Runs PrivacyMode cookie truncation before Roblox launches when `enablePrivacyMode` is true.
pub fn apply_before_launch(store: &Settings) -> usize {
    if !store.get_bool(SETTING_KEY, false) {
        return 0;
    }
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let versions = roblox::versions_root();
    let parked = roblox::local_dir().map(|d| d.join("ParkedVersions"));
    truncate_cookies_in(local.as_deref(), versions.as_deref(), parked.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_only_roblox_cookies_dat_across_all_roots() {
        let base = std::env::temp_dir().join(format!("muttstrap-privacy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        let local = base.join("Local");
        let versions = local.join("Muttstrap").join("version");
        let parked = local.join("Muttstrap").join("ParkedVersions");

        let default_ls = local.join("Roblox").join("LocalStorage");
        let ver_ls = versions.join("version-abc123").join("LocalStorage");
        let parked_ls = parked.join("profile-1").join("LocalStorage");
        fs::create_dir_all(&default_ls).unwrap();
        fs::create_dir_all(&ver_ls).unwrap();
        fs::create_dir_all(&parked_ls).unwrap();

        let c1 = default_ls.join("RobloxCookies.dat");
        let c2 = ver_ls.join("RobloxCookies.dat");
        let c3 = parked_ls.join("RobloxCookies.dat");
        let keep1 = default_ls.join("appStorage.json");
        let keep2 = parked.join("profile-1").join("RobloxPlayerBeta.exe");

        fs::write(&c1, b"secret-cookie-1").unwrap();
        fs::write(&c2, b"secret-cookie-2").unwrap();
        fs::write(&c3, b"secret-cookie-3").unwrap();
        fs::write(&keep1, b"keep-me-json").unwrap();
        fs::write(&keep2, b"keep-me-exe").unwrap();

        let count = truncate_cookies_in(Some(&local), Some(&versions), Some(&parked));
        assert_eq!(count, 3);
        assert_eq!(fs::read(&c1).unwrap(), b"");
        assert_eq!(fs::read(&c2).unwrap(), b"");
        assert_eq!(fs::read(&c3).unwrap(), b"");
        assert_eq!(fs::read(&keep1).unwrap(), b"keep-me-json");
        assert_eq!(fs::read(&keep2).unwrap(), b"keep-me-exe");

        let _ = fs::remove_dir_all(&base);
    }
}
