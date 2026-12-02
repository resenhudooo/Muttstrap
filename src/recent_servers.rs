//! Home "Recent servers": the last servers joined, read from Roblox's own Player logs, so joins from any
//! launcher (website, FFM, Muttstrap) show up: game picture, place / universe / server ids, when, where
//! and how long you played. Each row rejoins that exact server through Home's Play.
use crate::activity::{self, LogEvent};
use crate::roblox_api::DecodedImage;
use crate::{AppWindow, HomeRecentServer, HomeState};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// Rows shown on Home.
const SHOWN: usize = 5;
/// Newest Player logs scanned (one per Roblox session).
const LOGS_SCANNED: usize = 30;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recent {
    pub place_id: i64,
    pub universe_id: i64,
    pub job_id: String,
    pub ip: String,
    pub joined_unix: u64,
    /// last log line of the visit (next join, or the end of the log); 0 = unknown
    pub left_unix: u64,
}

/// Unix seconds of a `YYYY-MM-DDTHH:MM:SS` (or `YYYYMMDDTHHMMSS`) stamp at the start of `s`.
fn stamp_unix(s: &str) -> Option<u64> {
    let digits: String = s.chars().take(19).filter(char::is_ascii_digit).collect();
    if digits.len() < 14 {
        return None;
    }
    let n = |a: usize, b: usize| digits[a..b].parse::<i64>().ok();
    let (y, m, d, hh, mm, ss) = (n(0, 4)?, n(4, 6)?, n(6, 8)?, n(8, 10)?, n(10, 12)?, n(12, 14)?);
    // days from civil (Howard Hinnant)
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + hh * 3600 + mm * 60 + ss).ok()
}

/// Joins in one log, oldest first. A public UDMUX address seen after a join replaces the internal one;
/// a visit ends at the next join or at the last stamped line of the log.
fn joins_in(path: &Path) -> Vec<Recent> {
    let file_time = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.split('_').find(|p| p.len() == 16 && p.ends_with('Z')))
        .and_then(stamp_unix)
        .unwrap_or(0);
    let Ok(f) = activity::open_shared_read(path) else { return Vec::new() };
    let mut out: Vec<Recent> = Vec::new();
    let mut last_stamp = file_time;
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        let stamp = stamp_unix(&line);
        if let Some(t) = stamp {
            last_stamp = t;
        }
        match activity::parse_log_line(&line) {
            Some(LogEvent::Joining { job_id, place_id, machine_address }) => {
                let joined = stamp.unwrap_or(last_stamp);
                if let Some(prev) = out.last_mut() {
                    prev.left_unix = joined;
                }
                out.push(Recent { place_id, job_id, ip: machine_address, joined_unix: joined, ..Default::default() });
            }
            Some(LogEvent::UdmuxIp { udmux_ip, .. }) if activity::is_public_ipv4(&udmux_ip) => {
                if let Some(last) = out.last_mut() {
                    last.ip = udmux_ip;
                }
            }
            Some(LogEvent::UniverseLoaded { universe_id, .. }) => {
                if let Some(last) = out.last_mut() {
                    last.universe_id = universe_id;
                }
            }
            _ => {}
        }
    }
    if let Some(last) = out.last_mut() {
        last.left_unix = last_stamp;
    }
    out
}

/// The newest `limit` different servers joined, newest first.
pub fn scan(logs_dir: &Path, limit: usize) -> Vec<Recent> {
    let mut logs: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(logs_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name.contains("_Player_") && name.ends_with(".log") && !name.contains("CrashHandler")
        })
        .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p)))
        .collect();
    logs.sort_by_key(|l| std::cmp::Reverse(l.0));
    let mut all: Vec<Recent> = logs.iter().take(LOGS_SCANNED).flat_map(|(_, p)| joins_in(p)).collect();
    all.sort_by_key(|r| std::cmp::Reverse(r.joined_unix));
    let mut seen = std::collections::HashSet::new();
    all.retain(|r| seen.insert(r.job_id.clone()));
    all.truncate(limit);
    all
}

fn ago(joined: u64, now: u64) -> String {
    let s = now.saturating_sub(joined);
    match s {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86_399 => format!("{} h ago", s / 3600),
        _ => format!("{} d ago", s / 86_400),
    }
}

/// "1 h 05 min", "12 min", "under a minute"; "" when unknown.
fn played(r: &Recent) -> String {
    if r.left_unix <= r.joined_unix {
        return String::new();
    }
    let m = (r.left_unix - r.joined_unix) / 60;
    match m {
        0 => "under a minute".into(),
        1..=59 => format!("{m} min"),
        _ => format!("{} h {:02} min", m / 60, m % 60),
    }
}

/// Everything one row shows (the picture is decoded off the UI thread, turned into an image on it).
struct Row {
    recent: Recent,
    game: String,
    place: String,
    when: String,
    played: String,
    icon: Option<DecodedImage>,
}

fn build_row(r: Recent, now: u64, opt_in: bool) -> Row {
    let place = if activity::is_public_ipv4(&r.ip) {
        crate::datacenters::resolve_region(&r.ip, opt_in).unwrap_or_else(|| "Unknown location".into())
    } else {
        "Unknown location".into()
    };
    let name = activity::universe_name(r.place_id);
    let game = if name.trim().is_empty() { format!("Place {}", r.place_id) } else { name };
    Row {
        game,
        place,
        when: ago(r.joined_unix, now),
        played: played(&r),
        icon: crate::roblox_api::place_icon(r.place_id),
        recent: r,
    }
}

/// Reads the logs and builds every row (names and pictures need the network: call off the UI thread).
fn load_rows() -> Vec<Row> {
    let found = activity::roblox_logs_dir().map(|d| scan(&d, SHOWN)).unwrap_or_default();
    let (now, opt_in) = (activity::unix_now_secs(), crate::datacenters::ipinfo_opted_in());
    found.into_iter().map(|r| build_row(r, now, opt_in)).collect()
}

fn show_rows(a: &AppWindow, rows: Vec<Row>) {
    let hs = a.global::<HomeState>();
    let items: Vec<HomeRecentServer> = rows
        .into_iter()
        .map(|row| HomeRecentServer {
            place_id: row.recent.place_id.to_string().into(),
            universe_id: if row.recent.universe_id > 0 { row.recent.universe_id.to_string().into() } else { "".into() },
            job_id: row.recent.job_id.as_str().into(),
            game: row.game.into(),
            place: row.place.into(),
            when: row.when.into(),
            played: row.played.into(),
            has_icon: row.icon.is_some(),
            icon: row.icon.map(|d| d.to_slint()).unwrap_or_default(),
        })
        .collect();
    hs.set_recent_servers(ModelRc::new(VecModel::from(items)));
    hs.set_recent_loading(false);
}

/// Re-reads the logs on a worker and fills the Home card.
pub fn refresh(app: &AppWindow) {
    let weak = app.as_weak();
    app.global::<HomeState>().set_recent_loading(true);
    std::thread::spawn(move || {
        let rows = load_rows();
        let _ = weak.upgrade_in_event_loop(move |a| show_rows(&a, rows));
    });
}

pub fn wire(app: &AppWindow) {
    let weak = app.as_weak();
    let hs = app.global::<HomeState>();
    hs.on_refresh_recent(move || {
        if let Some(a) = weak.upgrade() {
            refresh(&a);
        }
    });
    hs.on_copy_recent_id(|id| {
        crate::win::tray::copy_clipboard_text(&id);
    });
    // a dev snapshot renders one frame at once, so it waits for the rows
    if std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_some() {
        show_rows(app, load_rows());
    } else {
        refresh(app);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads this PC's real Roblox logs (prints only place ids and times).
    #[test]
    #[ignore]
    fn scans_real_logs() {
        let dir = activity::roblox_logs_dir().unwrap();
        for r in scan(&dir, 5) {
            eprintln!("place {} universe {} played {:?} at {}", r.place_id, r.universe_id, played(&r), r.joined_unix);
        }
    }

    #[test]
    fn reads_joins_newest_first_without_duplicates() {
        assert_eq!(stamp_unix("2026-11-29T20:43:53.123Z,0.1"), Some(1_795_985_033));
        assert_eq!(stamp_unix("20261129T204353Z"), Some(1_795_985_033));
        let dir = std::env::temp_dir().join(format!("muttstrap-recent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let join = |t: &str, job: &str, place: i64| {
            format!("{t},0.1,abc,6 [FLog::Output] ! Joining game '{job}' place {place} at 10.1.2.3\n")
        };
        let a = format!(
            "{}{}2026-11-29T11:30:00.000Z,0.1,abc,6 [FLog::Output] still playing\n",
            join("2026-11-29T10:00:00.000Z", "job-a", 1),
            join("2026-11-29T11:00:00.000Z", "job-b", 2)
        );
        let b = format!("{}{}", join("2026-11-29T12:00:00.000Z", "job-a", 1), join("2026-11-29T09:00:00.000Z", "job-c", 3));
        std::fs::write(dir.join("0.1_20261129T095959Z_Player_AAAAA_last.log"), a).unwrap();
        std::fs::write(dir.join("0.1_20261129T085959Z_Player_BBBBB_last.log"), b).unwrap();
        std::fs::write(dir.join("0.1_20261129T085959Z_Player_CCCCC_CrashHandler_last.log"), join("2026-11-29T13:00:00.000Z", "crash", 9)).unwrap();
        let got = scan(&dir, 5);
        let ids: Vec<&str> = got.iter().map(|r| r.job_id.as_str()).collect();
        assert_eq!(ids, vec!["job-a", "job-b", "job-c"], "newest join first, each server once, crash logs skipped");
        assert_eq!(played(&got[1]), "30 min", "job-b ran from its join to the log's last line");
        assert_eq!(scan(&dir, 1).len(), 1);
        assert_eq!(ago(1_000, 1_000 + 7_200), "2 h ago");
        assert_eq!(played(&Recent { joined_unix: 0, left_unix: 3_900, ..Default::default() }), "1 h 05 min");
        std::fs::remove_dir_all(&dir).ok();
    }
}
