//! First-run self-installer (`%LOCALAPPDATA%\Muttstrap\Muttstrap.exe`) and safe `-uninstall`.
//!
//! Automatically bypassed in debug builds, dev snapshots, and internal worker invocations so
//! development runs and tests never move binaries or touch the user's real installation.
use crate::settings::Settings;
use crate::{importer, links, log, roblox, settings, shortcuts, win, InstallerWindow, UninstallWindow};
use slint::ComponentHandle;
use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::thread;
use std::time::Duration;

const LOG_CAT: &str = "Installer";
const UNINSTALL_REG_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Muttstrap";
const RUN_ONCE_REG_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\RunOnce";
const RUN_ONCE_CLEANUP_VALUE: &str = "MuttstrapCleanup";
const UNINSTALL_WAIT_MS: u32 = 15_000;
const SHORTCUT_NAMES: [&str; 2] = ["Muttstrap.lnk", "Launch Roblox.lnk"];
const BYPASS_FLAGS: [&str; 10] = [
    "--no-installer",
    "--portable",
    "--update",
    "-uninstall",
    "--uninstall",
    "--uninstall-worker",
    "--self-check",
    "--optimizer",
    "--ping-shield",
    "--gpu-amd",
];

/// Options selected in the single-EXE first-run installer wizard (or `--silent` defaults).
#[derive(Clone, Debug)]
pub struct InstallOptions {
    pub install_dir: PathBuf,
    pub create_start_menu: bool,
    pub create_desktop: bool,
    pub create_launch_roblox: bool,
    pub register_protocol: bool,
    pub launch_after: bool,
}

impl InstallOptions {
    pub fn silent_defaults(install_dir: PathBuf) -> Self {
        Self {
            install_dir,
            create_start_menu: true,
            create_desktop: true,
            create_launch_roblox: false,
            register_protocol: true,
            launch_after: true,
        }
    }
}

enum InstallerChoice {
    Install(InstallOptions),
    Portable,
    Cancel,
}

/// True when `--silent` or `/S` was passed for unattended install/uninstall.
pub fn wants_silent(args: &[String]) -> bool {
    args.iter().any(|a| {
        let t = a.trim();
        t.eq_ignore_ascii_case("--silent") || t.eq_ignore_ascii_case("/S")
    })
}

/// True when `--purge-userdata` was passed to remove `%APPDATA%\Muttstrap` on uninstall.
pub fn wants_purge_userdata(args: &[String]) -> bool {
    args.iter().any(|a| a.trim().eq_ignore_ascii_case("--purge-userdata"))
}

/// Installed binary path: `%LOCALAPPDATA%\Muttstrap\Muttstrap.exe`.
pub fn installed_exe_path() -> Option<PathBuf> {
    roblox::local_dir().map(|d| d.join("Muttstrap.exe"))
}

/// True when argv contains any flag that must bypass first-run installation.
fn has_bypass_flag(args: &[String]) -> bool {
    args.iter().any(|a| {
        let t = a.trim();
        BYPASS_FLAGS.iter().any(|f| t.eq_ignore_ascii_case(f))
    })
}

/// Pure gate check for whether first-run installation should be skipped.
pub fn should_bypass_installer(is_debug: bool, has_dev_snapshot: bool, args: &[String]) -> bool {
    is_debug || has_dev_snapshot || has_bypass_flag(args)
}

fn normalize_win_path(p: &Path) -> String {
    p.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

/// True when `exe` already resides inside `install_dir` (exact directory or descendant).
pub fn is_inside_install_dir(exe: &Path, install_dir: &Path) -> bool {
    let dir_norm = normalize_win_path(install_dir);
    if dir_norm.is_empty() {
        return false;
    }
    let exe_norm = normalize_win_path(exe);
    exe_norm
        .strip_prefix(&dir_norm)
        .is_some_and(|rest| rest.starts_with('\\'))
}

/// Copies `src` to `dst` atomically via a `.part` sibling, ensuring all file handles are
/// `sync_all()`'d and dropped before `fs::rename` (prevents `ERROR_SHARING_VIOLATION`).
pub fn copy_file_atomic(src: &Path, dst: &Path) -> io::Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = PathBuf::from(format!("{}.{}.part", dst.display(), std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut reader = fs::File::open(src)?;
        let mut writer = fs::File::create(&tmp)?;
        io::copy(&mut reader, &mut writer)?;
        writer.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    // Retry briefly in case antivirus holds a transient scan lock on the newly written binary.
    let mut last_err = None;
    for attempt in 0..5 {
        match fs::rename(&tmp, dst) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 4 {
                    thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err.unwrap_or_else(|| io::Error::other("atomic copy rename failed")))
}

/// Writes Windows Apps & Features uninstall metadata under `HKCU\<subkey>`.
pub fn write_uninstall_reg_entries(subkey: &str, install_dir: &Path, installed_exe: &Path) -> Result<(), String> {
    let install_loc = install_dir.to_string_lossy();
    let exe_str = installed_exe.to_string_lossy();
    let display_icon = format!("{exe_str},0");
    let uninstall_cmd = format!("\"{exe_str}\" -uninstall");

    win::reparse::set_and_verify_hkcu_sz(subkey, "DisplayName", "Muttstrap")?;
    win::reparse::set_and_verify_hkcu_sz(subkey, "DisplayVersion", env!("CARGO_PKG_VERSION"))?;
    win::reparse::set_and_verify_hkcu_sz(subkey, "InstallLocation", &install_loc)?;
    win::reparse::set_and_verify_hkcu_sz(subkey, "DisplayIcon", &display_icon)?;
    win::reparse::set_and_verify_hkcu_sz(subkey, "UninstallString", &uninstall_cmd)?;
    win::reparse::set_hkcu_dword(subkey, "NoModify", 1)?;
    win::reparse::set_hkcu_dword(subkey, "NoRepair", 1)?;
    Ok(())
}

fn detected_bootstrappers_note() -> String {
    let (Some(local), Some(roaming)) = (std::env::var_os("LOCALAPPDATA"), std::env::var_os("APPDATA")) else {
        return String::new();
    };
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let found = importer::detect_sources_with_home(Path::new(&local), Path::new(&roaming), home.as_deref());
    if found.is_empty() {
        return String::new();
    }
    let names: Vec<String> = found.into_iter().map(|s| s.label).collect();
    format!(
        "Detected existing bootstrapper config(s): {}. You can selectively import them in Settings after launch.",
        names.join(", ")
    )
}

fn prompt_installer_wizard(default_dir: &Path) -> InstallerChoice {
    let Ok(win) = InstallerWindow::new() else {
        return InstallerChoice::Install(InstallOptions::silent_defaults(default_dir.to_path_buf()));
    };
    let loc_store = Settings::open(Settings::default_path());
    let loc = crate::i18n::normalize_locale(&loc_store.get_str("locale", "en"));
    win.set_title_label(crate::i18n::t(loc, "installer_title").into());
    win.set_folder_label(crate::i18n::t(loc, "installer_folder").into());
    win.set_portable_label(crate::i18n::t(loc, "installer_portable").into());
    win.set_cancel_label(crate::i18n::t(loc, "btn_cancel").into());
    win.set_install_label(crate::i18n::t(loc, "installer_install").into());
    win.set_app_version(concat!("v", env!("CARGO_PKG_VERSION")).into());
    win.set_install_dir(default_dir.to_string_lossy().as_ref().into());
    win.set_detected_note(detected_bootstrappers_note().into());

    let choice: Rc<RefCell<InstallerChoice>> = Rc::new(RefCell::new(InstallerChoice::Cancel));
    {
        let choice_c = choice.clone();
        let weak = win.as_weak();
        win.on_install_clicked(move || {
            let Some(w) = weak.upgrade() else { return };
            let raw_dir = w.get_install_dir().to_string();
            let trimmed = raw_dir.trim();
            if trimmed.is_empty() {
                w.set_error_text("Please enter a valid install folder.".into());
                return;
            }
            *choice_c.borrow_mut() = InstallerChoice::Install(InstallOptions {
                install_dir: PathBuf::from(trimmed),
                create_start_menu: w.get_create_start_menu(),
                create_desktop: w.get_create_desktop(),
                create_launch_roblox: w.get_create_launch_roblox(),
                register_protocol: w.get_register_protocol(),
                launch_after: w.get_launch_after(),
            });
            let _ = slint::quit_event_loop();
        });
    }
    {
        let choice_c = choice.clone();
        win.on_portable_clicked(move || {
            *choice_c.borrow_mut() = InstallerChoice::Portable;
            let _ = slint::quit_event_loop();
        });
    }
    {
        let choice_c = choice.clone();
        win.on_cancel_clicked(move || {
            *choice_c.borrow_mut() = InstallerChoice::Cancel;
            let _ = slint::quit_event_loop();
        });
    }

    let _ = win.run();
    let mut guard = choice.borrow_mut();
    std::mem::replace(&mut *guard, InstallerChoice::Cancel)
}

/// Ensures Muttstrap is installed inside `%LOCALAPPDATA%\Muttstrap\Muttstrap.exe` (or user-chosen
/// folder via the first-run setup wizard). Returns `Some(exit_code)` when it handled installation
/// or cancellation, or `None` to continue normal startup in the current process.
pub fn ensure_installed(args: &[String]) -> Option<i32> {
    let has_snapshot = std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_some();
    if should_bypass_installer(cfg!(debug_assertions), has_snapshot, args) {
        return None;
    }

    let current_exe = std::env::current_exe().ok()?;
    let default_dir = roblox::local_dir()?;
    let recorded_dir = win::reparse::query_hkcu_sz(UNINSTALL_REG_KEY, "InstallLocation")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    if is_inside_install_dir(&current_exe, &default_dir)
        || recorded_dir
            .as_deref()
            .is_some_and(|d| is_inside_install_dir(&current_exe, d))
    {
        return None;
    }

    let opts = if wants_silent(args) {
        InstallOptions::silent_defaults(default_dir)
    } else {
        match prompt_installer_wizard(&default_dir) {
            InstallerChoice::Install(o) => o,
            InstallerChoice::Portable => return None,
            InstallerChoice::Cancel => return Some(0),
        }
    };

    let installed_exe = opts.install_dir.join("Muttstrap.exe");
    if let Err(e) = copy_file_atomic(&current_exe, &installed_exe) {
        log::line(LOG_CAT, &format!("First-run install copy failed: {e}"));
        win::show_error("Muttstrap Installer", &format!("Could not install Muttstrap: {e}"));
        return None;
    }

    if let Err(e) = write_uninstall_reg_entries(UNINSTALL_REG_KEY, &opts.install_dir, &installed_exe) {
        log::line(LOG_CAT, &format!("Uninstall registry write failed: {e}"));
    }

    // Persist shortcut & protocol choices and create selected shortcuts immediately.
    let store = Settings::open(Settings::default_path());
    store.set("desktopShortcutEnabled", serde_json::Value::Bool(opts.create_desktop));
    store.set("startMenuShortcutEnabled", serde_json::Value::Bool(opts.create_start_menu));
    store.set("launchRobloxShortcutEnabled", serde_json::Value::Bool(opts.create_launch_roblox));
    store.set(settings::PROTOCOL_INTERCEPTION.0, serde_json::Value::Bool(opts.register_protocol));
    let _ = store.save();
    shortcuts::sync_for_exe(&store, &installed_exe);

    if opts.register_protocol {
        let exe_text = installed_exe.to_string_lossy();
        for scheme in links::SCHEMES {
            for (k, n, v) in links::handler_values(scheme, &exe_text) {
                let _ = win::reparse::set_and_verify_hkcu_sz(&k, n, &v);
            }
        }
    }

    if !opts.launch_after {
        return Some(0);
    }

    let mut cmd = Command::new(&installed_exe);
    cmd.arg("--no-installer");
    for arg in args {
        if !arg.trim().eq_ignore_ascii_case("--silent") && !arg.trim().eq_ignore_ascii_case("/S") {
            cmd.arg(arg);
        }
    }
    match cmd.spawn() {
        Ok(_) => {
            log::line(LOG_CAT, "Installed and handed off to installed binary.");
            Some(0)
        }
        Err(e) => {
            log::line(LOG_CAT, &format!("Could not spawn installed binary: {e}"));
            None
        }
    }
}

/// True ONLY when a protocol handler's `shell\open\command` points to Muttstrap (so uninstall
/// never clobbers Bloxstrap, Fishstrap, or stock Roblox).
pub fn command_belongs_to_muttstrap(command: Option<&str>) -> bool {
    command.is_some_and(|c| c.to_ascii_lowercase().contains("muttstrap"))
}

fn find_uninstall_worker_pid(args: &[String]) -> Option<u32> {
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if a.trim().eq_ignore_ascii_case("--uninstall-worker") {
            let pid = iter.next().and_then(|p| p.trim().parse::<u32>().ok()).unwrap_or(0);
            return Some(pid);
        }
    }
    None
}

fn wants_uninstall(args: &[String]) -> bool {
    args.iter().any(|a| {
        let t = a.trim();
        t.eq_ignore_ascii_case("-uninstall") || t.eq_ignore_ascii_case("--uninstall")
    })
}

fn shortcut_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        dirs.push(PathBuf::from(profile).join("Desktop"));
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let programs = PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs");
        dirs.push(programs.join("Muttstrap"));
        dirs.push(programs);
    }
    dirs
}

fn remove_shortcuts() {
    for dir in shortcut_search_dirs() {
        for name in SHORTCUT_NAMES {
            let link = dir.join(name);
            if link.is_file() {
                if let Err(e) = fs::remove_file(&link) {
                    log::line(LOG_CAT, &format!("Could not remove shortcut {name}: {e}"));
                }
            }
        }
    }
}

fn remove_protocol_handlers_if_owned() {
    for scheme in links::SCHEMES {
        let cmd_key = format!(r"Software\Classes\{scheme}\shell\open\command");
        let current_cmd = win::reparse::query_hkcu_sz(&cmd_key, "");
        if command_belongs_to_muttstrap(current_cmd.as_deref()) {
            let tree = format!(r"Software\Classes\{scheme}");
            if let Err(e) = win::reparse::delete_hkcu_tree(&tree) {
                log::line(LOG_CAT, &format!("Could not delete protocol key {scheme}: {e}"));
            }
        } else {
            log::line(LOG_CAT, &format!("Leaving {scheme}: protocol handler intact (not owned by Muttstrap)."));
        }
    }
}

fn prompt_uninstall_confirmation() -> Option<bool> {
    let Ok(win) = UninstallWindow::new() else {
        return Some(false);
    };
    let loc_store = Settings::open(Settings::default_path());
    let loc = crate::i18n::normalize_locale(&loc_store.get_str("locale", "en"));
    win.set_title_label(crate::i18n::t(loc, "uninstaller_title").into());
    win.set_cancel_label(crate::i18n::t(loc, "btn_cancel").into());
    win.set_remove_label(crate::i18n::t(loc, "uninstaller_remove").into());
    if let Some(loc) = win::reparse::query_hkcu_sz(UNINSTALL_REG_KEY, "InstallLocation") {
        win.set_install_path(loc.into());
    }
    let confirmed: Rc<RefCell<Option<bool>>> = Rc::new(RefCell::new(None));
    {
        let confirmed_c = confirmed.clone();
        let weak = win.as_weak();
        win.on_confirm_uninstall(move || {
            let purge = weak.upgrade().is_some_and(|w| w.get_purge_userdata());
            *confirmed_c.borrow_mut() = Some(purge);
            let _ = slint::quit_event_loop();
        });
    }
    {
        let confirmed_c = confirmed.clone();
        win.on_cancel_clicked(move || {
            *confirmed_c.borrow_mut() = None;
            let _ = slint::quit_event_loop();
        });
    }
    let _ = win.run();
    confirmed.take()
}

/// Handles `-uninstall`, `--uninstall`, and `--uninstall-worker <pid>`.
/// Returns `Some(exit_code)` when handled, or `None` for normal startup.
pub fn handle_uninstall(args: &[String]) -> Option<i32> {
    if let Some(parent_pid) = find_uninstall_worker_pid(args) {
        return Some(run_uninstall_worker(parent_pid, wants_purge_userdata(args)));
    }
    if !wants_uninstall(args) {
        return None;
    }

    let purge_userdata = if wants_silent(args) || cfg!(test) {
        wants_purge_userdata(args)
    } else {
        match prompt_uninstall_confirmation() {
            Some(purge) => purge,
            None => return Some(0),
        }
    };

    let Ok(current_exe) = std::env::current_exe() else {
        return Some(1);
    };
    let temp_dir = std::env::temp_dir().join("MuttstrapUninstall");
    let worker_exe = temp_dir.join("MuttstrapUninstall.exe");
    if let Err(e) = copy_file_atomic(&current_exe, &worker_exe) {
        win::show_error("Muttstrap Uninstall", &format!("Could not prepare uninstaller: {e}"));
        return Some(1);
    }

    let pid = std::process::id().to_string();
    let mut cmd = Command::new(&worker_exe);
    cmd.args(["--uninstall-worker", &pid]);
    if purge_userdata {
        cmd.arg("--purge-userdata");
    }
    match cmd.spawn() {
        Ok(_) => Some(0),
        Err(e) => {
            win::show_error("Muttstrap Uninstall", &format!("Could not start uninstaller worker: {e}"));
            Some(1)
        }
    }
}

fn remove_dir_with_retries(dir: &Path, label: &str) {
    if !dir.exists() {
        return;
    }
    for attempt in 0..5 {
        match fs::remove_dir_all(dir) {
            Ok(()) => break,
            Err(_) if attempt < 4 => thread::sleep(Duration::from_millis(300)),
            Err(e) => log::line(LOG_CAT, &format!("Could not fully remove {label}: {e}")),
        }
    }
}

fn run_uninstall_worker(parent_pid: u32, purge_userdata: bool) -> i32 {
    let _ = win::reparse::wait_for_process_exit(parent_pid, UNINSTALL_WAIT_MS, false);

    let recorded_install_dir = win::reparse::query_hkcu_sz(UNINSTALL_REG_KEY, "InstallLocation")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);

    remove_protocol_handlers_if_owned();

    if let Err(e) = win::reparse::delete_hkcu_tree(UNINSTALL_REG_KEY) {
        log::line(LOG_CAT, &format!("Could not delete Uninstall registry key: {e}"));
    }

    remove_shortcuts();

    if let Some(local_dir) = roblox::local_dir() {
        remove_dir_with_retries(&local_dir, "LocalAppData folder");
    }
    if let Some(custom_dir) = recorded_install_dir {
        if roblox::local_dir().as_deref() != Some(custom_dir.as_path())
            && custom_dir.join("Muttstrap.exe").exists()
        {
            remove_dir_with_retries(&custom_dir, "custom install folder");
        }
    }
    if purge_userdata {
        let app_dir = settings::app_dir();
        remove_dir_with_retries(&app_dir, "AppData user data folder");
    }

    let temp_uninstall_dir = std::env::temp_dir().join("MuttstrapUninstall");
    let cleanup_cmd = format!("cmd.exe /c rmdir /s /q \"{}\"", temp_uninstall_dir.display());
    if let Err(e) = win::reparse::set_and_verify_hkcu_sz(RUN_ONCE_REG_KEY, RUN_ONCE_CLEANUP_VALUE, &cleanup_cmd) {
        log::line(LOG_CAT, &format!("Could not schedule RunOnce cleanup: {e}"));
    }

    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypass_gates_trigger_as_specified() {
        let empty: Vec<String> = vec![];
        assert!(should_bypass_installer(true, false, &empty), "debug builds bypass");
        assert!(should_bypass_installer(false, true, &empty), "dev snapshot bypasses");
        assert!(!should_bypass_installer(false, false, &empty), "release without flags runs installer");

        for flag in BYPASS_FLAGS {
            assert!(
                should_bypass_installer(false, false, &[flag.to_uppercase()]),
                "{flag} must bypass"
            );
        }
        assert!(wants_silent(&["--silent".into()]));
        assert!(wants_silent(&["/s".into()]));
        assert!(!wants_silent(&["--portable".into()]));
        assert!(wants_purge_userdata(&["--purge-userdata".into()]));
        assert!(!wants_purge_userdata(&["--uninstall".into()]));
    }

    #[test]
    fn install_dir_containment_checks_boundaries_case_insensitively() {
        let dir = Path::new(r"C:\Users\Alex\AppData\Local\Muttstrap");
        assert!(is_inside_install_dir(
            Path::new(r"c:\users\alex\appdata\local\muttstrap\Muttstrap.exe"),
            dir
        ));
        assert!(!is_inside_install_dir(
            Path::new(r"C:\Users\Alex\AppData\Local\Muttstrap2\Muttstrap.exe"),
            dir
        ));
        assert!(!is_inside_install_dir(Path::new(r"C:\Users\Alex\Downloads\Muttstrap.exe"), dir));
    }

    #[test]
    fn protocol_ownership_guard_never_clobbers_other_bootstrappers() {
        assert!(command_belongs_to_muttstrap(Some(
            r#""C:\Users\a\AppData\Local\Muttstrap\Muttstrap.exe" "%1""#
        )));
        assert!(command_belongs_to_muttstrap(Some(r#""D:\MUTTSTRAP\app.exe" "%1""#)));
        assert!(!command_belongs_to_muttstrap(Some(
            r#""C:\Users\a\AppData\Local\Bloxstrap\Bloxstrap.exe" "%1""#
        )));
        assert!(!command_belongs_to_muttstrap(Some(
            r#""C:\Users\a\AppData\Local\Roblox\Versions\version-123\RobloxPlayerBeta.exe" %1"#
        )));
        assert!(!command_belongs_to_muttstrap(None));
    }

    #[test]
    fn uninstall_registry_metadata_and_atomic_copy_work() {
        let dir = std::env::temp_dir().join(format!("muttstrap-firstrun-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let src = dir.join("source.bin");
        let dst = dir.join("dest").join("Muttstrap.exe");
        fs::write(&src, b"fake-binary-payload").unwrap();
        copy_file_atomic(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"fake-binary-payload");

        let subkey = format!(r"Software\MuttstrapTest\Uninstall_{}", std::process::id());
        let _ = win::reparse::delete_hkcu_tree(&subkey);
        write_uninstall_reg_entries(&subkey, &dir.join("dest"), &dst).unwrap();
        assert_eq!(win::reparse::query_hkcu_sz(&subkey, "DisplayName").as_deref(), Some("Muttstrap"));
        assert_eq!(
            win::reparse::query_hkcu_sz(&subkey, "DisplayVersion").as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(
            win::reparse::query_hkcu_sz(&subkey, "UninstallString").as_deref(),
            Some(format!("\"{}\" -uninstall", dst.display()).as_str())
        );

        win::reparse::delete_hkcu_tree(&subkey).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
