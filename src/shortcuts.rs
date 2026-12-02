//! Desktop and Start Menu `.lnk` shortcut sync via COM `IShellLinkW`.
use crate::settings::Settings;
use crate::win::shell_link;
use std::path::{Path, PathBuf};

/// Resolves the user's Desktop directory.
fn desktop_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Desktop"))
}

/// Resolves the user's Start Menu Programs directory.
fn start_menu_programs_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join("AppData").join("Roaming")))
        .map(|a| a.join("Microsoft").join("Windows").join("Start Menu").join("Programs"))
}

/// Picks `muttstrap.ico` next to `exe` when present, else falls back to `(exe, 0)`.
pub fn icon_for_exe(exe: &Path) -> (PathBuf, i32) {
    if let Some(dir) = exe.parent() {
        let ico = dir.join("muttstrap.ico");
        if ico.is_file() {
            return (ico, 0);
        }
    }
    (exe.to_path_buf(), 0)
}

/// Desired shortcut toggle state.
#[derive(Clone, Copy, Debug)]
pub struct ShortcutPrefs {
    pub desktop: bool,
    pub start_menu: bool,
    pub launch_roblox: bool,
}

impl ShortcutPrefs {
    pub fn from_settings(store: &Settings) -> Self {
        Self {
            desktop: store.get_bool("desktopShortcutEnabled", false),
            start_menu: store.get_bool("startMenuShortcutEnabled", false),
            launch_roblox: store.get_bool("launchRobloxShortcutEnabled", false),
        }
    }
}

/// Syncs all three `.lnk` files inside the given directories.
pub fn sync_in_dirs(desktop: &Path, start_menu_programs: &Path, exe: &Path, prefs: ShortcutPrefs) -> Result<(), String> {
    let work_dir = exe.parent();
    let (icon_path, icon_idx) = icon_for_exe(exe);

    let entries = [
        (desktop.join("Muttstrap.lnk"), prefs.desktop, "--main", "Muttstrap"),
        (start_menu_programs.join("Muttstrap.lnk"), prefs.start_menu, "--main", "Muttstrap"),
        (
            desktop.join("Launch Roblox.lnk"),
            prefs.launch_roblox,
            "--save-and-launch",
            "Launch Roblox via Muttstrap",
        ),
    ];

    for (lnk_path, enabled, args, desc) in entries {
        if enabled {
            shell_link::create_shortcut(&lnk_path, exe, args, work_dir, desc, Some((&icon_path, icon_idx)))?;
        } else {
            shell_link::remove_shortcut(&lnk_path)?;
        }
    }
    Ok(())
}

/// Syncs Desktop / Start Menu shortcuts targeting a specific executable path.
pub fn sync_for_exe(store: &Settings, exe: &Path) {
    if std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_some() {
        return;
    }
    let (Some(desktop), Some(start_menu)) = (desktop_dir(), start_menu_programs_dir()) else {
        return;
    };
    if let Err(e) = sync_in_dirs(&desktop, &start_menu, exe, ShortcutPrefs::from_settings(store)) {
        eprintln!("shortcuts sync failed: {e}");
    }
}

/// Syncs Desktop / Start Menu shortcuts according to `settings.json`.
/// Skipped when `MUTTSTRAP_DEV_SNAPSHOT` is set.
pub fn sync(store: &Settings) {
    if let Ok(exe) = std::env::current_exe() {
        sync_for_exe(store, &exe);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn creates_and_deletes_lnk_with_valid_shell_link_header() {
        let base = std::env::temp_dir().join(format!("muttstrap-lnk-test-{}", std::process::id()));
        let desktop = base.join("Desktop");
        let start_menu = base.join("StartMenu");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&desktop).unwrap();
        fs::create_dir_all(&start_menu).unwrap();

        let exe = std::env::current_exe().unwrap();
        sync_in_dirs(
            &desktop,
            &start_menu,
            &exe,
            ShortcutPrefs { desktop: true, start_menu: true, launch_roblox: true },
        )
        .unwrap();

        for path in [
            desktop.join("Muttstrap.lnk"),
            start_menu.join("Muttstrap.lnk"),
            desktop.join("Launch Roblox.lnk"),
        ] {
            let bytes = fs::read(&path).expect("lnk should exist");
            assert!(bytes.len() >= 76, "lnk file too small: {}", bytes.len());
            // Shell Link Binary File Format header size is always 0x0000004C (76 bytes)
            let header = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            assert_eq!(header, 0x0000_004C, "invalid LNK header for {}", path.display());
        }

        // Toggling off deletes all three .lnk files
        sync_in_dirs(
            &desktop,
            &start_menu,
            &exe,
            ShortcutPrefs { desktop: false, start_menu: false, launch_roblox: false },
        )
        .unwrap();

        assert!(!desktop.join("Muttstrap.lnk").exists());
        assert!(!start_menu.join("Muttstrap.lnk").exists());
        assert!(!desktop.join("Launch Roblox.lnk").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn icon_prefers_sibling_muttstrap_ico_when_present() {
        let dir = std::env::temp_dir().join(format!("muttstrap-ico-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("Muttstrap.exe");
        fs::write(&exe, b"stub").unwrap();
        assert_eq!(icon_for_exe(&exe), (exe.clone(), 0));

        let ico = dir.join("muttstrap.ico");
        fs::write(&ico, b"ico").unwrap();
        assert_eq!(icon_for_exe(&exe), (ico, 0));

        let _ = fs::remove_dir_all(&dir);
    }
}
