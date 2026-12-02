//! Background Roblox updates, with Bloxstrap's rules: when a Roblox update is out, start the build
//! that is already installed right away and install the new one in a hidden
//! `--background-update <version>` process, so the next launch is instant.
use crate::install::{self, InstallProgress, Plan};
use crate::settings::{self, Settings};
use crate::version_profiles::LIVE_BUILTIN_PROFILE_ID;
use crate::{log, roblox, win};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::thread::sleep;
use std::time::{Duration, Instant};

pub const FLAG: &str = "--background-update";
const MUTEX: &str = "Muttstrap-BackgroundUpdater";
const EVENT: &str = "Muttstrap-BackgroundUpdater-Event";
/// Bloxstrap's floor: a second build must fit next to the one that keeps running.
const MIN_FREE_BYTES: u64 = 5_000_000_000;
/// A foreground install waits this long for a running background install to finish first.
const WAIT_LIMIT: Duration = Duration::from_secs(600);
const WAIT_POLL: Duration = Duration::from_millis(500);

/// Why a launch cannot defer its update; `Ok` means the installed build may start now.
pub fn eligibility(
    enabled: bool,
    profile_id: &str,
    channel: &str,
    old_minor: Option<u32>,
    latest_minor: Option<u32>,
    free_bytes: Option<u64>,
) -> Result<(), &'static str> {
    if !enabled {
        return Err("background updates are off");
    }
    // other profiles share their folder with the version they are about to install (park-and-rename)
    if !profile_id.eq_ignore_ascii_case(LIVE_BUILTIN_PROFILE_ID) || !channel.eq_ignore_ascii_case("LIVE") {
        return Err("only the built-in LIVE profile updates in the background");
    }
    if free_bytes.is_some_and(|f| f < MIN_FREE_BYTES) {
        return Err("less than 5 GB free");
    }
    match (old_minor, latest_minor) {
        (Some(old), Some(new)) if old > new => Err("the new build is a downgrade"),
        // Roblox still admits a client one release behind, never two
        (Some(old), Some(new)) if new - old <= 1 => Ok(()),
        (Some(_), Some(_)) => Err("the installed build is more than one release behind"),
        _ => Err("version numbers are unknown"),
    }
}

/// Minor number of a dotted Roblox version (`0.701.0.7010706` -> 701).
pub fn minor_of(version: &str) -> Option<u32> {
    version.split('.').nth(1)?.parse().ok()
}

/// When `plan` needs an install that may wait, starts the background installer and returns the
/// installed exe to launch instead. `None` = install in the foreground as usual.
pub fn try_defer(store: &Settings, plan: &Plan, profile_id: &str, versions_root: &Path) -> Option<PathBuf> {
    if !plan.needs_install || !store.switch(settings::BACKGROUND_UPDATES) {
        return None;
    }
    let old_exe = roblox::newest_build(versions_root)?;
    let latest_minor = install::latest_version_number_for_channel(&plan.channel).as_deref().and_then(minor_of);
    let verdict = eligibility(
        true,
        profile_id,
        &plan.channel,
        win::exe_version_minor(&old_exe),
        latest_minor,
        win::free_disk_space(versions_root),
    );
    if let Err(why) = verdict {
        log::line(log::LAUNCH, &format!("Updating Roblox now: {why}."));
        return None;
    }
    if !win::mutex_exists(MUTEX) {
        let me = std::env::current_exe().ok()?;
        if let Err(e) = win::spawn_hidden(&me, &[FLAG, &plan.version]) {
            log::line(log::LAUNCH, &format!("Background update could not start ({e}); updating now."));
            return None;
        }
    }
    log::line(log::LAUNCH, &format!("Launching the installed build; {} installs in the background.", plan.version));
    Some(old_exe)
}

/// Before a foreground install: lets a running background install finish, so two installers never
/// write the same folder. Gives up after [`WAIT_LIMIT`] or on cancel.
pub fn wait_if_running(cancel: &AtomicBool, report: &dyn Fn(&InstallProgress)) {
    let started = Instant::now();
    while win::mutex_exists(MUTEX) && started.elapsed() < WAIT_LIMIT {
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        report(&InstallProgress::indeterminate("Finishing the background Roblox update..."));
        sleep(WAIT_POLL);
    }
}

/// The build named after the flag: `None` without the flag, `Some(None)` when it is missing or unsafe.
fn requested_version(args: &[String]) -> Option<Option<&String>> {
    let at = args.iter().position(|a| a.eq_ignore_ascii_case(FLAG))?;
    Some(args.get(at + 1).filter(|v| install::is_valid_version_guid(v)))
}

/// Entry for `--background-update <version>`: installs that build quietly, then exits.
pub fn handle_arg(args: &[String]) -> Option<i32> {
    let Some(version) = requested_version(args)? else {
        log::line(log::LAUNCH, "Background update skipped: missing or invalid version.");
        return Some(2);
    };
    let Some(lock) = win::hold_named_lock(MUTEX, EVENT) else { return Some(1) };
    if !lock.owned {
        return Some(0); // another background install is already running
    }
    let Some(root) = roblox::versions_root() else { return Some(1) };
    let dir = root.join(version);
    let plan = Plan { version: version.clone(), channel: "LIVE".into(), dir: dir.clone(), needs_install: !roblox::is_complete(&dir) };
    let started = Instant::now();
    let code = match install::ensure_with_progress(&plan, &AtomicBool::new(false), &|_| {}) {
        Ok(_) => {
            log::line(log::LAUNCH, &format!("Background update installed {version} in {}s.", started.elapsed().as_secs()));
            0
        }
        Err(e) => {
            log::line(log::LAUNCH, &format!("Background update of {version} failed: {e}"));
            1
        }
    };
    drop(lock);
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_bloxstraps_background_update_rules() {
        let ok = |old, new| eligibility(true, LIVE_BUILTIN_PROFILE_ID, "LIVE", old, new, Some(MIN_FREE_BYTES));
        assert!(ok(Some(701), Some(701)).is_ok());
        assert!(ok(Some(700), Some(701)).is_ok());
        assert!(ok(Some(699), Some(701)).unwrap_err().contains("more than one"));
        assert!(ok(Some(702), Some(701)).unwrap_err().contains("downgrade"));
        assert!(ok(None, Some(701)).is_err());
        assert!(eligibility(false, LIVE_BUILTIN_PROFILE_ID, "LIVE", Some(1), Some(1), None).is_err());
        assert!(eligibility(true, "my-profile", "LIVE", Some(1), Some(1), None).is_err());
        assert!(eligibility(true, LIVE_BUILTIN_PROFILE_ID, "zbeta", Some(1), Some(1), None).is_err());
        assert!(eligibility(true, LIVE_BUILTIN_PROFILE_ID, "LIVE", Some(1), Some(1), Some(1 << 30)).unwrap_err().contains("5 GB"));
    }

    #[test]
    fn reads_the_minor_from_dotted_versions() {
        assert_eq!(minor_of("0.701.0.7010706"), Some(701));
        assert_eq!(minor_of("garbage"), None);
    }

    #[test]
    fn rejects_bad_background_update_args() {
        assert_eq!(requested_version(&["--main".into()]), None);
        assert_eq!(requested_version(&[FLAG.into(), "../../evil".into()]), Some(None));
        assert_eq!(requested_version(&[FLAG.into()]), Some(None));
        let ok = [FLAG.to_owned(), "version-2c6fd5e09aaf4cfa".to_owned()];
        assert_eq!(requested_version(&ok), Some(Some(&ok[1])));
    }
}
