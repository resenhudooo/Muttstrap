//! Auto-run Flag Presets. Any of the user's own presets can be switched to Auto-run, as many as they
//! like at once. Global ones are added to the flags of every launch; game-only ones only when the game
//! being launched (place ID in the link) or joined matches. Matching uses the preset's Place IDs, or
//! the game's name for presets made for one of the catalog games (no place IDs to look up by hand).
//!
//! Order when two presets set the same flag: globals first, then game-only (game wins), each group in
//! the order shown in My Presets (a later one wins).
use crate::presets::{self, UserPreset};
use std::sync::Mutex;

/// The game Muttstrap is launching or the player joined: (place id, game name, may be empty).
static CURRENT: Mutex<Option<(i64, String)>> = Mutex::new(None);

pub const SCOPE_GLOBAL: &str = "global";
pub const SCOPE_CUSTOM: &str = "custom";

/// Lowercase letters and digits only, so "[UPD] Blox Fruits 🍈" contains "bloxfruits".
pub fn squash(s: &str) -> String {
    s.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect()
}

/// "All Game" presets apply everywhere, like Global.
pub fn is_global(p: &UserPreset) -> bool {
    let s = p.scope.trim();
    s.is_empty() || s.eq_ignore_ascii_case(SCOPE_GLOBAL) || s.eq_ignore_ascii_case("allgame")
}

/// Place IDs typed by the user: any digits separated by commas, spaces or semicolons.
pub fn parse_place_ids(raw: &str) -> Vec<i64> {
    raw.split(|c: char| !c.is_ascii_digit()).filter_map(|t| t.parse::<i64>().ok()).filter(|&id| id > 0).collect()
}

/// Catalog game name for a scope tag ("jailbreak" -> "JailBreak"), None for global/custom/unknown.
pub fn catalog_name(tag: &str) -> Option<String> {
    presets::games().into_iter().find(|g| g.tag.eq_ignore_ascii_case(tag)).map(|g| g.name)
}

/// Does game-only preset `p` belong to this place?
pub fn matches_place(p: &UserPreset, place_id: i64, game_name: &str, catalog: &[(String, String)]) -> bool {
    if is_global(p) {
        return false;
    }
    if place_id > 0 && parse_place_ids(&p.place_ids).contains(&place_id) {
        return true;
    }
    let wanted = catalog.iter().find(|(tag, _)| tag.eq_ignore_ascii_case(p.scope.trim())).map(|(_, name)| squash(name));
    let have = squash(game_name);
    matches!(wanted, Some(w) if !w.is_empty() && !have.is_empty() && have.contains(&w))
}

/// Flags from the Auto-run presets in `list` for `place` (None = a plain launch: globals only).
pub fn flags_for(list: &[UserPreset], place: Option<(i64, &str)>, catalog: &[(String, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut add = |p: &UserPreset| {
        for (k, v) in p.active_flags() {
            crate::flag_editor::upsert(&mut out, &k, &v);
        }
    };
    list.iter().filter(|p| p.auto_run && is_global(p)).for_each(&mut add);
    if let Some((id, name)) = place {
        list.iter().filter(|p| p.auto_run && matches_place(p, id, name, catalog)).for_each(&mut add);
    }
    out
}

fn catalog_pairs() -> Vec<(String, String)> {
    presets::games().into_iter().map(|g| (g.tag, g.name)).collect()
}

/// Flags every Auto-run preset adds right now (globals + the current game's). Cheap: one small file read.
pub fn active_flags() -> Vec<(String, String)> {
    let list = presets::load_user_presets(&presets::user_presets_path());
    if !list.iter().any(|p| p.auto_run) {
        return Vec::new();
    }
    let current = CURRENT.lock().unwrap_or_else(|p| p.into_inner()).clone();
    flags_for(&list, current.as_ref().map(|(id, n)| (*id, n.as_str())), &catalog_pairs())
}

/// `placeId=123` (plain or URL-encoded `placeId%3D123`) anywhere in the launch args. The link itself
/// carries a login ticket, so only the digits are kept and nothing is logged.
pub fn place_id_from_args(args: &[String]) -> Option<i64> {
    for a in args {
        let lower = a.to_ascii_lowercase();
        for key in ["placeid=", "placeid%3d"] {
            if let Some(pos) = lower.find(key) {
                let digits: String = lower[pos + key.len()..].chars().take_while(char::is_ascii_digit).collect();
                if let Ok(id) = digits.parse::<i64>() {
                    if id > 0 {
                        return Some(id);
                    }
                }
            }
        }
    }
    None
}

/// Called at the start of every launch, before flags are written. Looks the game name up only when a
/// game-only Auto-run preset needs it (presets with matching Place IDs need no network).
pub fn on_launch(args: &[String]) {
    let Some(place_id) = place_id_from_args(args) else {
        *CURRENT.lock().unwrap_or_else(|p| p.into_inner()) = None;
        return;
    };
    let list = presets::load_user_presets(&presets::user_presets_path());
    let needs_name = list
        .iter()
        .any(|p| p.auto_run && !is_global(p) && !parse_place_ids(&p.place_ids).contains(&place_id));
    let name = if needs_name { crate::activity::universe_name(place_id) } else { String::new() };
    *CURRENT.lock().unwrap_or_else(|p| p.into_inner()) = Some((place_id, name));
}

/// Left the game / Roblox closed: game-only presets stop applying to later writes.
pub fn clear_place() {
    *CURRENT.lock().unwrap_or_else(|p| p.into_inner()) = None;
}

/// Joined a server (Roblox log): remember the game so the next flag write includes its presets.
pub fn on_joined(place_id: i64, game_name: &str) {
    if place_id > 0 {
        *CURRENT.lock().unwrap_or_else(|p| p.into_inner()) = Some((place_id, game_name.to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preset(name: &str, scope: &str, ids: &str, auto: bool, flags: &[(&str, &str)]) -> UserPreset {
        UserPreset {
            id: name.to_lowercase(),
            name: name.into(),
            scope: scope.into(),
            place_ids: ids.into(),
            auto_run: auto,
            flags: flags.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn globals_always_game_only_when_matching_and_game_wins() {
        let catalog = vec![("jailbreak".to_string(), "JailBreak".to_string())];
        let mut off = preset("Off", "global", "", false, &[("FFlagA", "True")]);
        off.disabled = vec![];
        let list = vec![
            preset("G", "global", "", true, &[("FFlagShared", "False"), ("DFIntOne", "1")]),
            preset("JB", "jailbreak", "", true, &[("FFlagShared", "True")]),
            preset("Custom", "custom", "111, 222", true, &[("DFIntTwo", "2")]),
            off,
        ];
        assert_eq!(flags_for(&list, None, &catalog), vec![("FFlagShared".into(), "False".into()), ("DFIntOne".into(), "1".into())]);
        let jb = flags_for(&list, Some((606849621, "[🚓] Jailbreak")), &catalog);
        assert!(jb.contains(&("FFlagShared".into(), "True".into())), "game preset must win over global");
        assert!(!jb.iter().any(|(k, _)| k == "DFIntTwo"));
        let custom = flags_for(&list, Some((222, "")), &catalog);
        assert!(custom.contains(&("DFIntTwo".into(), "2".into())));
        assert!(!custom.iter().any(|(k, _)| k == "FFlagA"), "presets without Auto-run never apply");
    }

    #[test]
    fn disabled_flags_are_skipped_and_place_ids_parse_from_links() {
        let mut p = preset("G", "global", "", true, &[("FFlagA", "True"), ("FFlagB", "True")]);
        p.disabled = vec!["fflagb".into()];
        assert_eq!(flags_for(&[p], None, &[]), vec![("FFlagA".into(), "True".into())]);
        assert_eq!(parse_place_ids(" 12, 34;x 0 56"), vec![12, 34, 56]);
        assert_eq!(place_id_from_args(&["roblox://experiences/start?placeId=1818".into()]), Some(1818));
        assert_eq!(
            place_id_from_args(&["roblox-player:1+placelauncherurl:https%3A%2F%2Fx%2FPlaceLauncher.ashx%3Frequest%3DRequestGame%26placeId%3D920587237%26isPlay".into()]),
            Some(920587237)
        );
        assert_eq!(place_id_from_args(&[]), None);
        assert_eq!(squash("[UPD] Blox Fruits!"), "updbloxfruits");
    }
}
