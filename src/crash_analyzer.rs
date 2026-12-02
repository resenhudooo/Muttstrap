//! CrashAnalyzer & CrashRules: evaluates Muttstrap's own session logs FIRST in a
//! `[start - 20s, end + 20s]` window, then checks Roblox client logs (1 MiB tail, time-windowed),
//! returning `Unknown` rather than blaming unrelated healthy sessions.

use crate::log;
use crate::settings;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MAX_ROBLOX_READ_BYTES: u64 = 1024 * 1024;
pub const MAX_APP_LOG_READ_BYTES: u64 = 2 * 1024 * 1024;
pub const WINDOW_SLACK_MS: i64 = 20 * 1000;
pub const DEFAULT_LOOKBACK_MS: i64 = 5 * 60 * 1000;
const FILE_SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Ours,
    Theirs,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrashVerdict {
    pub fault: Fault,
    pub rule_id: String,
    pub message: String,
    pub certain: bool,
}

impl CrashVerdict {
    pub fn inconclusive() -> Self {
        Self {
            fault: Fault::Unknown,
            rule_id: "none".into(),
            message: String::new(),
            certain: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppLogSession {
    pub name: String,
    pub is_background_updater: bool,
    pub text: String,
}

/// Pure rule engine: evaluates Muttstrap session logs FIRST, then Roblox client logs.
/// Inputs should already be narrowed to the target time window.
pub fn evaluate(our_sessions: &[AppLogSession], roblox_logs: &[String]) -> CrashVerdict {
    for rule in OUR_RULES {
        for session in our_sessions {
            if (rule.matches)(session) {
                return CrashVerdict {
                    fault: Fault::Ours,
                    rule_id: rule.id.into(),
                    message: rule.message.into(),
                    certain: rule.certain,
                };
            }
        }
    }

    for log_text in roblox_logs {
        if let Some(verdict) = classify_roblox_log(log_text) {
            return verdict;
        }
    }

    CrashVerdict::inconclusive()
}

struct OursRule {
    id: &'static str,
    matches: fn(&AppLogSession) -> bool,
    message: &'static str,
    certain: bool,
}

const OUR_RULES: &[OursRule] = &[
    OursRule {
        id: "ours/install-deleted",
        matches: matches_deleted_install,
        message: "Muttstrap was clearing out the Roblox folder while your game was running, so Roblox lost files it needed.\n\nClose Roblox before starting another launch that updates it.",
        certain: true,
    },
    OursRule {
        id: "ours/install-overwritten",
        matches: matches_overwritten_install,
        message: "Muttstrap wrote a Roblox update into the folder your game was already running from, which corrupts the running copy.\n\nClose Roblox before letting an update run.",
        certain: true,
    },
    OursRule {
        id: "ours/client-killed",
        matches: matches_killed_clients,
        message: "Another launch needed to update Roblox and closed running client processes to do it, including this one.\n\nIf you use Multi Roblox, let one launch finish updating before starting the next.",
        certain: true,
    },
    OursRule {
        id: "ours/install-wiped-on-cancel",
        matches: matches_wiped_on_cancel,
        message: "A launch was cancelled part way through an update, and the Roblox folder was cleared while your game was still using it.\n\nLaunch again to restore a clean copy.",
        certain: true,
    },
    OursRule {
        id: "ours/layout-backoff",
        matches: matches_layout_backoff,
        message: "Muttstrap tried to move Roblox's install folder while a client was still running from it, and backed off.\n\nClose every Roblox window before switching version profiles.",
        certain: false,
    },
];

fn contains_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

fn matches_deleted_install(s: &AppLogSession) -> bool {
    const PATS: [&str; 6] = [
        "RemoveDirectoryRecursive",
        "ClearJunctionTargetContents",
        "Failed to clear the latest version directory",
        "removed redundant real dir",
        "Could not fully clean up installation",
        "Deleted active install",
    ];
    PATS.iter().any(|p| contains_ci(&s.text, p))
}

fn matches_overwritten_install(s: &AppLogSession) -> bool {
    const PATS: [&str; 4] = [
        "Bootstrapper.ExtractPackage",
        "FastZipEvents.OnFileFailure",
        "ExtractFileEntry",
        "Cannot unpack ",
    ];
    PATS.iter().any(|p| contains_ci(&s.text, p))
        || (s.is_background_updater
            && contains_ci(&s.text, "[Bootstrapper::ExtractPackage] Extracting "))
}

fn matches_killed_clients(s: &AppLogSession) -> bool {
    // Matches Muttstrap ("Closed 1 running Roblox process(es).", "Closed older Roblox process 1234.")
    // and ExploitStrap ("[Bootstrapper::KillRobloxInstances] Killed 1 Roblox process(es)").
    has_ci_prefix_digits_suffix(&s.text, "Closed ", " running Roblox process")
        || has_ci_prefix_digits_suffix(&s.text, "Closed older Roblox process ", "")
        || has_ci_prefix_digits_suffix(&s.text, "Killed ", " Roblox process")
}

fn matches_wiped_on_cancel(s: &AppLogSession) -> bool {
    let cancelled = contains_ci(&s.text, "[Bootstrapper::Cancel] Cancelling launch")
        || contains_ci(&s.text, "Cancelling launch")
        || contains_ci(&s.text, "Launch cancelled");
    let installing = contains_ci(&s.text, "SetStatus] Upgrading")
        || contains_ci(&s.text, "SetStatus] Installing")
        || contains_ci(&s.text, "Downloading Roblox...")
        || contains_ci(&s.text, "Installing Roblox...");
    cancelled && installing
}

fn matches_layout_backoff(s: &AppLogSession) -> bool {
    (contains_ci(&s.text, "Couldn't move ") && contains_ci(&s.text, "it's in use"))
        || contains_ci(&s.text, "VersionProfileLayout::EnsureActive")
        || contains_ci(&s.text, "VersionProfileLayout::TryMoveAside")
        || contains_ci(&s.text, "layout backed off")
        || contains_ci(&s.text, "backing off to parked")
}

/// Checks case-insensitively for `<prefix><1+ ASCII digits><suffix>`.
fn has_ci_prefix_digits_suffix(text: &str, prefix: &str, suffix: &str) -> bool {
    let b = text.as_bytes();
    let p = prefix.as_bytes();
    let s = suffix.as_bytes();
    if b.len() < p.len() + 1 + s.len() {
        return false;
    }
    for i in 0..=b.len() - (p.len() + 1 + s.len()) {
        if !b[i..i + p.len()].eq_ignore_ascii_case(p) {
            continue;
        }
        let mut j = i + p.len();
        let d_start = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j == d_start {
            continue;
        }
        if s.is_empty() || (j + s.len() <= b.len() && b[j..j + s.len()].eq_ignore_ascii_case(s)) {
            return true;
        }
    }
    false
}

fn classify_roblox_log(log_text: &str) -> Option<CrashVerdict> {
    if contains_ci(log_text, "DXGI_ERROR_DEVICE_REMOVED")
        || contains_ci(log_text, "DXGI_ERROR_DEVICE_HUNG")
    {
        return Some(CrashVerdict {
            fault: Fault::Theirs,
            rule_id: "theirs/gpu-device-lost".into(),
            message: "Roblox lost contact with your graphics card.\n\nUpdate your graphics driver, or roll it back if you updated it recently.".into(),
            certain: true,
        });
    }

    if count_socket_access_denied(log_text) >= 2 {
        return Some(CrashVerdict {
            fault: Fault::Theirs,
            rule_id: "theirs/socket-access-denied".into(),
            message: "Something on your PC is blocking Roblox from connecting (usually a firewall, antivirus, or VPN).\n\nAllow Roblox through, or disable the VPN, then try again.".into(),
            certain: true,
        });
    }

    if count_failed_connect_roblox(log_text) >= 3 {
        return Some(CrashVerdict {
            fault: Fault::Theirs,
            rule_id: "theirs/no-connection".into(),
            message: "Roblox could not reach its servers.\n\nCheck your connection and try again.".into(),
            certain: true,
        });
    }

    None
}

/// Counts matches of `OS_ERRNO:\s*10013\b|WSAEACCES|errno[:=\s]+10013\b` (case-insensitive).
fn count_socket_access_denied(text: &str) -> usize {
    let b = text.as_bytes();
    let mut count = 0usize;
    let mut i = 0usize;
    while i < b.len() {
        if let Some(len) = match_os_errno_10013(&b[i..])
            .or_else(|| match_ci_slice(&b[i..], b"WSAEACCES"))
            .or_else(|| match_errno_10013(&b[i..]))
        {
            count += 1;
            i += len;
        } else {
            i += 1;
        }
    }
    count
}

fn match_ci_slice(b: &[u8], pat: &[u8]) -> Option<usize> {
    (b.len() >= pat.len() && b[..pat.len()].eq_ignore_ascii_case(pat)).then_some(pat.len())
}

fn match_os_errno_10013(b: &[u8]) -> Option<usize> {
    const P: &[u8] = b"OS_ERRNO:";
    if b.len() < P.len() + 5 || !b[..P.len()].eq_ignore_ascii_case(P) {
        return None;
    }
    let mut j = P.len();
    while j < b.len() && b[j].is_ascii_whitespace() {
        j += 1;
    }
    match_10013_word(&b[j..]).map(|n| j + n)
}

fn match_errno_10013(b: &[u8]) -> Option<usize> {
    const P: &[u8] = b"errno";
    if b.len() < P.len() + 6 || !b[..P.len()].eq_ignore_ascii_case(P) {
        return None;
    }
    let mut j = P.len();
    let sep_start = j;
    while j < b.len() && (matches!(b[j], b':' | b'=') || b[j].is_ascii_whitespace()) {
        j += 1;
    }
    if j == sep_start {
        return None;
    }
    match_10013_word(&b[j..]).map(|n| j + n)
}

fn match_10013_word(b: &[u8]) -> Option<usize> {
    if !b.starts_with(b"10013") {
        return None;
    }
    let next_is_word = b.get(5).is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_');
    (!next_is_word).then_some(5)
}

/// Counts matches of `Failed to connect to \S*roblox\.com` (case-insensitive).
fn count_failed_connect_roblox(text: &str) -> usize {
    const P: &[u8] = b"Failed to connect to ";
    let b = text.as_bytes();
    let mut count = 0usize;
    let mut i = 0usize;
    while i + P.len() <= b.len() {
        if b[i..i + P.len()].eq_ignore_ascii_case(P) {
            let mut j = i + P.len();
            while j < b.len() && !b[j].is_ascii_whitespace() {
                j += 1;
            }
            let host_tok = &b[i + P.len()..j];
            if host_tok
                .windows(b"roblox.com".len())
                .any(|w| w.eq_ignore_ascii_case(b"roblox.com"))
            {
                count += 1;
                i = j;
                continue;
            }
        }
        i += 1;
    }
    count
}

pub fn is_background_updater_log(content: &str) -> bool {
    contains_ci(content, "Opening background updater")
        || contains_ci(content, "LaunchHandler::LaunchBackgroundUpdater")
        || contains_ci(content, "backgroundupdater")
}

/// Parses leading UTC timestamp in `yyyy-MM-ddTHH:mm:ssZ` or `yyyy-MM-ddTHH:mm:ss.fffZ`
/// format into UTC milliseconds since Unix epoch.
pub fn parse_timestamp_utc_ms(line: &str) -> Option<i64> {
    let b = line.as_bytes();
    if b.len() >= 20 && b[19] == b'Z' && b[4] == b'-' && b[7] == b'-' && b[10] == b'T' && b[13] == b':' && b[16] == b':' {
        return parse_iso_parts(&line[..19], 0);
    }
    if b.len() >= 24
        && b[23] == b'Z'
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b'.'
    {
        let ms: i64 = line[20..23].parse().ok()?;
        return parse_iso_parts(&line[..19], ms);
    }
    None
}

fn parse_iso_parts(dt: &str, millis: i64) -> Option<i64> {
    let year: i64 = dt.get(0..4)?.parse().ok()?;
    let month: u32 = dt.get(5..7)?.parse().ok()?;
    let day: u32 = dt.get(8..10)?.parse().ok()?;
    let hour: i64 = dt.get(11..13)?.parse().ok()?;
    let min: i64 = dt.get(14..16)?.parse().ok()?;
    let sec: i64 = dt.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=59).contains(&sec)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3_600 + min * 60 + sec;
    Some(secs * 1000 + millis)
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(m);
    let d = i64::from(d);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Keeps only lines falling inside `[start_ms, end_ms]`. Untimestamped continuation lines
/// (such as stack traces) inherit the previous timestamped line's inclusion state.
pub fn narrow_to_window(content: &str, start_ms: i64, end_ms: i64) -> String {
    let mut kept = String::new();
    let mut saw_timestamp = false;
    let mut keeping = false;

    for raw_line in content.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        if let Some(stamp) = parse_timestamp_utc_ms(line) {
            saw_timestamp = true;
            keeping = stamp >= start_ms && stamp <= end_ms;
        } else if !saw_timestamp {
            continue;
        }
        if keeping {
            kept.push_str(line);
            kept.push('\n');
        }
    }

    kept
}

fn read_tail(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let mut f = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_ALL)
        .open(path)?;
    let len = f.metadata()?.len();
    if len > max_bytes {
        f.seek(SeekFrom::End(-(max_bytes as i64)))?;
    }
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn now_utc_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn system_time_to_ms(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn read_our_sessions(
    start_ms: i64,
    end_ms: i64,
    app_logs_dir: Option<&Path>,
    live_utc_lines: &[(i64, String)],
) -> Vec<AppLogSession> {
    let mut sessions = Vec::new();

    let live_in_window: Vec<&str> = live_utc_lines
        .iter()
        .filter(|(ts, _)| *ts >= start_ms && *ts <= end_ms)
        .map(|(_, line)| line.as_str())
        .collect();
    if !live_in_window.is_empty() {
        let joined = live_in_window.join("\n");
        let full_live: String = live_utc_lines.iter().map(|(_, l)| l.as_str()).collect::<Vec<_>>().join("\n");
        sessions.push(AppLogSession {
            name: "current-session".into(),
            is_background_updater: is_background_updater_log(&full_live),
            text: joined,
        });
    }

    if let Some(dir) = app_logs_dir.filter(|d| d.is_dir()) {
        if let Ok(entries) = fs::read_dir(dir) {
            let mut candidates: Vec<(SystemTime, PathBuf)> = entries
                .flatten()
                .filter_map(|e| {
                    let p = e.path();
                    if !p.is_file()
                        || !p.extension().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("log"))
                    {
                        return None;
                    }
                    let mtime = e.metadata().ok()?.modified().ok()?;
                    (system_time_to_ms(mtime) >= start_ms).then_some((mtime, p))
                })
                .collect();
            candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
            for (_, p) in candidates.into_iter().take(20) {
                if let Ok(content) = read_tail(&p, MAX_APP_LOG_READ_BYTES) {
                    let narrowed = narrow_to_window(&content, start_ms, end_ms);
                    if !narrowed.is_empty() {
                        sessions.push(AppLogSession {
                            name: p.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
                            is_background_updater: is_background_updater_log(&content),
                            text: narrowed,
                        });
                    }
                }
            }
        }
    }

    sessions
}

fn read_roblox_logs(
    start_ms: i64,
    end_ms: i64,
    client_log_path: Option<&Path>,
    roblox_logs_dir: Option<&Path>,
) -> Vec<String> {
    let mut logs = Vec::new();

    if let Some(p) = client_log_path.filter(|p| p.is_file()) {
        if let Ok(tail) = read_tail(p, MAX_ROBLOX_READ_BYTES) {
            let narrowed = narrow_to_window(&tail, start_ms, end_ms);
            if !narrowed.is_empty() {
                logs.push(narrowed);
            }
            return logs;
        }
    }

    let Some(dir) = roblox_logs_dir.filter(|d| d.is_dir()) else {
        return logs;
    };
    let Ok(entries) = fs::read_dir(dir) else { return logs };
    let mut candidates: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if !p.is_file()
                || !p.extension().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("log"))
            {
                return None;
            }
            let mtime = e.metadata().ok()?.modified().ok()?;
            (system_time_to_ms(mtime) >= start_ms).then_some((mtime, p))
        })
        .collect();
    candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, p) in candidates.into_iter().take(3) {
        if let Ok(tail) = read_tail(&p, MAX_ROBLOX_READ_BYTES) {
            let narrowed = narrow_to_window(&tail, start_ms, end_ms);
            if !narrowed.is_empty() {
                logs.push(narrowed);
            }
        }
    }
    logs
}

/// Runs crash analysis against explicit log paths/sessions (testable, no global env dependency).
pub fn analyze_with(
    client_start_utc_ms: Option<i64>,
    client_end_utc_ms: Option<i64>,
    client_log_path: Option<&Path>,
    app_logs_dir: Option<&Path>,
    roblox_logs_dir: Option<&Path>,
    live_utc_lines: &[(i64, String)],
) -> CrashVerdict {
    let end_ms = client_end_utc_ms.unwrap_or_else(now_utc_ms) + WINDOW_SLACK_MS;
    let start_ms = client_start_utc_ms
        .unwrap_or(end_ms - DEFAULT_LOOKBACK_MS)
        - WINDOW_SLACK_MS;

    let our_sessions = read_our_sessions(start_ms, end_ms, app_logs_dir, live_utc_lines);
    let roblox_logs = read_roblox_logs(start_ms, end_ms, client_log_path, roblox_logs_dir);
    evaluate(&our_sessions, &roblox_logs)
}

/// Runs crash analysis for the recent window using Muttstrap's live session + Roblox logs.
pub fn analyze_default() -> CrashVerdict {
    let app_logs = settings::app_dir().join("logs");
    let rbx_logs = std::env::var_os("LOCALAPPDATA")
        .map(|l| PathBuf::from(l).join("Roblox").join("logs"));
    let live = log::utc_snapshot();
    let verdict = analyze_with(
        None,
        None,
        None,
        Some(&app_logs),
        rbx_logs.as_deref(),
        &live,
    );
    log::line(
        "CrashAnalyzer",
        &format!("Verdict: {:?} via '{}' (certain={})", verdict.fault, verdict.rule_id, verdict.certain),
    );
    verdict
}

/// Convenience helper for future/watcher callers tracking a known client lifetime & log path.
#[allow(dead_code)]
pub fn analyze_client(
    client_start_utc_ms: Option<i64>,
    client_end_utc_ms: Option<i64>,
    client_log_path: Option<&Path>,
) -> CrashVerdict {
    let app_logs = settings::app_dir().join("logs");
    let rbx_logs = std::env::var_os("LOCALAPPDATA")
        .map(|l| PathBuf::from(l).join("Roblox").join("logs"));
    let live = log::utc_snapshot();
    analyze_with(
        client_start_utc_ms,
        client_end_utc_ms,
        client_log_path,
        Some(&app_logs),
        rbx_logs.as_deref(),
        &live,
    )
}

#[allow(dead_code)]
fn _unused_duration_keep(_: Duration) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ours_rules_beat_theirs_when_both_match() {
        let our = vec![AppLogSession {
            name: "session.log".into(),
            is_background_updater: false,
            text: "12:00:01 [Launch] Closed 2 running Roblox process(es).".into(),
        }];
        let rbx = vec![
            "2026-08-19T12:00:02.000Z,0.1,1,6,Error DXGI_ERROR_DEVICE_REMOVED".into(),
        ];
        let v = evaluate(&our, &rbx);
        assert_eq!(v.fault, Fault::Ours);
        assert_eq!(v.rule_id, "ours/client-killed");
        assert!(v.certain);
    }

    #[test]
    fn healthy_roblox_log_returns_unknown_even_with_blocked_dll_noise() {
        let rbx = vec![
            "2026-08-19T12:00:02.000Z,0.1,1,6,Info Blocked DLL: dxgi.dll\n\
             2026-08-19T12:00:05.000Z,0.2,1,6,Info OS_ERRNO: 10013 once\n\
             2026-08-19T12:00:06.000Z,0.3,1,6,Info Failed to connect to apis.roblox.com\n\
             2026-08-19T12:00:07.000Z,0.4,1,6,Info Graceful shutdown".into(),
        ];
        let v = evaluate(&[], &rbx);
        assert_eq!(v.fault, Fault::Unknown);
        assert_eq!(v.rule_id, "none");
        assert!(v.message.is_empty());
    }

    #[test]
    fn evaluates_all_ours_and_theirs_rules() {
        let deleted = AppLogSession {
            name: "s1".into(),
            is_background_updater: false,
            text: "Failed to clear the latest version directory".into(),
        };
        assert_eq!(evaluate(&[deleted], &[]).rule_id, "ours/install-deleted");

        let overwritten = AppLogSession {
            name: "s2".into(),
            is_background_updater: true,
            text: "[Bootstrapper::ExtractPackage] Extracting RobloxApp.zip".into(),
        };
        assert_eq!(evaluate(&[overwritten], &[]).rule_id, "ours/install-overwritten");

        let cancelled = AppLogSession {
            name: "s3".into(),
            is_background_updater: false,
            text: "[Bootstrapper::Cancel] Cancelling launch\nSetStatus] Installing".into(),
        };
        assert_eq!(evaluate(&[cancelled], &[]).rule_id, "ours/install-wiped-on-cancel");

        let backoff = AppLogSession {
            name: "s4".into(),
            is_background_updater: false,
            text: "Couldn't move version-abc because it's in use".into(),
        };
        let vb = evaluate(&[backoff], &[]);
        assert_eq!(vb.rule_id, "ours/layout-backoff");
        assert!(!vb.certain);

        let gpu = evaluate(&[], &["DXGI_ERROR_DEVICE_HUNG".into()]);
        assert_eq!(gpu.fault, Fault::Theirs);
        assert_eq!(gpu.rule_id, "theirs/gpu-device-lost");

        let sock = evaluate(&[], &["OS_ERRNO: 10013\nWSAEACCES\nOS_ERRNO: 100134".into()]);
        assert_eq!(sock.rule_id, "theirs/socket-access-denied");
        // single 100134 should NOT count as 10013
        let not_sock = evaluate(&[], &["OS_ERRNO: 100134\nOS_ERRNO: 10013".into()]);
        assert_eq!(not_sock.fault, Fault::Unknown);

        let net = evaluate(
            &[],
            &["Failed to connect to apis.roblox.com\n\
               Failed to connect to auth.roblox.com\n\
               Failed to connect to www.roblox.com"
                .into()],
        );
        assert_eq!(net.rule_id, "theirs/no-connection");
    }

    #[test]
    fn narrow_to_window_filters_by_time_and_keeps_stack_traces() {
        let log = "\
partial leading line\n\
2026-08-19T10:00:00Z [Launch] Old line\n\
2026-08-19T12:00:05Z [Launch] Crash line\n\
   at Foo.Bar()\n\
2026-08-19T12:05:00Z [Launch] Too late\n";
        let start = parse_timestamp_utc_ms("2026-08-19T12:00:00Z").unwrap();
        let end = parse_timestamp_utc_ms("2026-08-19T12:01:00Z").unwrap();
        let kept = narrow_to_window(log, start, end);
        assert!(!kept.contains("partial leading line"));
        assert!(!kept.contains("Old line"));
        assert!(kept.contains("Crash line"));
        assert!(kept.contains("at Foo.Bar()"));
        assert!(!kept.contains("Too late"));
    }

    #[test]
    fn scoped_watched_client_log_ignores_other_noisy_roblox_logs() {
        let base = std::env::temp_dir().join(format!("muttstrap-crash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let rbx_dir = base.join("rbx_logs");
        fs::create_dir_all(&rbx_dir).unwrap();

        let watched = rbx_dir.join("watched_Player.log");
        let noisy_other = rbx_dir.join("other_Player.log");
        fs::write(&watched, "2026-08-19T12:00:02.000Z,0.1,1,6,Info Healthy\n").unwrap();
        fs::write(&noisy_other, "2026-08-19T12:00:02.000Z,0.1,1,6,Error DXGI_ERROR_DEVICE_REMOVED\n").unwrap();

        let start = parse_timestamp_utc_ms("2026-08-19T12:00:00Z").unwrap();
        let end = parse_timestamp_utc_ms("2026-08-19T12:01:00Z").unwrap();
        let v = analyze_with(Some(start), Some(end), Some(&watched), None, Some(&rbx_dir), &[]);
        assert_eq!(v.fault, Fault::Unknown, "watched healthy client must not blame noisy sibling log");

        let _ = fs::remove_dir_all(&base);
    }
}
