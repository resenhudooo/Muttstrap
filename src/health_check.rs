//! Non-destructive system & configuration self-check (`HealthCheck`).
//!
//! Checks app/local directory writability, `MAX_PATH` 260-char headroom (`active` + `parked` + 170-char tail),
//! `settings.json` integrity, running Roblox count, and 3s HTTPS probes to `clientsettingscdn.roblox.com`,
//! `setup.rbxcdn.com/versionStudio`, and GitHub releases.

use crate::privacy;
use crate::roblox;
use crate::scrubber;
use crate::settings::{self, Settings};
use crate::win;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
pub const MAX_PATH_LIMIT: usize = 260;
pub const ROBLOX_DEEPEST_TAIL: usize = 170;
pub const VERSION_FOLDER_SEGMENT: usize = 24; // "version-" (8) + 16-char hash

pub const URL_CLIENT_SETTINGS: &str =
    "https://clientsettingscdn.roblox.com/v2/client-version/WindowsPlayer";
pub const URL_SETUP_STUDIO: &str = "https://setup.rbxcdn.com/versionStudio";
// The web page, not api.github.com: a health probe must not spend the 60/hour API budget the
// update check needs.
pub const URL_GITHUB_RELEASES: &str = "https://github.com/4anti/Muttstrap/releases/latest";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckResult {
    pub category: String,
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct HealthCheckContext {
    pub app_dir: PathBuf,
    pub local_dir: PathBuf,
    pub local_appdata: Option<PathBuf>,
    pub settings_path: PathBuf,
    pub running_roblox_count: usize,
    pub run_network_probes: bool,
}

impl HealthCheckContext {
    pub fn from_env() -> Self {
        let app_dir = settings::app_dir();
        let local_appdata = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let local_dir = roblox::local_dir().unwrap_or_else(|| app_dir.join("local"));
        Self {
            settings_path: app_dir.join("settings.json"),
            app_dir,
            local_dir,
            local_appdata,
            running_roblox_count: win::pids_named(&[roblox::PLAYER_EXE]).len(),
            run_network_probes: true,
        }
    }
}

/// Runs all health checks against live environment paths + 3s network probes.
pub fn run_all(store: &Settings) -> Vec<CheckResult> {
    let ctx = HealthCheckContext::from_env();
    run_all_with(&ctx, store, &probe_http_3s)
}

/// Parameterized runner so unit tests can isolate filesystem paths and stub HTTP probes.
pub fn run_all_with(
    ctx: &HealthCheckContext,
    store: &Settings,
    probe: &dyn Fn(&str) -> (CheckStatus, String),
) -> Vec<CheckResult> {
    let mut results = Vec::new();
    add_environment_checks(&mut results, ctx);
    add_settings_and_runtime_checks(&mut results, ctx, store);
    if ctx.run_network_probes {
        add_network_checks(&mut results, store, probe);
    }
    results
}

fn add_environment_checks(results: &mut Vec<CheckResult>, ctx: &HealthCheckContext) {
    let cat = "Environment";

    results.push(CheckResult {
        category: cat.into(),
        name: "App version".into(),
        status: CheckStatus::Ok,
        detail: format!("Muttstrap v{}", env!("CARGO_PKG_VERSION")),
    });

    let (app_st, app_det) = test_writable(&ctx.app_dir);
    results.push(CheckResult {
        category: cat.into(),
        name: "AppData directory writable".into(),
        status: app_st,
        detail: app_det,
    });

    let (loc_st, loc_det) = test_writable(&ctx.local_dir);
    results.push(CheckResult {
        category: cat.into(),
        name: "LocalAppData directory writable".into(),
        status: loc_st,
        detail: loc_det,
    });

    let versions_dir = ctx.local_dir.join("version");
    let parked_dir = ctx.local_dir.join("ParkedVersions");
    let downloads_dir = ctx.local_dir.join("Downloads");

    results.push(CheckResult {
        category: cat.into(),
        name: "Versions directory".into(),
        status: if versions_dir.is_dir() { CheckStatus::Ok } else { CheckStatus::Warn },
        detail: if versions_dir.is_dir() {
            versions_dir.display().to_string()
        } else {
            "not yet created — will be created on first launch".into()
        },
    });

    results.push(CheckResult {
        category: cat.into(),
        name: "Downloads cache directory".into(),
        status: if downloads_dir.is_dir() { CheckStatus::Ok } else { CheckStatus::Warn },
        detail: if downloads_dir.is_dir() {
            downloads_dir.display().to_string()
        } else {
            "not yet created — will be created on first launch".into()
        },
    });

    let (path_st, path_det) = check_path_headroom(
        &versions_dir,
        &parked_dir,
        longest_profile_segment(&ctx.app_dir),
    );
    results.push(CheckResult {
        category: cat.into(),
        name: "Install path MAX_PATH headroom".into(),
        status: path_st,
        detail: path_det,
    });
}

fn add_settings_and_runtime_checks(
    results: &mut Vec<CheckResult>,
    ctx: &HealthCheckContext,
    store: &Settings,
) {
    let cat = "Settings & Runtime";

    let (set_st, set_det) = check_json_object_file(&ctx.settings_path, true);
    results.push(CheckResult {
        category: cat.into(),
        name: "settings.json integrity".into(),
        status: set_st,
        detail: set_det,
    });

    let ff_path = ctx.app_dir.join("fastflags.json");
    let (ff_st, ff_det) = check_json_object_file(&ff_path, true);
    results.push(CheckResult {
        category: cat.into(),
        name: "fastflags.json integrity".into(),
        status: ff_st,
        detail: ff_det,
    });

    results.push(CheckResult {
        category: cat.into(),
        name: "Privacy mode".into(),
        status: CheckStatus::Ok,
        detail: if store.get_bool(privacy::SETTING_KEY, false) {
            "on (truncates RobloxCookies.dat before launch)".into()
        } else {
            "off".into()
        },
    });

    results.push(CheckResult {
        category: cat.into(),
        name: "Multi Roblox".into(),
        status: CheckStatus::Ok,
        detail: if store.switch(settings::MULTI_INSTANCE) { "on" } else { "off" }.into(),
    });

    results.push(CheckResult {
        category: cat.into(),
        name: "Running Roblox instances".into(),
        status: CheckStatus::Ok,
        detail: format!("{} {} process(es) running", ctx.running_roblox_count, roblox::PLAYER_EXE),
    });

    let default_cookie = ctx
        .local_appdata
        .as_ref()
        .map(|l| l.join("Roblox").join("LocalStorage").join(privacy::COOKIE_FILE_NAME));
    let cookie_detail = match default_cookie {
        Some(p) if p.is_file() => format!("present at {}", p.display()),
        Some(_) => "not present (normal if Roblox has not written LocalStorage yet)".into(),
        None => "LOCALAPPDATA not set".into(),
    };
    results.push(CheckResult {
        category: cat.into(),
        name: "RobloxCookies.dat path".into(),
        status: CheckStatus::Ok,
        detail: cookie_detail,
    });
}

fn add_network_checks(
    results: &mut Vec<CheckResult>,
    store: &Settings,
    probe: &dyn Fn(&str) -> (CheckStatus, String),
) {
    let cat = "Network";
    for (name, url) in [
        ("Roblox client settings CDN", URL_CLIENT_SETTINGS),
        ("Roblox setup CDN (versionStudio)", URL_SETUP_STUDIO),
        ("GitHub releases", URL_GITHUB_RELEASES),
    ] {
        let (status, detail) = probe(url);
        results.push(CheckResult {
            category: cat.into(),
            name: name.into(),
            status,
            detail,
        });
    }

    let streak = store.get_i32("updateCheckFailureStreak", 0).max(0);
    let last = store.get_str("lastSuccessfulUpdateCheckUtc", "");
    let detail = if last.is_empty() {
        format!("no recorded update check yet ({streak} failure(s))")
    } else {
        format!("last success {last} ({streak} failure(s) since)")
    };
    let status = if streak == 0 {
        CheckStatus::Ok
    } else if streak < 5 {
        CheckStatus::Warn
    } else {
        CheckStatus::Fail
    };
    results.push(CheckResult {
        category: cat.into(),
        name: "Update check history".into(),
        status,
        detail,
    });
}

pub fn check_path_headroom(
    versions_dir: &Path,
    parked_dir: &Path,
    longest_profile_seg_len: usize,
) -> (CheckStatus, String) {
    let v_len = versions_dir.as_os_str().len();
    let p_len = parked_dir.as_os_str().len();
    let active_worst = v_len + 1 + VERSION_FOLDER_SEGMENT + 1 + ROBLOX_DEEPEST_TAIL;
    let parked_worst = p_len + 1 + longest_profile_seg_len + 1 + ROBLOX_DEEPEST_TAIL;
    let worst = active_worst.max(parked_worst);
    let headroom = (MAX_PATH_LIMIT as isize) - (worst as isize);
    let detail = format!(
        "deepest expected path ~{worst} chars vs {MAX_PATH_LIMIT} limit (active {active_worst}, parked {parked_worst}, profile segment {longest_profile_seg_len})"
    );
    if headroom >= 0 {
        (CheckStatus::Ok, format!("{headroom} chars spare — {detail}"))
    } else {
        (
            CheckStatus::Warn,
            format!("OVER by {} chars — {detail}. Deep Roblox files may hit Win32 MAX_PATH.", -headroom),
        )
    }
}

fn longest_profile_segment(app_dir: &Path) -> usize {
    let default_len = "profile-live-builtin".len();
    let p = app_dir.join("version-profiles.json");
    let Ok(bytes) = fs::read(p) else { return default_len };
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(body) else {
        return default_len;
    };
    let Some(arr) = obj.get("profiles").and_then(Value::as_array) else {
        return default_len;
    };
    arr.iter()
        .filter_map(|p| p.get("id").and_then(Value::as_str))
        .map(|id| "profile-".len() + id.len())
        .max()
        .unwrap_or(default_len)
        .max(default_len)
}

fn check_json_object_file(path: &Path, missing_is_warn: bool) -> (CheckStatus, String) {
    match fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (
            if missing_is_warn { CheckStatus::Warn } else { CheckStatus::Ok },
            format!("{} not created yet (using defaults)", path.display()),
        ),
        Err(e) => (CheckStatus::Fail, format!("cannot read {}: {e}", path.display())),
        Ok(bytes) => {
            let b = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
            match serde_json::from_slice::<Value>(b) {
                Ok(Value::Object(_)) => (CheckStatus::Ok, path.display().to_string()),
                Ok(_) => (
                    CheckStatus::Fail,
                    format!("{} root must be a JSON object (left untouched)", path.display()),
                ),
                Err(e) => (
                    CheckStatus::Fail,
                    format!("{} is corrupt JSON: {e} (left untouched)", path.display()),
                ),
            }
        }
    }
}

fn test_writable(dir: &Path) -> (CheckStatus, String) {
    if dir.as_os_str().is_empty() {
        return (CheckStatus::Fail, "path is empty".into());
    }
    if let Err(e) = fs::create_dir_all(dir) {
        return (CheckStatus::Fail, format!("cannot create {}: {e}", dir.display()));
    }
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let probe = dir.join(format!(".healthcheck-{}-{ns:x}.tmp", std::process::id()));
    match fs::write(&probe, b"probe") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            (CheckStatus::Ok, dir.display().to_string())
        }
        Err(e) => (CheckStatus::Fail, format!("not writable ({}): {e}", dir.display())),
    }
}

fn probe_http_3s(url: &str) -> (CheckStatus, String) {
    let agent = crate::http::build_agent(url, "Muttstrap-HealthCheck/1.0", PROBE_TIMEOUT, PROBE_TIMEOUT);
    match agent.get(url).timeout(PROBE_TIMEOUT).call() {
        Ok(resp) => (CheckStatus::Ok, format!("HTTP {}", resp.status())),
        Err(ureq::Error::Status(code, _)) if (200..500).contains(&code) => {
            (CheckStatus::Ok, format!("HTTP {code} (endpoint reachable)"))
        }
        Err(ureq::Error::Status(code, _)) => (CheckStatus::Warn, format!("HTTP {code}")),
        Err(ureq::Error::Transport(t)) => (CheckStatus::Fail, scrubber::scrub(&t.to_string())),
    }
}

/// Renders health check results into a human-readable, username-scrubbed report.
pub fn render(results: &[CheckResult]) -> String {
    let mut out = String::new();
    out.push_str(&format!("Muttstrap v{} — Health Check\n", env!("CARGO_PKG_VERSION")));
    let (h, m, s) = win::local_hms();
    out.push_str(&format!("Run at: {h:02}:{m:02}:{s:02} local\n"));

    let mut current_cat = String::new();
    let (mut ok, mut warn, mut fail) = (0usize, 0usize, 0usize);

    for r in results {
        if r.category != current_cat {
            current_cat = r.category.clone();
            out.push_str(&format!("\n== {} ==\n", current_cat));
        }
        let tag = match r.status {
            CheckStatus::Ok => {
                ok += 1;
                "[ OK ]"
            }
            CheckStatus::Warn => {
                warn += 1;
                "[WARN]"
            }
            CheckStatus::Fail => {
                fail += 1;
                "[FAIL]"
            }
        };
        out.push_str(&format!("{tag}  {}\n", r.name));
        if !r.detail.trim().is_empty() {
            out.push_str(&format!("        {}\n", r.detail));
        }
    }

    out.push_str(&format!(
        "\nSummary: {ok} OK, {warn} warn, {fail} fail, {} total.\n",
        ok + warn + fail
    ));
    scrubber::scrub(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_releases_url_points_to_4anti_muttstrap() {
        assert_eq!(
            URL_GITHUB_RELEASES,
            "https://github.com/4anti/Muttstrap/releases/latest"
        );
    }

    #[test]
    fn checks_writability_max_path_settings_and_probes_without_weao() {
        let base = std::env::temp_dir().join(format!("muttstrap-hc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let app_dir = base.join("Roaming").join("Muttstrap");
        let local_dir = base.join("Local").join("Muttstrap");
        fs::create_dir_all(&app_dir).unwrap();
        let settings_path = app_dir.join("settings.json");
        fs::write(&settings_path, "{broken-json").unwrap();

        let ctx = HealthCheckContext {
            app_dir: app_dir.clone(),
            local_dir: local_dir.clone(),
            local_appdata: Some(base.join("Local")),
            settings_path,
            running_roblox_count: 1,
            run_network_probes: true,
        };
        let store = Settings::open(app_dir.join("settings.json"));
        let probed = std::cell::RefCell::new(Vec::new());
        let res = run_all_with(&ctx, &store, &|url| {
            probed.borrow_mut().push(url.to_owned());
            (CheckStatus::Ok, "HTTP 200".into())
        });
        let probed = probed.into_inner();

        assert!(probed.contains(&URL_CLIENT_SETTINGS.to_owned()));
        assert!(probed.contains(&URL_SETUP_STUDIO.to_owned()));
        assert!(probed.contains(&URL_GITHUB_RELEASES.to_owned()));
        assert!(!probed.iter().any(|u| u.to_ascii_lowercase().contains("weao")));

        let settings_chk = res.iter().find(|r| r.name == "settings.json integrity").unwrap();
        assert_eq!(settings_chk.status, CheckStatus::Fail);

        let running_chk = res.iter().find(|r| r.name == "Running Roblox instances").unwrap();
        assert!(running_chk.detail.contains("1 RobloxPlayerBeta.exe"));

        // Long path triggers Warn headroom
        let long_versions = PathBuf::from(r"C:\").join("a".repeat(80)).join("version");
        let long_parked = PathBuf::from(r"C:\").join("a".repeat(80)).join("ParkedVersions");
        let (st, msg) = check_path_headroom(&long_versions, &long_parked, 44);
        assert_eq!(st, CheckStatus::Warn);
        assert!(msg.contains("OVER by"));

        let rendered = render(&res);
        assert!(rendered.contains("Summary:"));

        let _ = fs::remove_dir_all(&base);
    }
}
