//! Persistent Roblox playtime tracker & recent server history (`%APPDATA%\Muttstrap\history.json`).
//! Fed by `src/activity.rs` (skipped while Stream Mode is active) and displayed in Console's History tab.
use crate::discord_rpc::ServerKind;
use crate::{settings, HistoryEntry};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_RECENT_SERVERS: usize = 50;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ServerVisit {
    pub place_id: i64,
    pub universe_id: i64,
    pub game_name: String,
    pub job_id: String,
    pub server_kind: String,
    pub region: String,
    pub started_unix: u64,
    pub duration_secs: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GamePlaytime {
    pub game_name: String,
    pub total_secs: u64,
    pub sessions: u32,
    pub last_played_unix: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HistoryStore {
    #[serde(default)]
    pub playtime: BTreeMap<String, GamePlaytime>,
    #[serde(default)]
    pub recent: Vec<ServerVisit>,
}

static HISTORY_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn lock() -> &'static Mutex<()> {
    HISTORY_LOCK.get_or_init(|| Mutex::new(()))
}

pub fn default_path() -> PathBuf {
    settings::app_dir().join("history.json")
}

pub fn load(path: &Path) -> HistoryStore {
    let Ok(bytes) = fs::read(path) else {
        return HistoryStore::default();
    };
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    serde_json::from_slice(body).unwrap_or_default()
}

pub fn save(path: &Path, store: &HistoryStore) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(store).map_err(|e| e.to_string())?;
    settings::write_atomic(path, &bytes).map_err(|e| e.to_string())
}

/// Formats seconds into a compact human string (`"45s"`, `"12m"`, `"2h 15m"`).
pub fn format_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h {m}m")
        }
    }
}

/// Records a completed (or newly joined) Roblox server visit in `path` and updates total playtime.
#[allow(clippy::too_many_arguments)]
pub fn record_visit_at(
    path: &Path,
    place_id: i64,
    universe_id: i64,
    game_name: &str,
    job_id: &str,
    server_kind: ServerKind,
    region: &str,
    started_unix: u64,
    duration_secs: u64,
) {
    if place_id <= 0 {
        return;
    }
    let _g = lock().lock().unwrap_or_else(|p| p.into_inner());
    let mut store = load(path);
    let display_name = if game_name.trim().is_empty() {
        format!("Place {place_id}")
    } else {
        game_name.trim().to_owned()
    };
    let kind_str = match server_kind {
        ServerKind::Public => "Public",
        ServerKind::Private => "Private",
        ServerKind::Reserved => "Reserved",
    };

    // Update or insert recent server entry (dedupe by place_id + job_id + started_unix)
    if let Some(existing) = store.recent.iter_mut().find(|v| {
        v.place_id == place_id && v.job_id == job_id && v.started_unix == started_unix
    }) {
        existing.duration_secs = existing.duration_secs.max(duration_secs);
        if !region.trim().is_empty() {
            existing.region = region.trim().to_owned();
        }
        if !game_name.trim().is_empty() {
            existing.game_name = display_name.clone();
        }
    } else {
        store.recent.insert(
            0,
            ServerVisit {
                place_id,
                universe_id,
                game_name: display_name.clone(),
                job_id: job_id.to_owned(),
                server_kind: kind_str.to_owned(),
                region: region.trim().to_owned(),
                started_unix,
                duration_secs,
            },
        );
        if store.recent.len() > MAX_RECENT_SERVERS {
            store.recent.truncate(MAX_RECENT_SERVERS);
        }
    }

    if duration_secs > 0 {
        let key = if universe_id > 0 {
            format!("u:{universe_id}")
        } else {
            format!("p:{place_id}")
        };
        let entry = store.playtime.entry(key).or_insert_with(|| GamePlaytime {
            game_name: display_name.clone(),
            total_secs: 0,
            sessions: 0,
            last_played_unix: started_unix,
        });
        entry.game_name = display_name;
        entry.total_secs = entry.total_secs.saturating_add(duration_secs);
        entry.sessions = entry.sessions.saturating_add(1);
        entry.last_played_unix = entry.last_played_unix.max(started_unix);
    }

    let _ = save(path, &store);
}

/// Convenience wrapper writing to `%APPDATA%\Muttstrap\history.json` (no-op in tests).
#[allow(clippy::too_many_arguments)]
pub fn record_visit(
    place_id: i64,
    universe_id: i64,
    game_name: &str,
    job_id: &str,
    server_kind: ServerKind,
    region: &str,
    started_unix: u64,
    duration_secs: u64,
) {
    if cfg!(test) {
        return;
    }
    record_visit_at(
        &default_path(),
        place_id,
        universe_id,
        game_name,
        job_id,
        server_kind,
        region,
        started_unix,
        duration_secs,
    );
}

/// Clears saved history cleanly.
pub fn clear() {
    let _g = lock().lock().unwrap_or_else(|p| p.into_inner());
    let _ = save(&default_path(), &HistoryStore::default());
}

/// Builds Slint `HistoryEntry` rows and total playtime caption for Console's Session History tab.
pub fn ui_snapshot() -> (Vec<HistoryEntry>, String) {
    let _g = lock().lock().unwrap_or_else(|p| p.into_inner());
    let store = load(&default_path());
    let total_secs: u64 = store.playtime.values().map(|p| p.total_secs).sum();
    let rows = store
        .recent
        .into_iter()
        .map(|v| HistoryEntry {
            place_id: v.place_id.to_string().into(),
            game_name: v.game_name.into(),
            job_id: v.job_id.into(),
            server_kind: v.server_kind.into(),
            region: v.region.into(),
            duration_text: format_duration(v.duration_secs).into(),
            last_seen: format_utc_short(v.started_unix).into(),
        })
        .collect();
    (rows, format_duration(total_secs))
}

fn format_utc_short(unix_secs: u64) -> String {
    if unix_secs == 0 {
        return "—".into();
    }
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02} {:02}:{:02}Z", rem / 3600, (rem % 3600) / 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_playtime_caps_recent_at_50_and_formats_durations() {
        let dir = std::env::temp_dir().join(format!("muttstrap-hist-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.json");

        for i in 0..55u64 {
            record_visit_at(
                &path,
                100 + i as i64,
                999,
                "Test Game",
                &format!("job-{i}"),
                ServerKind::Public,
                "Ashburn, US",
                1_700_000_000 + i * 60,
                120,
            );
        }

        let loaded = load(&path);
        assert_eq!(loaded.recent.len(), MAX_RECENT_SERVERS);
        assert_eq!(loaded.recent[0].job_id, "job-54");
        assert_eq!(loaded.playtime["u:999"].total_secs, 55 * 120);
        assert_eq!(loaded.playtime["u:999"].sessions, 55);

        assert_eq!(format_duration(45), "45s");
        assert_eq!(format_duration(125), "2m");
        assert_eq!(format_duration(3600), "1h");
        assert_eq!(format_duration(5400), "1h 30m");

        let _ = fs::remove_dir_all(&dir);
    }
}
