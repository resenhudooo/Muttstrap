//! Game FastFlag presets: 56 free (`access == 2`) sanitized presets across 19 games.
//! Zero paid/desync presets and zero sender-rate or FPS flags.
use crate::flag_editor;
use crate::log;
use crate::settings::Settings;
use crate::{ActiveChip, AppWindow, GameProfileRow, MyPresetRow, PresetFlagsPrefs, PresetGameRow, PresetVariantRow};
use serde_json::Value;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

const LOG_CAT: &str = "Presets";
const CATALOG_TSV: &str = include_str!("../assets/presets/preset_catalog.tsv");

/// Network sender-rate and FPS flags stripped from every preset (case-insensitive).
const STRIPPED_FLAGS: [&str; 14] = [
    "DFIntDataSenderRate",
    "DataSenderRate",
    "DFIntS2PhysicsSenderRate",
    "S2PhysicsSenderRate",
    "DFIntC2PhysicsSenderRate",
    "C2PhysicsSenderRate",
    "NetworkSendRate",
    "DFIntNetworkSendRate",
    "TaskSchedulerTargetFps",
    "DFIntTaskSchedulerTargetFps",
    "TaskSchedulerLimitTargetFpsTo2402",
    "FFlagTaskSchedulerLimitTargetFpsTo2402",
    "FFlagGameBasicSettingsFramerateCap",
    "FFlagGameBasicSettingsFramerateCap5",
];

const BUNDLED_PRESETS: [(&str, &str); 56] = [
    ("All Game Lite", include_str!("../assets/presets/public/All_Game_Lite.json")),
    ("All Game Balanced", include_str!("../assets/presets/public/All_Game_Balanced.json")),
    ("All Game Performance", include_str!("../assets/presets/public/All_Game_Performance.json")),
    ("BedWars v2", include_str!("../assets/presets/public/BedWars_v2.json")),
    ("TPS Street Soccer Lite", include_str!("../assets/presets/public/TPS_Street_Soccer_Lite.json")),
    ("TPS Street Soccer Balanced", include_str!("../assets/presets/public/TPS_Street_Soccer_Balanced.json")),
    ("TPS Street Soccer Performance", include_str!("../assets/presets/public/TPS_Street_Soccer_Performance.json")),
    ("Sailor Piece Lite", include_str!("../assets/presets/public/Sailor_Piece_Lite.json")),
    ("Sailor Piece Balanced", include_str!("../assets/presets/public/Sailor_Piece_Balanced.json")),
    ("Sailor Piece Performance", include_str!("../assets/presets/public/Sailor_Piece_Performance.json")),
    ("AttackOnTitan v2", include_str!("../assets/presets/public/AttackOnTitan_v2.json")),
    ("AttackOnTitan v3", include_str!("../assets/presets/public/AttackOnTitan_v3.json")),
    ("Massacre v2", include_str!("../assets/presets/public/Massacre_v2.json")),
    ("Massacre Lite", include_str!("../assets/presets/public/Massacre_Lite.json")),
    ("Massacre Balanced", include_str!("../assets/presets/public/Massacre_Balanced.json")),
    ("Massacre Performance", include_str!("../assets/presets/public/Massacre_Performance.json")),
    ("DieOfDeath v2", include_str!("../assets/presets/public/DieOfDeath_v2.json")),
    ("Die of Death Lite", include_str!("../assets/presets/public/Die_of_Death_Lite.json")),
    ("Die of Death Balanced", include_str!("../assets/presets/public/Die_of_Death_Balanced.json")),
    ("Die of Death Performance", include_str!("../assets/presets/public/Die_of_Death_Performance.json")),
    ("Timebomb Duels Lite", include_str!("../assets/presets/public/Timebomb_Duels_Lite.json")),
    ("Timebomb Duels Balanced", include_str!("../assets/presets/public/Timebomb_Duels_Balanced.json")),
    ("Timebomb Duels Performance", include_str!("../assets/presets/public/Timebomb_Duels_Performance.json")),
    ("Murder Mystery 2 Lite", include_str!("../assets/presets/public/Murder_Mystery_2_Lite.json")),
    ("Murder Mystery 2 Balanced", include_str!("../assets/presets/public/Murder_Mystery_2_Balanced.json")),
    ("Murder Mystery 2 Performance", include_str!("../assets/presets/public/Murder_Mystery_2_Performance.json")),
    ("JailBreak Lite", include_str!("../assets/presets/public/JailBreak_Lite.json")),
    ("JailBreak Balanced", include_str!("../assets/presets/public/JailBreak_Balanced.json")),
    ("JailBreak Performance", include_str!("../assets/presets/public/JailBreak_Performance.json")),
    ("Forsaken Lite", include_str!("../assets/presets/public/Forsaken_Lite.json")),
    ("Forsaken Balanced", include_str!("../assets/presets/public/Forsaken_Balanced.json")),
    ("Forsaken Performance", include_str!("../assets/presets/public/Forsaken_Performance.json")),
    ("Evade Lite", include_str!("../assets/presets/public/Evade_Lite.json")),
    ("Evade Balanced", include_str!("../assets/presets/public/Evade_Balanced.json")),
    ("Evade Performance", include_str!("../assets/presets/public/Evade_Performance.json")),
    ("Basketball Legends Lite", include_str!("../assets/presets/public/Basketball_Legends_Lite.json")),
    ("Basketball Legends Balanced", include_str!("../assets/presets/public/Basketball_Legends_Balanced.json")),
    ("Basketball Legends Performance", include_str!("../assets/presets/public/Basketball_Legends_Performance.json")),
    ("Pure Soccer Lite", include_str!("../assets/presets/public/Pure_Soccer_Lite.json")),
    ("Pure Soccer Balanced", include_str!("../assets/presets/public/Pure_Soccer_Balanced.json")),
    ("Pure Soccer Performance", include_str!("../assets/presets/public/Pure_Soccer_Performance.json")),
    ("Hypershot Lite", include_str!("../assets/presets/public/Hypershot_Lite.json")),
    ("Hypershot Balanced", include_str!("../assets/presets/public/Hypershot_Balanced.json")),
    ("Hypershot Performance", include_str!("../assets/presets/public/Hypershot_Performance.json")),
    ("NFL Universe FootBall Lite", include_str!("../assets/presets/public/NFL_Universe_FootBall_Lite.json")),
    ("NFL Universe FootBall Balanced", include_str!("../assets/presets/public/NFL_Universe_FootBall_Balanced.json")),
    ("NFL Universe FootBall Performance", include_str!("../assets/presets/public/NFL_Universe_FootBall_Performance.json")),
    ("Football Fusion 2 Lite", include_str!("../assets/presets/public/Football_Fusion_2_Lite.json")),
    ("Football Fusion 2 Balanced", include_str!("../assets/presets/public/Football_Fusion_2_Balanced.json")),
    ("Football Fusion 2 Performance", include_str!("../assets/presets/public/Football_Fusion_2_Performance.json")),
    ("Da Hood Lite", include_str!("../assets/presets/public/Da_Hood_Lite.json")),
    ("Da Hood Balanced", include_str!("../assets/presets/public/Da_Hood_Balanced.json")),
    ("Da Hood Performance", include_str!("../assets/presets/public/Da_Hood_Performance.json")),
    ("Flee the Facility Lite", include_str!("../assets/presets/public/Flee_the_Facility_Lite.json")),
    ("Flee the Facility Balanced", include_str!("../assets/presets/public/Flee_the_Facility_Balanced.json")),
    ("Flee the Facility Performance", include_str!("../assets/presets/public/Flee_the_Facility_Performance.json")),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogEntry {
    pub game_tag: String,
    pub game_name: String,
    pub preset_id: String,
    pub label: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UserPreset {
    pub id: String,
    pub name: String,
    pub color: String,
    pub source: String,
    pub created_at: u64,
    pub flags: Vec<(String, String)>,
    /// "global" (every game), a catalog game tag such as "jailbreak", or "custom" (Place IDs only)
    pub scope: String,
    /// optional Place IDs this preset is for, comma separated
    pub place_ids: String,
    /// apply automatically on every launch / join that matches `scope`
    pub auto_run: bool,
    /// flag names switched off in the editor (kept in the preset, not applied)
    pub disabled: Vec<String>,
}

impl UserPreset {
    /// The flags that are switched on.
    pub fn active_flags(&self) -> Vec<(String, String)> {
        self.flags
            .iter()
            .filter(|(n, _)| !self.disabled.iter().any(|d| d.eq_ignore_ascii_case(n)))
            .cloned()
            .collect()
    }
}

pub fn user_presets_path() -> std::path::PathBuf {
    crate::settings::app_dir().join("user-presets.json")
}

fn sanitize_flag_pairs(raw: &[(String, String)]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (k, v) in raw {
        let name = crate::fastflags::normalize_flag_name(k);
        if name.is_empty() || flag_editor::validate_name(&name).is_err() || is_stripped_flag(&name) {
            continue;
        }
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        flag_editor::upsert(&mut out, &name, val);
    }
    out
}

pub fn load_user_presets(path: &std::path::Path) -> Vec<UserPreset> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let Ok(mut list) = serde_json::from_slice::<Vec<UserPreset>>(body) else {
        return Vec::new();
    };
    for p in &mut list {
        p.flags = sanitize_flag_pairs(&p.flags);
    }
    // empty presets are allowed: a freshly created one is filled in the editor
    list.retain(|p| !p.id.trim().is_empty() && !p.name.trim().is_empty());
    list
}

fn write_user_presets(path: &std::path::Path, list: &[UserPreset]) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(list).map_err(|e| e.to_string())?;
    crate::settings::write_atomic(path, &bytes).map_err(|e| e.to_string())
}

pub fn save_user_preset(path: &std::path::Path, mut preset: UserPreset) -> Result<Vec<UserPreset>, String> {
    preset.name = preset.name.trim().to_owned();
    if preset.name.is_empty() {
        return Err("Preset name cannot be empty".into());
    }
    preset.flags = sanitize_flag_pairs(&preset.flags);
    let names = preset.flags.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
    preset.disabled.retain(|d| names.iter().any(|n| n.eq_ignore_ascii_case(d)));
    if preset.id.trim().is_empty() {
        let slug: String = preset
            .name
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        preset.id = format!("user-{}", slug.trim_matches('-'));
    }
    if preset.color.trim().is_empty() {
        preset.color = "#00d4aa".into();
    }
    let mut list = load_user_presets(path);
    if let Some(slot) = list.iter_mut().find(|p| p.id.eq_ignore_ascii_case(&preset.id)) {
        *slot = preset;
    } else {
        list.push(preset);
    }
    write_user_presets(path, &list)?;
    Ok(list)
}

pub fn delete_user_preset(path: &std::path::Path, id: &str) -> Result<Vec<UserPreset>, String> {
    let mut list = load_user_presets(path);
    let before = list.len();
    list.retain(|p| !p.id.eq_ignore_ascii_case(id));
    if list.len() != before {
        write_user_presets(path, &list)?;
    }
    Ok(list)
}

/// Resolves flags for `preset_id` across user presets (`user_path`), 56 bundled presets, and live FFM presets.
pub fn resolve_preset_flags_with(preset_id: &str, user_path: &std::path::Path) -> Option<Vec<(String, String)>> {
    if let Some(found) = load_user_presets(user_path)
        .into_iter()
        .find(|p| p.id.eq_ignore_ascii_case(preset_id) || p.name.eq_ignore_ascii_case(preset_id))
    {
        return Some(found.active_flags());
    }
    if let Some(raw) = raw_preset_json(preset_id) {
        if let Ok(flags) = sanitize_preset(raw) {
            return Some(flags);
        }
    }
    crate::ffm_bridge::load_live_presets()
        .into_iter()
        .find(|p| p.id.eq_ignore_ascii_case(preset_id) || p.name.eq_ignore_ascii_case(preset_id))
        .map(|p| sanitize_flag_pairs(&p.flags))
        .filter(|v| !v.is_empty())
}

#[allow(dead_code)]
pub fn resolve_preset_flags(preset_id: &str) -> Option<Vec<(String, String)>> {
    resolve_preset_flags_with(preset_id, &user_presets_path())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameGroup {
    pub tag: String,
    pub name: String,
    pub presets: Vec<CatalogEntry>,
}

pub fn is_stripped_flag(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    STRIPPED_FLAGS.iter().any(|s| s.eq_ignore_ascii_case(name)) || lower.contains("senderrate") || lower.contains("sendrate")
}

/// Validates and sanitizes a preset JSON object:
/// - Rejects non-object JSON
/// - Validates flag names against `^[a-zA-Z_][a-zA-Z0-9_]*$`
/// - Strips sender-rate flags and all 6 FPS flags
pub fn sanitize_preset(raw_json: &str) -> Result<Vec<(String, String)>, String> {
    let text = raw_json.trim().trim_start_matches('\u{feff}');
    let Value::Object(map) = serde_json::from_str::<Value>(text).map_err(|_| "Preset is not a valid flag list".to_string())? else {
        return Err("Preset is not a valid flag list".into());
    };
    let mut out: Vec<(String, String)> = Vec::new();
    for (k, v) in map {
        let name = k.trim();
        if flag_editor::validate_name(name).is_err() || is_stripped_flag(name) {
            continue;
        }
        let val = match v {
            Value::String(s) => s,
            Value::Number(n) => n.to_string(),
            Value::Bool(true) => "True".into(),
            Value::Bool(false) => "False".into(),
            _ => continue,
        };
        if val.trim().is_empty() {
            continue;
        }
        flag_editor::upsert(&mut out, name, &val);
    }
    if out.is_empty() {
        return Err("Preset is not a valid flag list".into());
    }
    Ok(out)
}

pub fn parse_catalog(tsv: &str) -> Vec<CatalogEntry> {
    let mut out = Vec::new();
    for (idx, line) in tsv.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || (idx == 0 && line.starts_with("game_tag\t")) {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 5 {
            continue;
        }
        if cols[4].trim() != "2" {
            continue;
        }
        out.push(CatalogEntry {
            game_tag: cols[0].trim().to_owned(),
            game_name: cols[1].trim().to_owned(),
            preset_id: cols[2].trim().to_owned(),
            label: cols[3].trim().to_owned(),
        });
    }
    out
}

pub fn catalog_entries() -> Vec<CatalogEntry> {
    parse_catalog(CATALOG_TSV)
}

pub fn games() -> Vec<GameGroup> {
    let mut groups: Vec<GameGroup> = Vec::new();
    for entry in catalog_entries() {
        if let Some(g) = groups.iter_mut().find(|g| g.tag == entry.game_tag) {
            g.presets.push(entry);
        } else {
            groups.push(GameGroup {
                tag: entry.game_tag.clone(),
                name: entry.game_name.clone(),
                presets: vec![entry],
            });
        }
    }
    groups
}

pub fn raw_preset_json(preset_id: &str) -> Option<&'static str> {
    BUNDLED_PRESETS
        .iter()
        .find(|(id, _)| id.eq_ignore_ascii_case(preset_id))
        .map(|(_, json)| *json)
}

pub fn filter_games<'a>(all: &'a [GameGroup], query: &str) -> Vec<&'a GameGroup> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return all.iter().collect();
    }
    all.iter()
        .filter(|g| g.name.to_ascii_lowercase().contains(&q) || g.tag.to_ascii_lowercase().contains(&q))
        .collect()
}

pub fn all_bundled_count() -> usize {
    let unique: HashSet<&str> = BUNDLED_PRESETS.iter().map(|(id, _)| *id).collect();
    unique.len()
}

fn show_games(app: &AppWindow, query: &str) {
    let all = games();
    let rows: Vec<PresetGameRow> = filter_games(&all, query)
        .into_iter()
        .map(|g| PresetGameRow {
            tag: g.tag.as_str().into(),
            name: g.name.as_str().into(),
            versions: g.presets.len() as i32,
        })
        .collect();
    app.global::<PresetFlagsPrefs>().set_games(ModelRc::from(Rc::new(VecModel::from(rows))));
}

fn show_variants(app: &AppWindow, tag: &str) {
    let all = games();
    let Some(group) = all.into_iter().find(|g| g.tag == tag) else {
        return;
    };
    let variants: Vec<PresetVariantRow> = group
        .presets
        .iter()
        .map(|p| {
            let flag_count = raw_preset_json(&p.preset_id)
                .and_then(|json| sanitize_preset(json).ok())
                .map_or(0, |f| f.len() as i32);
            PresetVariantRow {
                preset_id: p.preset_id.as_str().into(),
                label: p.label.as_str().into(),
                flag_count,
            }
        })
        .collect();
    let p = app.global::<PresetFlagsPrefs>();
    p.set_selected_tag(group.tag.into());
    p.set_selected_name(group.name.into());
    p.set_variants(ModelRc::from(Rc::new(VecModel::from(variants))));
}

fn my_row(u: &UserPreset) -> MyPresetRow {
    MyPresetRow {
        id: u.id.as_str().into(),
        name: u.name.as_str().into(),
        color: crate::splash::slint_color(&u.color, "#00d4aa"),
        scope_label: crate::preset_editor::scope_label(&u.scope).into(),
        is_global: crate::auto_presets::is_global(u),
        flag_count: u.flags.len() as i32,
        on_count: u.active_flags().len() as i32,
        auto_run: u.auto_run,
    }
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(v)))
}

/// Refills My Presets, the open game's presets and the Auto-run strip from user-presets.json.
pub fn refresh_my_presets(app: &AppWindow) {
    let p = app.global::<PresetFlagsPrefs>();
    let list = load_user_presets(&user_presets_path());
    let tag = p.get_selected_tag().to_string();
    let (global, games): (Vec<&UserPreset>, Vec<&UserPreset>) = list.iter().partition(|u| crate::auto_presets::is_global(u));
    p.set_my_auto(model(list.iter().filter(|u| u.auto_run).map(my_row).collect()));
    p.set_my_global(model(global.iter().map(|u| my_row(u)).collect()));
    p.set_my_games(model(games.iter().map(|u| my_row(u)).collect()));
    p.set_my_game(model(
        list.iter()
            .filter(|u| !tag.is_empty() && (u.scope.eq_ignore_ascii_case(&tag) || (tag == "allgame" && crate::auto_presets::is_global(u))))
            .map(my_row)
            .collect(),
    ));
    let chip = |u: &&UserPreset| ActiveChip {
        id: u.id.as_str().into(),
        name: u.name.as_str().into(),
        color: crate::splash::slint_color(&u.color, "#00d4aa"),
        place: crate::preset_editor::scope_label(&u.scope).into(),
    };
    p.set_active_global(model(global.iter().filter(|u| u.auto_run).map(chip).collect()));
    p.set_active_game(model(games.iter().filter(|u| u.auto_run).map(chip).collect()));
    p.set_user_presets(model(
        list.iter()
            .map(|u| PresetVariantRow { preset_id: u.id.as_str().into(), label: u.name.as_str().into(), flag_count: u.flags.len() as i32 })
            .collect(),
    ));
}

pub fn refresh_user_and_ffm_presets(app: &AppWindow, store: &Settings) {
    let p = app.global::<PresetFlagsPrefs>();
    refresh_my_presets(app);

    let ffm_rows: Vec<PresetVariantRow> = if !cfg!(test)
        && store.switch(crate::settings::FFM_COMPANION)
        && store.switch(crate::settings::FFM_SYNC_PRESETS)
    {
        crate::ffm_bridge::load_live_presets()
            .into_iter()
            .map(|fp| PresetVariantRow {
                preset_id: fp.id.into(),
                label: fp.name.into(),
                flag_count: fp.flags.len() as i32,
            })
            .collect()
    } else {
        Vec::new()
    };
    p.set_ffm_presets(ModelRc::from(Rc::new(VecModel::from(ffm_rows))));

    let gp_rows: Vec<GameProfileRow> = crate::game_profiles::load(&crate::game_profiles::profiles_path())
        .into_iter()
        .map(|g| GameProfileRow {
            place_id: g.place_id.to_string().into(),
            label: g.label.into(),
            preset_id: g.preset_id.unwrap_or_default().into(),
            macro_profile: g.macro_profile.unwrap_or_default().into(),
            fps_cap: g.fps_cap.map(|v| v.to_string()).unwrap_or_default().into(),
        })
        .collect();
    p.set_game_profiles(ModelRc::from(Rc::new(VecModel::from(gp_rows))));
}

pub fn wire(app: &AppWindow, store: &Arc<Settings>) {
    let p = app.global::<PresetFlagsPrefs>();
    p.set_last_applied(store.get_str("lastGamePresetTag", "").into());
    p.set_status("".into());
    show_games(app, "");
    refresh_user_and_ffm_presets(app, store);

    let weak = app.as_weak();
    p.on_query_changed(move || {
        if let Some(app) = weak.upgrade() {
            let q = app.global::<PresetFlagsPrefs>().get_query().to_string();
            show_games(&app, &q);
        }
    });

    let weak = app.as_weak();
    p.on_open_game(move |tag| {
        if let Some(app) = weak.upgrade() {
            let p = app.global::<PresetFlagsPrefs>();
            p.set_status("".into());
            p.set_status_error(false);
            show_variants(&app, &tag);
            refresh_my_presets(&app);
        }
    });

    let weak = app.as_weak();
    p.on_back_to_games(move || {
        if let Some(app) = weak.upgrade() {
            let p = app.global::<PresetFlagsPrefs>();
            p.set_selected_tag("".into());
            p.set_selected_name("".into());
        }
    });

    let weak = app.as_weak();
    let store_c = store.clone();
    p.on_apply_preset(move |preset_id| {
        let Some(app) = weak.upgrade() else { return };
        let p = app.global::<PresetFlagsPrefs>();
        match resolve_preset_flags(&preset_id) {
            Some(flags) => {
                let count = flags.len();
                flag_editor::apply_preset_flags(&app, &store_c, &flags);
                store_c.set("lastGamePresetTag", Value::from(preset_id.as_str()));
                p.set_last_applied(preset_id.clone());
                p.set_status(format!("Loaded {count} flags from {preset_id} into Flag Editor.").into());
                p.set_status_error(false);
                log::line(LOG_CAT, &format!("Loaded {count} flags from preset '{preset_id}'"));
            }
            None => {
                p.set_status("Preset is not a valid flag list".into());
                p.set_status_error(true);
            }
        }
    });

    let weak = app.as_weak();
    let store_d = store.clone();
    p.on_delete_user_preset(move |preset_id| {
        let Some(app) = weak.upgrade() else { return };
        let p = app.global::<PresetFlagsPrefs>();
        match delete_user_preset(&user_presets_path(), &preset_id) {
            Ok(_) => {
                refresh_user_and_ffm_presets(&app, &store_d);
                p.set_status(format!("Deleted user preset '{preset_id}'.").into());
                p.set_status_error(false);
            }
            Err(e) => {
                p.set_status(e.into());
                p.set_status_error(true);
            }
        }
    });

    let weak = app.as_weak();
    let store_i = store.clone();
    p.on_import_ffm_preset(move |ffm_id| {
        let Some(app) = weak.upgrade() else { return };
        let p = app.global::<PresetFlagsPrefs>();
        let Some(fp) = crate::ffm_bridge::load_live_presets()
            .into_iter()
            .find(|x| x.id.eq_ignore_ascii_case(&ffm_id))
        else {
            p.set_status("FFM preset not found.".into());
            p.set_status_error(true);
            return;
        };
        let copy = UserPreset {
            id: format!("ffm-{}", fp.id),
            name: fp.name.clone(),
            color: fp.color,
            source: "ffm_import".into(),
            created_at: fp.added_at,
            flags: fp.flags,
            ..Default::default()
        };
        match save_user_preset(&user_presets_path(), copy) {
            Ok(_) => {
                refresh_user_and_ffm_presets(&app, &store_i);
                p.set_status(format!("Imported copy of FFM preset '{}' into My Presets.", fp.name).into());
                p.set_status_error(false);
            }
            Err(e) => {
                p.set_status(e.into());
                p.set_status_error(true);
            }
        }
    });

    let weak = app.as_weak();
    let store_gp = store.clone();
    p.on_add_game_profile(move || {
        let Some(app) = weak.upgrade() else { return };
        let p = app.global::<PresetFlagsPrefs>();
        let Ok(place_id) = p.get_gp_place_id().trim().parse::<i64>() else {
            p.set_status("Enter a numeric Place ID.".into());
            p.set_status_error(true);
            return;
        };
        let label = {
            let l = p.get_gp_label().trim().to_owned();
            if l.is_empty() { format!("Place {place_id}") } else { l }
        };
        let preset_id = {
            let s = p.get_gp_preset_id().trim().to_owned();
            (!s.is_empty()).then_some(s)
        };
        let macro_profile = {
            let s = p.get_gp_macro().trim().to_owned();
            (!s.is_empty()).then_some(s)
        };
        let fps_cap = p.get_gp_fps().trim().parse::<u32>().ok().filter(|&v| v > 0);
        let profile = crate::game_profiles::GameProfile {
            place_id,
            label,
            preset_id,
            macro_profile,
            fps_cap,
        };
        match crate::game_profiles::upsert(&crate::game_profiles::profiles_path(), profile) {
            Ok(_) => {
                p.set_gp_place_id("".into());
                p.set_gp_label("".into());
                p.set_gp_preset_id("".into());
                p.set_gp_macro("".into());
                p.set_gp_fps("".into());
                refresh_user_and_ffm_presets(&app, &store_gp);
                p.set_status(format!("Saved auto-profile for Place {place_id}.").into());
                p.set_status_error(false);
            }
            Err(e) => {
                p.set_status(e.into());
                p.set_status_error(true);
            }
        }
    });

    let weak = app.as_weak();
    let store_gpd = store.clone();
    p.on_delete_game_profile(move |place_str| {
        let Some(app) = weak.upgrade() else { return };
        let p = app.global::<PresetFlagsPrefs>();
        if let Ok(place_id) = place_str.trim().parse::<i64>() {
            match crate::game_profiles::delete(&crate::game_profiles::profiles_path(), place_id) {
                Ok(_) => {
                    refresh_user_and_ffm_presets(&app, &store_gpd);
                    p.set_status(format!("Deleted auto-profile for Place {place_id}.").into());
                    p.set_status_error(false);
                }
                Err(e) => {
                    p.set_status(e.into());
                    p.set_status_error(true);
                }
            }
        }
    });

    let weak = app.as_weak();
    p.on_open_in_editor(move || {
        if let Some(app) = weak.upgrade() {
            app.set_current_page(15);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_56_free_presets_parse_and_strip_sender_rates_and_fps() {
        let entries = catalog_entries();
        assert_eq!(entries.len(), 56, "must bundle all 56 free access==2 presets");
        assert_eq!(all_bundled_count(), 56);
        assert_eq!(games().len(), 19);

        for entry in &entries {
            let raw = raw_preset_json(&entry.preset_id).unwrap_or_else(|| panic!("missing {}", entry.preset_id));
            let flags = sanitize_preset(raw).unwrap_or_else(|e| panic!("{}: {e}", entry.preset_id));
            assert!(!flags.is_empty(), "{} empty", entry.preset_id);
            for (name, _) in &flags {
                let lower = name.to_ascii_lowercase();
                assert!(!lower.contains("senderrate"), "sender rate leaked in {}: {name}", entry.preset_id);
                assert!(!lower.contains("sendrate"), "send rate leaked in {}: {name}", entry.preset_id);
                assert!(flag_editor::validate_name(name).is_ok(), "invalid flag name in {}: {name}", entry.preset_id);
            }
        }
    }

    #[test]
    fn sanitize_preset_strips_sender_rates_fps_and_bad_names() {
        let dirty = r#"{
            "DFIntDataSenderRate": "36420",
            "DataSenderRate": "100",
            "DFIntS2PhysicsSenderRate": "250",
            "S2PhysicsSenderRate": "60",
            "DFIntC2PhysicsSenderRate": "120",
            "C2PhysicsSenderRate": "120",
            "NetworkSendRate": "300",
            "DFIntTaskSchedulerTargetFps": "9999",
            "FFlagGameBasicSettingsFramerateCap5": "False",
            "2BadFlagName": "True",
            "FFlag Space": "True",
            "FFlagDebugDisplayFPS": true,
            "DFIntTextureQualityOverride": 1
        }"#;
        let clean = sanitize_preset(dirty).unwrap();
        assert_eq!(clean, vec![("FFlagDebugDisplayFPS".into(), "True".into()), ("DFIntTextureQualityOverride".into(), "1".into())]);
        assert!(sanitize_preset("[1,2,3]").is_err());
        assert!(sanitize_preset("{\"DFIntS2PhysicsSenderRate\":\"250\"}").is_err());
    }

    #[test]
    fn catalog_excludes_paid_and_desync_entries() {
        let tsv = "game_tag\tgame_name\tpreset_id\tlabel\taccess\n\
                   allgame\tAll Game\tAll Game Lite\tLite\t2\n\
                   allgame\tAll Game\tms allgame best desync\tBest desync\t0\n";
        let got = parse_catalog(tsv);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].preset_id, "All Game Lite");
    }

    #[test]
    fn user_presets_crud_and_ffm_copy_import_sanitizes_flags() {
        let dir = std::env::temp_dir().join(format!("muttstrap-upresets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("user-presets.json");

        let p = UserPreset {
            id: "my-custom".into(),
            name: "My Custom".into(),
            color: "#00d4aa".into(),
            source: "ffm_import".into(),
            created_at: 1700000000,
            flags: vec![
                ("FFlagDebugSkyGray".into(), "True".into()),
                ("DFIntDataSenderRate".into(), "100".into()),
                ("DFIntTaskSchedulerTargetFps".into(), "999".into()),
            ],
            ..Default::default()
        };
        let saved = save_user_preset(&path, p).expect("save_user_preset should succeed");
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].flags, vec![("FFlagDebugSkyGray".into(), "True".into())]);
        assert_eq!(load_user_presets(&path).len(), 1);
        assert_eq!(
            resolve_preset_flags_with("my-custom", &path),
            Some(vec![("FFlagDebugSkyGray".into(), "True".into())])
        );
        let after_del = delete_user_preset(&path, "my-custom").expect("delete should succeed");
        assert!(after_del.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
