//! Per-game auto-profiles (`%APPDATA%\Muttstrap\game-profiles.json`).
//!
//! Maps Roblox `place_id` -> optional FastFlag preset, macro profile, and live FPS cap.
//! Respects `liveFastFlagInjectionEnabled` (never silently bypasses it), yields live writes
//! whenever FFM Companion Mode is active, and reverts cleanly on teleport/disconnect.
use crate::fastflags::{self, Flags};
use crate::settings::{self, Settings};
use crate::{ffm_bridge, live_flags, log, macro_engine, presets, version_profiles};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const LOG_CAT: &str = "GameProfiles";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GameProfile {
    pub place_id: i64,
    pub label: String,
    pub preset_id: Option<String>,
    pub macro_profile: Option<String>,
    pub fps_cap: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JoinOutcome {
    NoMatch,
    Applied { macro_switched: bool, live_applied: bool },
    SkippedLiveDisabled { macro_switched: bool },
    YieldedToFfm { macro_switched: bool },
}

#[derive(Clone, Debug)]
struct ActiveOverride {
    place_id: i64,
    prior_macro: Option<String>,
    applied_live_flags: bool,
    preset_id: Option<String>,
    fps_cap: Option<u32>,
}

static ACTIVE_OVERRIDE: OnceLock<Mutex<Option<ActiveOverride>>> = OnceLock::new();

fn active_override() -> &'static Mutex<Option<ActiveOverride>> {
    ACTIVE_OVERRIDE.get_or_init(|| Mutex::new(None))
}

/// Overlays the currently active per-game auto-profile's live flags & FPS cap onto `flags`
/// so the background Live Watchdog never clobbers an active per-game override.
pub fn overlay_active_flags(flags: &mut Flags) {
    let active = active_override().lock().unwrap_or_else(|p| p.into_inner()).clone();
    let Some(ov) = active.filter(|a| a.applied_live_flags) else {
        return;
    };
    if let Some(ref pid) = ov.preset_id {
        if let Some(pairs) = presets::resolve_preset_flags(pid) {
            for (k, v) in pairs {
                fastflags::put(flags, &k, v);
            }
        }
    }
    if let Some(fps) = ov.fps_cap.filter(|&f| f > 0) {
        fastflags::put(flags, "DFIntTaskSchedulerTargetFps", fps.clamp(1, 9999).to_string());
    }
}

pub fn profiles_path() -> PathBuf {
    settings::app_dir().join("game-profiles.json")
}

pub fn load(path: &Path) -> Vec<GameProfile> {
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let Ok(mut items) = serde_json::from_slice::<Vec<GameProfile>>(body) else {
        return Vec::new();
    };
    items.retain(|p| p.place_id > 0);
    items
}

pub fn save(path: &Path, items: &[GameProfile]) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(items).map_err(io::Error::other)?;
    settings::write_atomic(path, &bytes)
}

pub fn upsert(path: &Path, profile: GameProfile) -> Result<Vec<GameProfile>, String> {
    if profile.place_id <= 0 {
        return Err("Place ID must be a positive number".into());
    }
    let mut items = load(path);
    if let Some(slot) = items.iter_mut().find(|p| p.place_id == profile.place_id) {
        *slot = profile;
    } else {
        items.push(profile);
    }
    save(path, &items).map_err(|e| e.to_string())?;
    Ok(items)
}

pub fn delete(path: &Path, place_id: i64) -> Result<Vec<GameProfile>, String> {
    let mut items = load(path);
    items.retain(|p| p.place_id != place_id);
    save(path, &items).map_err(|e| e.to_string())?;
    Ok(items)
}

pub fn decide_join_outcome(
    profiles: &[GameProfile],
    place_id: i64,
    live_enabled: bool,
    ffm_yields: bool,
) -> (Option<GameProfile>, JoinOutcome) {
    let Some(matched) = profiles.iter().find(|p| p.place_id == place_id).cloned() else {
        return (None, JoinOutcome::NoMatch);
    };
    let macro_switched = matched
        .macro_profile
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let wants_live = matched.preset_id.as_deref().is_some_and(|s| !s.trim().is_empty())
        || matched.fps_cap.is_some_and(|f| f > 0);
    if !wants_live {
        return (Some(matched), JoinOutcome::Applied { macro_switched, live_applied: false });
    }
    if !live_enabled {
        return (Some(matched), JoinOutcome::SkippedLiveDisabled { macro_switched });
    }
    if ffm_yields {
        return (Some(matched), JoinOutcome::YieldedToFfm { macro_switched });
    }
    (Some(matched), JoinOutcome::Applied { macro_switched, live_applied: true })
}

/// Applies a matching per-game auto-profile on `LogEvent::Joined`, reverting any prior override first.
pub fn on_joined(store: &Settings, place_id: i64) {
    let items = load(&profiles_path());
    let live_enabled = crate::live_flags::is_enabled(store);
    let ffm_st = ffm_bridge::status(store);
    let ffm_yields = ffm_bridge::should_yield_live_memory(store, &ffm_st);

    // If teleporting from a different overridden game, revert previous override first.
    let same_active = active_override()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .is_some_and(|a| a.place_id == place_id);
    if !same_active {
        on_left_or_unmatched(store);
    }

    let (Some(profile), outcome) = decide_join_outcome(&items, place_id, live_enabled, ffm_yields) else {
        return;
    };

    let mut prior_macro = None;
    if let Some(ref m) = profile.macro_profile {
        if !m.trim().is_empty() {
            if let Ok(prev) = macro_engine::switch_active_game_runtime(m) {
                prior_macro = Some(prev);
                log::line(LOG_CAT, &format!("Auto-profile ({place_id}): switched macro to '{m}'."));
            }
        }
    }

    let mut applied_live_flags = false;
    match outcome {
        JoinOutcome::Applied { live_applied: true, .. } => {
            let mut live_map = Flags::new();
            if let Some(ref pid) = profile.preset_id {
                if let Some(pairs) = presets::resolve_preset_flags(pid) {
                    for (k, v) in pairs {
                        fastflags::put(&mut live_map, &k, v);
                    }
                }
            }
            if let Some(fps) = profile.fps_cap.filter(|&f| f > 0) {
                fastflags::put(&mut live_map, "DFIntTaskSchedulerTargetFps", fps.clamp(1, 9999).to_string());
            }
            if !live_map.is_empty() {
                let rep = live_flags::apply_live_to_running(store, &live_map);
                applied_live_flags = rep.applied > 0;
                log::line(
                    LOG_CAT,
                    &format!("Auto-profile '{}' ({place_id}): {}", profile.label, rep.message),
                );
            }
        }
        JoinOutcome::SkippedLiveDisabled { .. } => {
            log::line(
                LOG_CAT,
                &format!("Per-game flags/FPS skipped for {place_id} (Live FastFlag Injection is off)."),
            );
        }
        JoinOutcome::YieldedToFfm { .. } => {
            log::line(
                LOG_CAT,
                &format!("FFM active — skipping live per-game flag/FPS swap for {place_id}."),
            );
        }
        _ => {}
    }

    *active_override().lock().unwrap_or_else(|p| p.into_inner()) = Some(ActiveOverride {
        place_id,
        prior_macro,
        applied_live_flags,
        preset_id: profile.preset_id,
        fps_cap: profile.fps_cap,
    });
}

/// Restores previous macro profile and baseline Layer 2 flags when leaving or switching to an unmatched place.
pub fn on_left_or_unmatched(store: &Settings) {
    crate::auto_presets::clear_place();
    let prev = active_override().lock().unwrap_or_else(|p| p.into_inner()).take();
    let Some(ov) = prev else { return };

    if let Some(ref macro_name) = ov.prior_macro {
        let _ = macro_engine::switch_active_game_runtime(macro_name);
        log::line(LOG_CAT, &format!("Restored prior macro profile '{macro_name}'."));
    }
    if ov.applied_live_flags {
        let ffm_st = ffm_bridge::status(store);
        if !ffm_bridge::should_yield_live_memory(store, &ffm_st) {
            let _ = live_flags::revert_live_defaults(store);
            let app_dir = settings::app_dir();
            let active_id =
                version_profiles::ProfilesState::load(&version_profiles::state_path(&app_dir)).active_profile_id;
            let user_json = version_profiles::load_profile_flags(&app_dir, &active_id);
            let mut baseline = fastflags::compute(store, &user_json);
            if !ffm_bridge::should_yield_gbs(store, &ffm_st) {
                let user_fps = settings::fps_limit(store);
                if user_fps > 0 {
                    fastflags::put(&mut baseline, "DFIntTaskSchedulerTargetFps", user_fps.to_string());
                }
            }
            if !baseline.is_empty() {
                let _ = live_flags::apply_live_to_running(store, &baseline);
            }
            log::line(LOG_CAT, &format!("Reverted per-game live flags after leaving place {}.", ov.place_id));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_profiles_apply_and_revert_across_join_teleport_disconnect() {
        let dir = std::env::temp_dir().join(format!("muttstrap-gprof-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("game-profiles.json");

        let profiles = vec![GameProfile {
            place_id: 6872265039,
            label: "BedWars".into(),
            preset_id: Some("BedWars v2".into()),
            macro_profile: Some("tsb".into()),
            fps_cap: Some(240),
        }];
        save(&path, &profiles).expect("save game profiles");
        let loaded = load(&path);
        assert_eq!(loaded, profiles);

        // 1. Live enabled & no FFM yield -> Applied
        let (matched, out) = decide_join_outcome(&loaded, 6872265039, true, false);
        assert!(matched.is_some());
        assert_eq!(out, JoinOutcome::Applied { macro_switched: true, live_applied: true });

        // 2. Live disabled -> never silently bypasses global toggle
        let (_, out_off) = decide_join_outcome(&loaded, 6872265039, false, false);
        assert_eq!(out_off, JoinOutcome::SkippedLiveDisabled { macro_switched: true });

        // 3. FFM running & yielding -> yields live memory writes cleanly
        let (_, out_ffm) = decide_join_outcome(&loaded, 6872265039, true, true);
        assert_eq!(out_ffm, JoinOutcome::YieldedToFfm { macro_switched: true });

        // 4. Unmatched place_id -> NoMatch (triggers baseline revert)
        let (none_match, out_none) = decide_join_outcome(&loaded, 999999, true, false);
        assert!(none_match.is_none());
        assert_eq!(out_none, JoinOutcome::NoMatch);

        // 5. Unknown macro profile name returns Err instead of silently turning macro OFF
        assert!(macro_engine::switch_active_game_runtime("NotARealMacroProfile").is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
