//! FastFlag Editor page: the user's own list in `%APPDATA%\Muttstrap\fastflags.json`.
//! Edits stay in the UI until the footer Save (or Delete all / Preset apply), which writes the list
//! in lockstep with the active `FastFlagProfiles\<profile_id>.json` and `ClientAppSettings.json`.
use crate::fastflags::{self, CatalogLookup, PrefixChange};
use crate::flag_import::{self, DiagnosticSeverity, DiffKind};
use crate::settings::{self, Settings};
use crate::{AppWindow, FlagEditor, FlagRow, ImportDiagRow, ImportDiffRow, Prefs};
use serde_json::{Map, Value};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::{
    fs, io,
    path::Path,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

/// (name, value text) in file order; names are unique case-insensitively.
pub type List = Vec<(String, String)>;

const BOOL_PREFIXES: [&str; 4] = ["FFlag", "DFFlag", "SFFlag", "SDFFlag"];
const INT_PREFIXES: [&str; 6] = ["FInt", "DFInt", "SFInt", "SDFInt", "FLog", "DFLog"];
const FLOAT_PREFIXES: [&str; 2] = ["FFloat", "DFFloat"];
const LOAD_ERROR: &str = "fastflags.json could not be read. Save keeps the old file as fastflags.json.bak.";
const MAX_IMPORT_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// fastflags.json bytes as Muttstrap last read or wrote them (None = missing or unreadable).
/// Save backs up any file that differs, so hand edits made while the app is open are never lost.
static KNOWN: Mutex<Option<Vec<u8>>> = Mutex::new(None);
/// Stashed Player editor buffer while the user inspects/edits the isolated Studio buffer.
static PLAYER_DRAFT: Mutex<Option<(List, bool)>> = Mutex::new(None);

// ---- pure helpers (tested below) ----

/// A JSON value as the editor shows it: strings bare, numbers as written, everything else as JSON text.
fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Parses editor value text back to JSON: bool / null / number / "quoted" when the
/// text is exactly that JSON, otherwise a plain string. `1e5` stays a string so it is written as typed, and
/// `{...}` / `[...]` stay strings because FString flags often hold JSON (build_export drops real objects).
fn value_json(text: &str) -> Value {
    let t = text.trim();
    match serde_json::from_str::<Value>(t) {
        Ok(Value::Number(n)) if n.to_string() == t => Value::Number(n),
        Ok(v @ (Value::Bool(_) | Value::Null | Value::String(_))) => v,
        _ => Value::String(text.to_owned()),
    }
}

/// Parses a pasted / saved JSON object into a list. Duplicate names: the last one wins.
/// Case-insensitive prefixes normalize to canonical casing (`fflagdebugskygray` -> `FFlagDebugSkyGray`);
/// known bare names resolve via catalog (`DebugSkyGray` -> `FFlagDebugSkyGray`).
pub fn parse_import(text: &str) -> Result<List, String> {
    let text = text.trim().trim_start_matches('\u{feff}');
    let m = match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(m)) => m,
        Ok(_) => return Err("The JSON must be an object like {\"FFlagName\": \"True\"}".into()),
        Err(e) => return Err(format!("Not valid JSON: {e}")),
    };
    let catalog = CatalogLookup::current();
    let mut list = List::new();
    for (k, v) in m {
        let raw_trimmed = k.trim();
        if raw_trimmed.is_empty() || !fastflags::looks_like_flag_name(raw_trimmed) {
            continue;
        }
        let val = value_text(&v);
        let canon = fastflags::canonicalize_flag_name(raw_trimmed, None, Some(&|q| catalog.lookup(q)));
        if !canon.name.is_empty() {
            upsert(&mut list, &canon.name, &val);
        }
    }
    Ok(list)
}

/// True when a saved flag file still carries keys that are not flags, so the next Save rewrites it clean.
fn has_non_flag_keys(text: &str) -> bool {
    serde_json::from_str::<Map<String, Value>>(text.trim().trim_start_matches('\u{feff}'))
        .is_ok_and(|m| m.keys().any(|k| !k.trim().is_empty() && !fastflags::looks_like_flag_name(&fastflags::normalize_flag_name(k))))
}

/// The list as pretty JSON, optionally stripping leading FastFlag prefixes on export.
pub fn to_json_with_options(list: &List, strip_prefixes: bool) -> String {
    let m: Map<String, Value> = list
        .iter()
        .map(|(n, v)| {
            let key = if strip_prefixes {
                fastflags::clean_flag_name(n)
            } else {
                n.clone()
            };
            (key, value_json(v))
        })
        .collect();
    serde_json::to_string_pretty(&Value::Object(m)).expect("object serializes")
}

/// The list as pretty JSON, the shape fastflags.json and Export use (canonical prefixes preserved).
pub fn to_json(list: &List) -> String {
    to_json_with_options(list, false)
}

/// Name rule from Masterstrap's FlagCatalog: `^[a-zA-Z_][a-zA-Z0-9_]*$`.
pub fn validate_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    match chars.next() {
        None => Err("Enter a flag name".into()),
        Some(c) if !(c.is_ascii_alphabetic() || c == '_') => Err("A flag name starts with a letter or _".into()),
        _ if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') => Err("A flag name has only letters, digits and _".into()),
        _ => Ok(()),
    }
}

/// Value rule by name prefix (spec 14, case-insensitive). Unknown prefixes accept any value.
pub fn validate_value(name: &str, value: &str) -> Result<(), String> {
    let v = value.trim();
    if v.is_empty() {
        return Err("Enter a value".into());
    }
    let norm = fastflags::normalize_flag_name(name);
    let has = |prefixes: &[&str]| prefixes.iter().any(|p| norm.starts_with(p) && norm.len() > p.len());
    if has(&BOOL_PREFIXES) && !(v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("false")) {
        return Err("This flag takes True or False".into());
    }
    if has(&INT_PREFIXES) && v.parse::<i64>().is_err() {
        return Err("This flag takes a whole number".into());
    }
    if has(&FLOAT_PREFIXES) && v.parse::<f64>().ok().is_none_or(|n| !n.is_finite()) {
        return Err("This flag takes a number".into());
    }
    Ok(())
}

/// Adds a flag, or replaces the one with the same name (any casing) in place.
pub fn upsert(list: &mut List, name: &str, value: &str) {
    match list.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
        Some(row) => *row = (name.to_owned(), value.to_owned()),
        None => list.push((name.to_owned(), value.to_owned())),
    }
}

pub fn delete(list: &mut List, name: &str) {
    list.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
}

/// Rows whose name or value contains `query`, ignoring case. Empty query = everything.
#[cfg(test)]
pub fn filter<'a>(list: &'a List, query: &str) -> Vec<&'a (String, String)> {
    let q = query.trim().to_lowercase();
    list.iter()
        .filter(|(n, v)| q.is_empty() || n.to_lowercase().contains(&q) || v.to_lowercase().contains(&q))
        .collect()
}

/// Writes fastflags.json. A file that differs from `known` (what Muttstrap last read or wrote: hand-edited,
/// broken, unreadable) is copied to `.bak` first; when that copy fails nothing is overwritten.
pub fn write_user_flags(path: &Path, json: &str, known: Option<&[u8]>) -> io::Result<()> {
    match fs::read(path) {
        Ok(old) if old == json.as_bytes() => return Ok(()),
        Ok(old) if Some(old.as_slice()) == known => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        _ => {
            fs::copy(path, path.with_extension("json.bak"))?;
        }
    }
    settings::write_atomic(path, json.as_bytes())
}

/// Writes both `app_dir\fastflags.json` AND `app_dir\FastFlagProfiles\<active_profile_id>.json` in lockstep.
#[cfg_attr(not(test), allow(dead_code))]
pub fn save_synced_in(
    app_dir: &Path,
    active_profile_id: &str,
    json: &str,
    known: Option<&[u8]>,
) -> io::Result<()> {
    write_user_flags(&app_dir.join("fastflags.json"), json, known)?;
    crate::version_profiles::save_profile_flags(app_dir, active_profile_id, json)
}

/// Save's write of the editor list (worker thread); remembers the bytes so the next Save can tell
/// whether the file was changed outside Muttstrap, and keeps the active version profile in lockstep.
pub fn save(json: &str) -> io::Result<()> {
    let mut known = KNOWN.lock().unwrap_or_else(|p| p.into_inner());
    write_user_flags(&fastflags::user_flags_path(), json, known.as_deref())?;
    *known = Some(json.as_bytes().to_vec());
    if !cfg!(test) {
        let app_dir = settings::app_dir();
        let active_id =
            crate::version_profiles::ProfilesState::load(&crate::version_profiles::state_path(&app_dir))
                .active_profile_id;
        let _ = crate::version_profiles::save_profile_flags(&app_dir, &active_id, json);
    }
    Ok(())
}

// ---- Slint plumbing ----

fn list_of(e: &FlagEditor) -> List {
    e.get_all().iter().map(|r| (r.name.to_string(), r.value.to_string())).collect()
}

fn display_name_for(name: &str, compact: bool) -> String {
    if compact {
        fastflags::clean_flag_name(name)
    } else {
        name.to_owned()
    }
}

/// Builds pretty JSON combining Muttstrap's list with enabled FFM flags per `mode`,
/// with optional prefix stripping.
pub fn export_merged_json_with_options(
    list: &List,
    ffm_entries: &[crate::ffm_bridge::FfmFlagEntry],
    mode: crate::ffm_bridge::FlagMergeMode,
    strip_prefixes: bool,
) -> String {
    let mut base = fastflags::Flags::new();
    for (n, v) in list {
        fastflags::put(&mut base, n, v.clone());
    }
    let merged = crate::ffm_bridge::merge_with_ffm(&base, ffm_entries, mode, false);
    let mut out = List::new();
    for (n, v) in merged.json_flags.values() {
        upsert(&mut out, n, v);
    }
    to_json_with_options(&out, strip_prefixes)
}

/// Builds pretty JSON combining Muttstrap's list with enabled FFM flags per `mode`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn export_merged_json(
    list: &List,
    ffm_entries: &[crate::ffm_bridge::FfmFlagEntry],
    mode: crate::ffm_bridge::FlagMergeMode,
) -> String {
    export_merged_json_with_options(list, ffm_entries, mode, false)
}

/// Builds visible `FlagRow` items combining Muttstrap's inspected rows with FFM companion rows.
/// FFM-only rows get `origin = "FFM"` and `deletable = false` (never mutating `~/.FFlagManager`).
#[cfg_attr(not(test), allow(dead_code))]
pub fn build_display_rows_with_ffm(
    inspected: &[crate::known_flags::FlagInspection],
    ffm_entries: &[crate::ffm_bridge::FfmFlagEntry],
    mode: crate::ffm_bridge::FlagMergeMode,
    filter_mode: i32,
    query: &str,
    known: Option<&crate::known_flags::KnownSet>,
) -> (Vec<FlagRow>, usize) {
    build_display_rows_with_ffm_opts(inspected, ffm_entries, mode, filter_mode, query, known, false)
}

pub fn build_display_rows_with_ffm_opts(
    inspected: &[crate::known_flags::FlagInspection],
    ffm_entries: &[crate::ffm_bridge::FfmFlagEntry],
    mode: crate::ffm_bridge::FlagMergeMode,
    filter_mode: i32,
    query: &str,
    known: Option<&crate::known_flags::KnownSet>,
    compact_names: bool,
) -> (Vec<FlagRow>, usize) {
    use crate::ffm_bridge::FlagMergeMode;
    use std::collections::{HashMap, HashSet};

    let q = query.trim().to_lowercase();
    let ffm_active = mode != FlagMergeMode::Off && !ffm_entries.is_empty();
    let mut ffm_by_clean: HashMap<String, &crate::ffm_bridge::FfmFlagEntry> = HashMap::new();
    if ffm_active {
        for e in ffm_entries {
            if e.enabled {
                let clean = fastflags::clean_flag_name(&e.name).to_ascii_uppercase();
                ffm_by_clean.insert(clean, e);
            }
        }
    }

    let mut matched_clean = HashSet::new();
    let mut combined: Vec<FlagRow> = Vec::with_capacity(inspected.len() + ffm_by_clean.len());

    for i in inspected {
        let clean = fastflags::clean_flag_name(&i.name).to_ascii_uppercase();
        let mut origin = String::new();
        let mut conflict = i.conflict_text();
        let mut shadowed = i.shadowed_by.is_some();

        if let Some(fe) = ffm_by_clean.get(&clean) {
            matched_clean.insert(clean);
            match mode {
                FlagMergeMode::FfmWins => {
                    origin = "FFM+".into();
                    if fe.value != i.user_value && conflict.is_empty() {
                        shadowed = true;
                        conflict = format!("FFM Wins active (FFM value: {})", fe.value);
                    }
                }
                FlagMergeMode::MuttstrapWins => {
                    origin = "LOCAL+".into();
                }
                FlagMergeMode::Off => {}
            }
        }

        combined.push(FlagRow {
            name: i.name.as_str().into(),
            value: i.user_value.as_str().into(),
            live_value: "".into(),
            badge: i.badge_text().into(),
            known: i.badge == crate::known_flags::FlagBadge::Known,
            apply_tier: i.apply_tier(),
            shadowed,
            conflict: conflict.into(),
            origin: origin.into(),
            deletable: true,
            display_name: display_name_for(&i.name, compact_names).into(),
        });
    }

    let mut ffm_only_count = 0usize;
    if ffm_active {
        for e in ffm_entries {
            if !e.enabled {
                continue;
            }
            let clean = fastflags::clean_flag_name(&e.name).to_ascii_uppercase();
            if !matched_clean.insert(clean) {
                continue;
            }
            ffm_only_count += 1;
            let allowed = crate::known_flags::bundled_baseline().is_known(&e.name);
            let in_known = known.is_some_and(|s| s.is_known(&e.name));
            let in_live = crate::live_flags::has_live_offset(&e.name);
            let (badge, apply_tier) = if allowed {
                ("Available", 0)
            } else if in_known || in_live {
                ("Live Only", 1)
            } else {
                ("Unknown", 2)
            };
            combined.push(FlagRow {
                name: e.name.as_str().into(),
                value: e.value.as_str().into(),
                live_value: "".into(),
                badge: badge.into(),
                known: allowed,
                apply_tier,
                shadowed: false,
                conflict: "Managed by FFM — edit to save a local Muttstrap override".into(),
                origin: "FFM".into(),
                deletable: false,
                display_name: display_name_for(&e.name, compact_names).into(),
            });
        }
    }

    let filtered = combined
        .into_iter()
        .filter(|r| {
            let tier_ok = match filter_mode {
                1 => r.apply_tier == 0,
                2 => r.apply_tier == 1,
                3 => r.apply_tier == 2,
                4 => !r.origin.is_empty(),
                5 => r.shadowed,
                _ => true,
            };
            tier_ok
                && (q.is_empty()
                    || r.name.to_lowercase().contains(&q)
                    || r.display_name.to_lowercase().contains(&q)
                    || r.value.to_lowercase().contains(&q)
                    || r.conflict.to_lowercase().contains(&q)
                    || r.origin.to_lowercase().contains(&q))
        })
        .collect();
    (filtered, ffm_only_count)
}

/// Stores the full list in the UI with KnownFlags badges, FFM companion rows, renderer warnings, and conflict inspection.
pub fn show_inspected(
    e: &FlagEditor,
    list: &List,
    store: &Settings,
    mods: Option<&crate::mods::ModsSettings>,
    known: Option<&crate::known_flags::KnownSet>,
) {
    let inspected = crate::known_flags::inspect_conflicts(list, store, mods, known);
    let filter_mode = e.get_filter_mode();
    let compact = store.switch(settings::COMPACT_FLAG_NAMES);
    let live_cnt = inspected.iter().filter(|i| i.badge == crate::known_flags::FlagBadge::LiveMemory).count();
    let unknown_cnt = inspected.iter().filter(|i| i.badge == crate::known_flags::FlagBadge::Unknown).count();
    let shadowed_cnt = inspected.iter().filter(|i| i.shadowed_by.is_some()).count();

    let is_studio = e.get_target_mode() == "studio";
    let all_rows: Vec<FlagRow> = inspected
        .iter()
        .map(|i| FlagRow {
            name: i.name.as_str().into(),
            value: i.user_value.as_str().into(),
            live_value: "".into(),
            badge: i.badge_text().into(),
            known: i.badge == crate::known_flags::FlagBadge::Known,
            apply_tier: i.apply_tier(),
            shadowed: i.shadowed_by.is_some(),
            conflict: i.conflict_text().into(),
            origin: "".into(),
            deletable: true,
            display_name: display_name_for(&i.name, compact).into(),
        })
        .collect();

    let ffm_mode = if !is_studio && !cfg!(test) && store.switch(settings::FFM_COMPANION) {
        crate::ffm_bridge::merge_mode(store)
    } else {
        crate::ffm_bridge::FlagMergeMode::Off
    };
    let ffm_entries = if ffm_mode != crate::ffm_bridge::FlagMergeMode::Off {
        crate::ffm_bridge::load_enabled_user_flags()
    } else {
        Vec::new()
    };
    let (mut filtered_rows, ffm_only_cnt) = build_display_rows_with_ffm_opts(
        &inspected,
        &ffm_entries,
        ffm_mode,
        filter_mode,
        &e.get_search(),
        known,
        compact,
    );
    if !is_studio && !cfg!(test) && !filtered_rows.is_empty() {
        let row_names: Vec<String> = filtered_rows.iter().map(|r| r.name.to_string()).collect();
        let live_vals = crate::live_flags::read_live_values(&row_names);
        if !live_vals.is_empty() {
            for r in &mut filtered_rows {
                if let Some(lv) = live_vals.get(&r.name.to_ascii_uppercase()) {
                    r.live_value = lv.as_str().into();
                }
            }
        }
    }

    // Check blank-white-screen renderer conflicts in current editor list.
    let renderer_conflicts = fastflags::inspect_list_renderer_risk(list);
    if let Some(first) = renderer_conflicts.first() {
        e.set_renderer_warning(format!("{} {}", first.message, first.auto_fix).into());
    } else {
        e.set_renderer_warning("".into());
    }

    e.set_has_ffm_merge(!is_studio && ffm_mode != crate::ffm_bridge::FlagMergeMode::Off && !ffm_entries.is_empty());
    e.set_all(ModelRc::from(Rc::new(VecModel::from(all_rows))));
    e.set_rows(ModelRc::from(Rc::new(VecModel::from(filtered_rows))));
    let live_indexed = crate::live_flags::indexed_count();
    let ffm_note = if is_studio {
        " • Target: Studio (studio-fastflags.json, isolated)".to_owned()
    } else if ffm_entries.is_empty() {
        String::new()
    } else {
        format!(" • {} FFM ({} FFM-only)", ffm_entries.len(), ffm_only_cnt)
    };
    let live_note = if live_cnt > 0 {
        format!(" • {live_cnt} live-only")
    } else {
        String::new()
    };
    let status = match known {
        Some(set) if !set.is_empty() => {
            let ver_part = set
                .target_build()
                .map(|v| format!(" ({v})"))
                .unwrap_or_default();
            format!(
                "Available Flags: {}{ver_part}{live_note} • {} unknown • {} overridden{ffm_note}",
                set.len(),
                unknown_cnt,
                shadowed_cnt
            )
        }
        _ => format!(
            "Available Flags: {} live offsets{live_note} • {} overridden{ffm_note}",
            live_indexed, shadowed_cnt
        ),
    };
    e.set_inspector_status(status.into());
}

fn show(e: &FlagEditor, list: &List, store: &Settings) {
    if cfg!(test) {
        show_inspected(e, list, store, None, None);
    } else {
        let known = crate::known_flags::snapshot();
        let mods = crate::mods::load_for_overlay();
        show_inspected(e, list, store, mods.as_ref(), known.as_ref());
    }
}

/// Refreshes visible rows and conflict badges against the latest KnownFlags/settings state.
pub fn refresh_rows(app: &AppWindow, store: &Settings) {
    let e = app.global::<FlagEditor>();
    let list = list_of(&e);
    show(&e, &list, store);
}

/// Footer "N flags": what Save would write right now (user list + presets + mods + channel pin).
pub fn refresh_count(app: &AppWindow, store: &Settings) {
    let e = app.global::<FlagEditor>();
    let json = if e.get_target_mode() == "studio" {
        if let Some((ref pl, _)) = *PLAYER_DRAFT.lock().unwrap_or_else(|p| p.into_inner()) {
            to_json(pl)
        } else {
            fs::read_to_string(fastflags::user_flags_path()).unwrap_or_default()
        }
    } else {
        to_json(&list_of(&e))
    };
    app.set_flag_count(fastflags::compute(store, &json).len() as i32);
}

pub fn refresh_count_with(
    app: &AppWindow,
    store: &Settings,
    mods: Option<&crate::mods::ModsSettings>,
) {
    let e = app.global::<FlagEditor>();
    let list = list_of(&e);
    let json = if e.get_target_mode() == "studio" {
        if let Some((ref pl, _)) = *PLAYER_DRAFT.lock().unwrap_or_else(|p| p.into_inner()) {
            to_json(pl)
        } else {
            fs::read_to_string(fastflags::user_flags_path()).unwrap_or_default()
        }
    } else {
        to_json(&list)
    };
    let ffm_mode = if !cfg!(test) && store.switch(settings::FFM_COMPANION) {
        crate::ffm_bridge::merge_mode(store)
    } else {
        crate::ffm_bridge::FlagMergeMode::Off
    };
    let ffm_entries = if ffm_mode != crate::ffm_bridge::FlagMergeMode::Off {
        crate::ffm_bridge::load_enabled_user_flags()
    } else {
        Vec::new()
    };
    app.set_flag_count(fastflags::compute_with_ffm(store, &json, mods, &ffm_entries, ffm_mode).len() as i32);
    let known = crate::known_flags::snapshot();
    show_inspected(&e, &list, store, mods, known.as_ref());
}

/// Merges a sanitized game preset's flags into the editor, keeps fastflags.json + active profile
/// synced on disk, and refreshes footer count & inspector.
pub fn apply_preset_flags(app: &AppWindow, store: &Settings, flags: &[(String, String)]) {
    let e = app.global::<FlagEditor>();
    if e.get_target_mode() == "studio" {
        e.invoke_switch_target_mode("player".into());
    }
    let catalog = CatalogLookup::current();
    let mut list = list_of(&e);
    for (name, val) in flags {
        let canon = fastflags::canonicalize_flag_name(name, Some(val), Some(&|q| catalog.lookup(q)));
        if !canon.name.is_empty() {
            upsert(&mut list, &canon.name, val);
        }
    }
    show(&e, &list, store);
    e.set_dirty(true);
    if !cfg!(test) {
        let json = to_json(&list);
        let _ = save(&json);
    }
    refresh_count(app, store);
}

/// fastflags.json text to write on Save, or None when the editor was never changed (an untouched file
/// keeps its own formatting) or the list is what was last saved (later Saves leave hand edits alone).
pub fn pending(app: &AppWindow) -> Option<String> {
    let e = app.global::<FlagEditor>();
    let json = if e.get_target_mode() == "studio" {
        let draft = PLAYER_DRAFT.lock().unwrap_or_else(|p| p.into_inner());
        draft.as_ref().and_then(|(pl, dirty)| dirty.then(|| to_json(pl)))?
    } else {
        e.get_dirty().then(|| to_json(&list_of(&e)))?
    };
    let known = KNOWN.lock().unwrap_or_else(|p| p.into_inner());
    (known.as_deref() != Some(json.as_bytes())).then_some(json)
}

fn scope_options_for_dialog() -> Vec<SharedString> {
    let mut v = vec![crate::preset_editor::GLOBAL_LABEL.into()];
    v.extend(
        crate::presets::games()
            .into_iter()
            .filter(|g| g.tag != "allgame")
            .map(|g| g.name.into()),
    );
    v.push(crate::preset_editor::CUSTOM_LABEL.into());
    v
}

fn scope_from_dialog_label(label: &str) -> String {
    if label == crate::preset_editor::GLOBAL_LABEL {
        return crate::auto_presets::SCOPE_GLOBAL.into();
    }
    crate::presets::games()
        .into_iter()
        .find(|g| g.name == label)
        .map_or_else(|| crate::auto_presets::SCOPE_CUSTOM.into(), |g| g.tag)
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn populate_import_troubleshooter(e: &FlagEditor, current: &List, raw_text: &str) {
    let rep = flag_import::analyze_and_repair(raw_text);
    e.set_import_summary(if raw_text.trim().is_empty() { "".into() } else { rep.summary_line().into() });
    e.set_import_repaired_text(rep.repaired_json.as_str().into());
    e.set_import_ready_count(rep.flags.len() as i32);
    e.set_import_fix_count(rep.fixes.len() as i32);
    e.set_import_error_count(rep.errors.len() as i32);
    e.set_import_renderer_warn_count(rep.renderer_warnings.len() as i32);
    if raw_text.trim().is_empty() {
        e.set_import_highlight_line(0);
        e.set_import_highlight_snippet("".into());
    }

    let mut diags: Vec<ImportDiagRow> = Vec::new();
    for err in &rep.errors {
        let sev = match err.severity {
            DiagnosticSeverity::Error => 1,
            DiagnosticSeverity::TypeMismatch => 2,
            DiagnosticSeverity::RendererHazard => 3,
            DiagnosticSeverity::Warning => 4,
        };
        diags.push(ImportDiagRow {
            line: err.line as i32,
            col: err.col as i32,
            severity: sev,
            badge: err.severity.label().into(),
            message: err.message.as_str().into(),
            snippet: err.snippet.as_str().into(),
        });
    }
    for warn in &rep.renderer_warnings {
        diags.push(ImportDiagRow {
            line: warn.line as i32,
            col: warn.col as i32,
            severity: 3,
            badge: warn.severity.label().into(),
            message: warn.message.as_str().into(),
            snippet: warn.snippet.as_str().into(),
        });
    }
    for fix in &rep.fixes {
        diags.push(ImportDiagRow {
            line: fix.line as i32,
            col: 1,
            severity: 0,
            badge: "Auto-Fix".into(),
            message: fix.message.as_str().into(),
            snippet: "".into(),
        });
    }

    let diff_entries = flag_import::compute_import_diff(current, &rep);
    let diff_rows: Vec<ImportDiffRow> = diff_entries
        .into_iter()
        .filter(|d| d.kind != DiffKind::Unchanged)
        .take(250)
        .map(|d| {
            let kind = match d.kind {
                DiffKind::New => 0,
                DiffKind::Updated => 1,
                DiffKind::Unchanged => 2,
                DiffKind::Quarantined => 3,
            };
            let detail = if d.note.is_empty() { d.new_value } else { d.note };
            ImportDiffRow {
                kind,
                badge: d.kind.label().into(),
                name: d.name.into(),
                detail: detail.into(),
            }
        })
        .collect();

    e.set_import_diags(ModelRc::from(Rc::new(VecModel::from(diags))));
    e.set_import_diff(ModelRc::from(Rc::new(VecModel::from(diff_rows))));
}

/// One editing callback: runs `f` on the list, then refreshes rows, the dirty flag and the footer count.
/// Returns "" on success or the message to show under the dialog.
fn edit_handler(
    app: &AppWindow,
    store: &Arc<Settings>,
    f: fn(&mut List, &str, &str) -> Result<Option<String>, String>,
) -> impl Fn(SharedString, SharedString) -> SharedString + 'static {
    let (weak, store) = (app.as_weak(), store.clone());
    move |a, b| {
        let Some(app) = weak.upgrade() else { return "".into() };
        let e = app.global::<FlagEditor>();
        let mut list = list_of(&e);
        let notice = match f(&mut list, a.trim(), b.trim()) {
            Ok(note) => note,
            Err(msg) => return msg.into(),
        };
        if let Some(msg) = notice {
            e.set_clear_notice(msg.into());
        }
        show(&e, &list, &store);
        if e.get_target_mode() == "studio" {
            let _ = save_for_target(true, &to_json(&list));
        } else {
            e.set_dirty(true);
            refresh_count(&app, &store);
            if !cfg!(test) {
                let _ = crate::ffm_bridge::maybe_prompt_conflict(&app, &store, "FastFlag Editor");
            }
        }
        "".into()
    }
}

pub fn wire(app: &AppWindow, store: &Arc<Settings>) {
    let e = app.global::<FlagEditor>();
    // Always reset to Player mode + clear stale draft so post-import reloads never show Player flags under Studio mode.
    e.set_target_mode("player".into());
    e.set_confirm_clear(false);
    e.set_clear_notice("".into());
    e.set_sp_scope_options(ModelRc::from(Rc::new(VecModel::from(scope_options_for_dialog()))));
    *PLAYER_DRAFT.lock().unwrap_or_else(|p| p.into_inner()) = None;
    // unreadable / broken file -> empty list plus a message; Save keeps the old file as .bak
    let (list, known) = match fs::read(fastflags::user_flags_path()) {
        Ok(bytes) => (std::str::from_utf8(&bytes).map_err(|e| e.to_string()).and_then(parse_import), Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (Ok(List::new()), None),
        Err(e) => (Err(e.to_string()), None),
    };
    let junk = known.as_deref().and_then(|b| std::str::from_utf8(b).ok()).is_some_and(has_non_flag_keys);
    *KNOWN.lock().unwrap_or_else(|p| p.into_inner()) = known;
    e.set_load_error(if list.is_err() { LOAD_ERROR.into() } else { "".into() });
    show(&e, &list.unwrap_or_default(), store);
    if junk {
        // the junk is already hidden; marking the list changed lets the next Save write the clean file
        e.set_dirty(true);
    }
    refresh_count(app, store);

    e.on_submit_flag(edit_handler(app, store, |list, raw_name, value| {
        validate_name(raw_name)?;
        let canon = fastflags::canonicalize_flag_name(
            raw_name,
            Some(value),
            Some(&fastflags::default_catalog_lookup),
        );
        validate_value(&canon.name, value)?;
        upsert(list, &canon.name, value);
        let notice = match canon.change {
            PrefixChange::Unchanged => None,
            PrefixChange::NormalizedPrefix { from, to } | PrefixChange::NormalizedCase { from, to } => {
                Some(format!("Normalized flag name: {from} -> {to}"))
            }
            PrefixChange::ResolvedFromCatalog { from, to } => {
                Some(format!("Resolved canonical prefix from catalog: {from} -> {to}"))
            }
            PrefixChange::InferredFromValue { from, to, prefix } => {
                Some(format!("Inferred missing prefix '{prefix}' from value: {from} -> {to}"))
            }
        };
        Ok(notice)
    }));

    let del = edit_handler(app, store, |list, name, _| {
        delete(list, name);
        Ok(None)
    });
    e.on_delete_flag(move |name| {
        del(name, "".into());
    });

    // Smart troubleshooter live analyzer
    {
        let weak = app.as_weak();
        e.on_analyze_import(move |text| {
            let Some(a) = weak.upgrade() else { return };
            let e = a.global::<FlagEditor>();
            let current = list_of(&e);
            populate_import_troubleshooter(&e, &current, &text);
        });
    }

    // Native file picker for Import modal (.json / .txt)
    {
        let weak = app.as_weak();
        e.on_import_pick_file(move || {
            let Some(a) = weak.upgrade() else { return };
            let Some(path) = crate::win::file_dialog::pick_file(
                "Import FastFlags",
                "FastFlag files (*.json;*.txt)\0*.json;*.txt\0JSON files (*.json)\0*.json\0Text files (*.txt)\0*.txt\0All files (*.*)\0*.*\0",
            ) else {
                return;
            };
            let e = a.global::<FlagEditor>();
            match fs::metadata(&path) {
                Ok(meta) if meta.len() > MAX_IMPORT_FILE_BYTES => {
                    e.set_d_error("Selected file is over 4 MB.".into());
                    return;
                }
                Err(err) => {
                    e.set_d_error(format!("Could not read file: {err}").into());
                    return;
                }
                _ => {}
            }
            match fs::read_to_string(&path) {
                Ok(contents) => {
                    e.set_d_error("".into());
                    e.set_d_text(contents.as_str().into());
                    let current = list_of(&e);
                    populate_import_troubleshooter(&e, &current, &contents);
                }
                Err(err) => e.set_d_error(format!("Could not read file as UTF-8 text: {err}").into()),
            }
        });
    }

    // Import submit: uses smart repair engine, blocks on syntax/type errors, surfaces renderer/prefix notices
    let import = edit_handler(app, store, |list, text, _| {
        let rep = flag_import::analyze_and_repair(text);
        if rep.has_blocking_errors() {
            if let Some(first_err) = rep.errors.first() {
                return Err(first_err.message.clone());
            }
        }
        if rep.flags.is_empty() {
            return Err("No valid FastFlags found to import.".into());
        }
        for (n, v) in &rep.flags {
            validate_name(n).and_then(|_| validate_value(n, v)).map_err(|msg| format!("{n}: {msg}"))?;
            upsert(list, n, v);
        }
        if !cfg!(test) {
            for w in &rep.renderer_warnings {
                crate::log::line("Flags", &w.message);
            }
        }
        let mut notes = Vec::new();
        if !rep.fixes.is_empty() {
            notes.push(format!("Imported {} flag(s) with {} auto-fix(es)", rep.flags.len(), rep.fixes.len()));
        }
        if !rep.quarantined.is_empty() {
            notes.push(format!("{} quarantined (FPS/send-rate)", rep.quarantined.len()));
        }
        if !rep.renderer_warnings.is_empty() {
            notes.push("Blank white-screen renderer conflict detected — will auto-override to safe D3D11".into());
        }
        Ok((!notes.is_empty()).then(|| notes.join(" • ")))
    });
    e.on_import_json(move |text| import(text, "".into()));

    // Delete all flags (with lockstep disk & ClientAppSettings `{}` flush + live revert when running)
    {
        let weak = app.as_weak();
        let store_c = store.clone();
        e.on_clear_all_flags(move || {
            let Some(a) = weak.upgrade() else { return };
            let e = a.global::<FlagEditor>();
            e.set_confirm_clear(false);
            e.set_search("".into());
            let empty = List::new();
            show(&e, &empty, &store_c);
            if e.get_target_mode() == "studio" {
                let _ = save_for_target(true, "{}");
                e.set_clear_notice("Cleared all Studio FastFlags ({}).".into());
                return;
            }
            if cfg!(test) {
                e.set_dirty(true);
                refresh_count(&a, &store_c);
                return;
            }
            let _ = save("{}");
            e.set_dirty(false);
            refresh_count(&a, &store_c);

            if store_c.switch(settings::PRIMARY_INJECTOR_FFM) {
                e.set_clear_notice(
                    "Cleared Muttstrap flags. FFM is your primary injector — clear flags in FFM too if needed.".into(),
                );
                let _ = crate::ffm_bridge::maybe_prompt_conflict(&a, &store_c, "Delete all FastFlags");
                return;
            }
            let app_dir = settings::app_dir();
            let active_id =
                crate::version_profiles::ProfilesState::load(&crate::version_profiles::state_path(&app_dir))
                    .active_profile_id;
            let player = crate::roblox::find_player();
            let _ = crate::roblox::apply_profile_flags(&store_c, &app_dir, &active_id, player.as_deref());
            let roblox_running = crate::win::any_running(&[crate::roblox::PLAYER_EXE]);
            if roblox_running {
                let store_bg = store_c.clone();
                std::thread::spawn(move || fastflags::handle_empty_flags_if_running(&store_bg));
                e.set_clear_notice(
                    "Cleared all FastFlags ({}). Live flags were reverted — restart Roblox for static boot flags to reset.".into(),
                );
            } else {
                e.set_clear_notice("Cleared all FastFlags and synced active profile + ClientAppSettings.json.".into());
            }
            let _ = crate::ffm_bridge::maybe_prompt_conflict(&a, &store_c, "Delete all FastFlags");
        });
    }

    // 1-click Fix renderer flags to safe D3D11
    {
        let weak = app.as_weak();
        let store_r = store.clone();
        e.on_fix_renderer_flags(move || {
            let Some(a) = weak.upgrade() else { return };
            let e = a.global::<FlagEditor>();
            let mut list = list_of(&e);
            list.retain(|(n, _)| {
                let clean = fastflags::clean_flag_name(n);
                !clean.eq_ignore_ascii_case("DebugGraphicsPreferOpenGL")
                    && !clean.eq_ignore_ascii_case("DebugGraphicsDisableDirect3D11")
                    && !clean.eq_ignore_ascii_case("DebugGraphicsPreferD3D11")
            });
            upsert(&mut list, "FFlagDebugGraphicsPreferD3D11", "True");
            show(&e, &list, &store_r);
            e.set_dirty(true);
            e.set_clear_notice(
                "Replaced conflicting OpenGL/DisableDirect3D11 flags with FFlagDebugGraphicsPreferD3D11=True (safe D3D11 boot).".into(),
            );
            refresh_count(&a, &store_r);
        });
    }

    // Save current editor flags as a reusable UserPreset
    {
        let weak = app.as_weak();
        let store_p = store.clone();
        e.on_save_as_preset(move |name, scope_label, place_ids, color, auto_run| {
            let Some(a) = weak.upgrade() else { return "".into() };
            let e = a.global::<FlagEditor>();
            let flags = list_of(&e);
            if flags.is_empty() {
                return "There are no flags in the editor to save as a preset.".into();
            }
            let trimmed_name = name.trim();
            if trimmed_name.is_empty() {
                return "Enter a preset name.".into();
            }
            let scope = scope_from_dialog_label(scope_label.as_str());
            let preset = crate::presets::UserPreset {
                id: String::new(),
                name: trimmed_name.to_owned(),
                color: if color.trim().is_empty() { "#00d4aa".into() } else { color.to_string() },
                source: "editor".into(),
                created_at: unix_now_secs(),
                flags,
                scope,
                place_ids: place_ids.trim().to_owned(),
                auto_run,
                disabled: Vec::new(),
                ..Default::default()
            };
            let dest = crate::presets::user_presets_path();
            if let Err(err) = crate::presets::save_user_preset(&dest, preset) {
                return err.into();
            }
            crate::presets::refresh_user_and_ffm_presets(&a, &store_p);
            refresh_count(&a, &store_p);
            crate::log::line("Presets", &format!("Saved FastFlag Editor list as preset '{trimmed_name}'."));
            e.set_clear_notice(format!("Saved preset '{trimmed_name}' in Flag Presets > My presets.").into());
            "".into()
        });
    }

    // Compact flag names toggle
    {
        let weak = app.as_weak();
        let store_cmp = store.clone();
        e.on_toggle_compact_names(move || {
            let Some(a) = weak.upgrade() else { return };
            let next = !a.global::<Prefs>().get_compact_flag_names();
            a.global::<Prefs>().set_compact_flag_names(next);
            store_cmp.set(settings::COMPACT_FLAG_NAMES.0, Value::Bool(next));
            if !cfg!(test) {
                let _ = store_cmp.save();
            }
            let e = a.global::<FlagEditor>();
            show(&e, &list_of(&e), &store_cmp);
        });
    }

    let weak = app.as_weak();
    e.on_export_json(move || {
        weak.upgrade().map_or_else(Default::default, |a| {
            let e = a.global::<FlagEditor>();
            to_json_with_options(&list_of(&e), e.get_export_strip_prefixes()).into()
        })
    });
    let weak = app.as_weak();
    let store_m = store.clone();
    e.on_export_merged(move || {
        weak.upgrade().map_or_else(Default::default, |a| {
            let e = a.global::<FlagEditor>();
            let list = list_of(&e);
            let entries = crate::ffm_bridge::load_enabled_user_flags();
            let mode = crate::ffm_bridge::merge_mode(&store_m);
            export_merged_json_with_options(&list, &entries, mode, e.get_export_strip_prefixes()).into()
        })
    });
    let weak = app.as_weak();
    let store_c = store.clone();
    e.on_search_changed(move || {
        if let Some(a) = weak.upgrade() {
            let e = a.global::<FlagEditor>();
            show(&e, &list_of(&e), &store_c);
        }
    });
    let weak = app.as_weak();
    let store_t = store.clone();
    e.on_switch_target_mode(move |mode| {
        let Some(a) = weak.upgrade() else { return };
        let e = a.global::<FlagEditor>();
        let want_studio = mode == "studio";
        let cur_studio = e.get_target_mode() == "studio";
        if want_studio == cur_studio {
            return;
        }
        e.set_confirm_clear(false);
        if want_studio {
            *PLAYER_DRAFT.lock().unwrap_or_else(|p| p.into_inner()) = Some((list_of(&e), e.get_dirty()));
            e.set_target_mode("studio".into());
            let studio_list = fs::read_to_string(path_for_target(true))
                .ok()
                .and_then(|s| parse_import(&s).ok())
                .unwrap_or_default();
            show(&e, &studio_list, &store_t);
        } else {
            let _ = save_for_target(true, &to_json(&list_of(&e)));
            e.set_target_mode("player".into());
            let restored = PLAYER_DRAFT.lock().unwrap_or_else(|p| p.into_inner()).take();
            if let Some((pl, was_dirty)) = restored {
                show(&e, &pl, &store_t);
                e.set_dirty(was_dirty);
            } else {
                let pl = fs::read_to_string(path_for_target(false))
                    .ok()
                    .and_then(|s| parse_import(&s).ok())
                    .unwrap_or_default();
                show(&e, &pl, &store_t);
            }
            refresh_count(&a, &store_t);
        }
    });
}

/// Loads either Player (`fastflags.json`) or Studio (`studio-fastflags.json`) path independently.
pub fn path_for_target(is_studio: bool) -> std::path::PathBuf {
    if is_studio {
        crate::studio::studio_flags_path()
    } else {
        fastflags::user_flags_path()
    }
}

/// Saves flags for `is_studio` target without touching the other buffer.
pub fn save_for_target(is_studio: bool, json: &str) -> io::Result<()> {
    if is_studio {
        write_user_flags(&crate::studio::studio_flags_path(), json, None)
    } else {
        save(json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_editor_player_and_studio_buffers_stay_isolated() {
        let dir = std::env::temp_dir().join(format!("muttstrap-fe-iso-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let player_p = dir.join("fastflags.json");
        let studio_p = dir.join("studio-fastflags.json");
        assert_ne!(path_for_target(false), path_for_target(true));
        write_user_flags(&player_p, r#"{"FFlagPlayerOnly":"True"}"#, None).unwrap();
        write_user_flags(&studio_p, r#"{"FFlagStudioOnly":"True"}"#, None).unwrap();
        assert_ne!(fs::read_to_string(&player_p).unwrap(), fs::read_to_string(&studio_p).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    fn names(l: &List) -> Vec<&str> {
        l.iter().map(|(n, _)| n.as_str()).collect()
    }

    #[test]
    fn import_keeps_order_last_wins_and_rejects_non_objects() {
        let l = parse_import("\u{feff}{\"FFlagA\":true,\"DFIntB\":5,\"FStringC\":\"x\",\"fflaga\":\"False\",\" \":\"1\"}").unwrap();
        assert_eq!(names(&l), ["FFlaga", "DFIntB", "FStringC"], "case-insensitive prefix normalized, last wins in place");
        assert_eq!(l[0].1, "False");
        assert_eq!(l[1].1, "5");
        assert!(parse_import("[1,2]").is_err());
        assert!(parse_import("{broken").is_err());
        assert!(parse_import("").is_err());
        // metadata from a cache file is not a flag; bare FFM-style names are kept/resolved
        let mixed = r#"{"installed":"version-x","latest":"version-x","ts":"1","schema_version":"1","note":"n","EnablePowerTraceModule":"True","DFIntB":"2"}"#;
        assert_eq!(names(&parse_import(mixed).unwrap()), ["EnablePowerTraceModule", "DFIntB"]);
        assert!(has_non_flag_keys(mixed));
        assert!(!has_non_flag_keys(r#"{"FFlagA":"True","fflagb":"False"}"#));
        let built = fastflags::build_export(mixed);
        assert!(built.values().all(|(n, _)| n != "installed" && n != "note"), "metadata is never written for Roblox");
    }

    #[test]
    fn values_round_trip_typed() {
        let l: List = [
            ("FFlagA", "true"),
            ("FIntB", "922"),
            ("FFlagC", "True"),
            ("FStringD", "1e5"),
            ("FStringE", "\"q\""),
            ("FStringF", "0.0.0.0"),
            ("FFloatG", "1.50"),
            ("FStringH", "{\"a\":1}"),
            ("FStringI", "[1]"),
        ]
        .iter()
        .map(|(n, v)| (n.to_string(), v.to_string()))
        .collect();
        let v: Value = serde_json::from_str(&to_json(&l)).unwrap();
        assert_eq!(v["FFlagA"], true);
        assert_eq!(v["FIntB"], 922);
        assert_eq!(v["FFlagC"], "True");
        assert_eq!(v["FStringD"], "1e5", "kept as typed, not 100000.0");
        assert_eq!(v["FStringE"], "q", "quoted text loses its quotes");
        assert_eq!(v["FStringF"], "0.0.0.0");
        assert_eq!(v["FFloatG"], "1.50");
        assert_eq!(v["FStringH"], "{\"a\":1}", "JSON-looking text stays a string");
        assert_eq!(v["FStringI"], "[1]");
        assert_eq!(parse_import(&to_json(&l)).unwrap()[1].1, "922");
        // what Roblox receives matches the typed text
        let f = fastflags::build_export(&to_json(&l));
        assert_eq!(f["FFLAGA"].1, "True");
        assert_eq!(f["FINTB"].1, "922");
        assert_eq!(f["FSTRINGH"].1, "{\"a\":1}", "FString JSON config still reaches Roblox");
        assert_eq!(f["FSTRINGI"].1, "[1]");
    }

    #[test]
    fn export_strip_prefixes_option_works() {
        let l: List = vec![
            ("FFlagDebugSkyGray".into(), "True".into()),
            ("DFIntCustomVal".into(), "42".into()),
        ];
        let default_json: Value = serde_json::from_str(&to_json_with_options(&l, false)).unwrap();
        assert_eq!(default_json["FFlagDebugSkyGray"], "True");
        assert_eq!(default_json["DFIntCustomVal"], 42);

        let stripped_json: Value = serde_json::from_str(&to_json_with_options(&l, true)).unwrap();
        assert_eq!(stripped_json["DebugSkyGray"], "True");
        assert_eq!(stripped_json["CustomVal"], 42);
        assert!(stripped_json.get("FFlagDebugSkyGray").is_none());
    }

    #[test]
    fn name_and_value_rules() {
        assert!(validate_name("FFlagExample_2").is_ok());
        assert!(validate_name("_x").is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name("2Flag").is_err());
        assert!(validate_name("FFlag Space").is_err());
        assert!(validate_name("FFlag-x").is_err());
        assert!(validate_value("FFlagX", "TRUE").is_ok());
        assert!(validate_value("fflagX", "TRUE").is_ok());
        assert!(validate_value("DFFlagX", "1").is_err());
        assert!(validate_value("DFIntX", "-5").is_ok());
        assert!(validate_value("FIntX", "5.5").is_err());
        assert!(validate_value("FLogX", "abc").is_err());
        assert!(validate_value("FFloatX", "0.5").is_ok());
        assert!(validate_value("FStringX", "any text at all, no length cap").is_ok());
        assert!(validate_value("SFStringX", "any text").is_ok());
        assert!(validate_value("CustomThing", "whatever").is_ok());
        assert!(validate_value("FStringX", "  ").is_err());
    }

    #[test]
    fn upsert_delete_filter_ignore_case() {
        let mut l = List::new();
        upsert(&mut l, "FFlagA", "True");
        upsert(&mut l, "DFIntB", "5");
        upsert(&mut l, "fflagA", "False");
        assert_eq!(names(&l), ["fflagA", "DFIntB"], "replaced in place");
        assert_eq!(l[0].1, "False");
        assert_eq!(filter(&l, "dfint").len(), 1);
        assert_eq!(filter(&l, "FALSE").len(), 1, "matches values too");
        assert_eq!(filter(&l, "  ").len(), 2);
        delete(&mut l, "FFLAGA");
        assert_eq!(names(&l), ["DFIntB"]);
    }

    #[test]
    fn writer_backs_up_any_file_it_did_not_load() {
        let dir = std::env::temp_dir().join(format!("muttstrap-editor-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (p, bak) = (dir.join("fastflags.json"), dir.join("fastflags.json.bak"));
        write_user_flags(&p, "{}", None).unwrap();
        assert!(!bak.exists(), "a new file needs no backup");
        fs::write(&p, "{broken").unwrap();
        write_user_flags(&p, "{\"A\": 1}", None).unwrap();
        assert_eq!(fs::read_to_string(&bak).unwrap(), "{broken");
        assert_eq!(fs::read_to_string(&p).unwrap(), "{\"A\": 1}");
        fs::remove_file(&bak).unwrap();
        write_user_flags(&p, "{\"A\": 2}", Some(b"{\"A\": 1}")).unwrap();
        assert!(!bak.exists(), "the file Muttstrap loaded needs no backup");
        fs::write(&p, "{\"B\": 1}").unwrap(); // valid, but hand-edited after load
        write_user_flags(&p, "{\"A\": 3}", Some(b"{\"A\": 2}")).unwrap();
        assert_eq!(fs::read_to_string(&bak).unwrap(), "{\"B\": 1}", "hand edits are kept");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_synced_in_writes_fastflags_and_active_profile_in_lockstep() {
        let dir = std::env::temp_dir().join(format!("muttstrap-sync-lockstep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        save_synced_in(&dir, "live-builtin", r#"{"FFlagDebugSkyGray":"True"}"#, None).unwrap();
        assert_eq!(fs::read_to_string(dir.join("fastflags.json")).unwrap(), r#"{"FFlagDebugSkyGray":"True"}"#);
        assert_eq!(
            crate::version_profiles::load_profile_flags(&dir, "live-builtin"),
            r#"{"FFlagDebugSkyGray":"True"}"#
        );

        // Clearing writes exact `{}` to BOTH files
        save_synced_in(&dir, "live-builtin", "{}", Some(br#"{"FFlagDebugSkyGray":"True"}"#)).unwrap();
        assert_eq!(fs::read_to_string(dir.join("fastflags.json")).unwrap(), "{}");
        assert_eq!(crate::version_profiles::load_profile_flags(&dir, "live-builtin"), "{}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_edits_mark_dirty_and_count_follows() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let p = std::env::temp_dir().join(format!("muttstrap-editor-s-{}.json", std::process::id()));
        fs::write(&p, r#"{"forceLiveClientChannelEnabled":false,"fastFlagSettings":{"FFSFasterSpeedPhysicsToggle":false}}"#).unwrap();
        let store = Arc::new(Settings::open(p.clone()));
        let e = app.global::<FlagEditor>();
        wire(&app, &store); // only reads the real fastflags.json; the list is reset next
        show(&e, &List::new(), &store);
        e.set_dirty(false);
        refresh_count(&app, &store);
        assert_eq!(app.get_flag_count(), 0);
        assert_eq!(pending(&app), None, "untouched editor writes nothing");

        assert_eq!(e.invoke_submit_flag("FFlagA".into(), "maybe".into()), "This flag takes True or False");
        assert_eq!(e.invoke_submit_flag("FFlagA".into(), "True".into()), "");
        assert!(e.invoke_import_json("{\"FFlag Bad\": \"x\"}".into()).contains("A flag name has only letters, digits and _"));
        assert!(e.invoke_import_json("{\"DFIntB\": 5, \"FFlagC\": \"maybe\"}".into()).contains("This flag takes True or False"));
        assert_eq!(app.get_flag_count(), 1, "a bad import changes nothing");
        assert_eq!(e.invoke_import_json("{\"DFIntB\": 5, \"fflaga\": false}".into()), "");
        assert_eq!(app.get_flag_count(), 2);
        e.set_search("dfint".into());
        e.invoke_search_changed();
        assert_eq!(e.get_rows().row_count(), 1);
        e.invoke_delete_flag("DFINTB".into());
        assert_eq!(app.get_flag_count(), 1);
        let v: Value = serde_json::from_str(&pending(&app).unwrap()).unwrap();
        assert_eq!(v, serde_json::json!({"FFlaga": "False"}));

        // Delete all clears everything cleanly
        e.invoke_clear_all_flags();
        assert_eq!(e.get_all().row_count(), 0);
        assert_eq!(app.get_flag_count(), 0);

        // Bare DebugSkyGray normalizes to FFlagDebugSkyGray via catalog on submit
        assert_eq!(e.invoke_submit_flag("DebugSkyGray".into(), "True".into()), "");
        assert_eq!(e.get_all().row_data(0).unwrap().name, "FFlagDebugSkyGray");

        // Compact display mode hides prefix visually while keeping canonical name
        e.invoke_toggle_compact_names();
        assert_eq!(e.get_rows().row_data(0).unwrap().display_name, "DebugSkyGray");
        assert_eq!(e.get_rows().row_data(0).unwrap().name, "FFlagDebugSkyGray");

        fs::remove_file(&p).ok();
    }

    #[test]
    fn ui_inspector_populates_known_badges_and_conflicts() {
        use slint::Model;
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let p = std::env::temp_dir().join(format!("muttstrap-editor-kf-{}.json", std::process::id()));
        fs::write(&p, r#"{"forceLiveClientChannelEnabled":true}"#).unwrap();
        let store = Arc::new(Settings::open(p.clone()));
        let e = app.global::<FlagEditor>();
        let known = crate::known_flags::KnownSet::from_names(["FFlagEnableDesktopApp".into()]);
        let list: List = vec![
            ("FFlagEnableDesktopApp".into(), "True".into()),
            ("FFlagUnknownCustom".into(), "True".into()),
        ];
        show_inspected(&e, &list, &store, None, Some(&known));
        let rows = e.get_rows();
        assert_eq!(rows.row_count(), 2);
        let r0 = rows.row_data(0).unwrap();
        assert!(!r0.known, "FFlagEnableDesktopApp is not on the allowlist");
        assert_eq!(r0.badge, "Live Only");
        assert_eq!(r0.apply_tier, 1);
        assert!(r0.shadowed);
        assert!(r0.conflict.contains("Channel Pin"));
        let r1 = rows.row_data(1).unwrap();
        assert!(!r1.known);
        assert_eq!(r1.badge, "Unknown");
        assert_eq!(r1.apply_tier, 2);
        assert!(!r1.shadowed);
        fs::remove_file(&p).ok();
    }

    #[test]
    fn flag_editor_tags_ffm_rows_non_deletable_and_supports_export_merged() {
        use crate::ffm_bridge::{FfmFlagEntry, FlagMergeMode};
        let store = Settings::open(std::env::temp_dir().join("muttstrap_fe_ffm_nonexistent.json"));
        let local: List = vec![("FFlagShared".into(), "False".into()), ("FIntLocal".into(), "4".into())];
        let inspected = crate::known_flags::inspect_conflicts(&local, &store, None, None);
        let ffm = vec![
            FfmFlagEntry { name: "FFlagShared".into(), value: "True".into(), flag_type: "bool".into(), enabled: true },
            FfmFlagEntry { name: "FFlagFfmOnly".into(), value: "True".into(), flag_type: "bool".into(), enabled: true },
        ];
        let (rows, ffm_only) = build_display_rows_with_ffm(&inspected, &ffm, FlagMergeMode::FfmWins, 0, "", None);
        assert_eq!(ffm_only, 1);
        let shared = rows.iter().find(|r| r.name == "FFlagShared").unwrap();
        assert_eq!(shared.origin, "FFM+");
        assert!(shared.deletable);
        let only = rows.iter().find(|r| r.name == "FFlagFfmOnly").unwrap();
        assert_eq!(only.origin, "FFM");
        assert!(!only.deletable);

        // filter 5 = Overridden: only the local flag FFM shadows (FFM Wins, different value)
        let (overridden, _) = build_display_rows_with_ffm(&inspected, &ffm, FlagMergeMode::FfmWins, 5, "", None);
        assert_eq!(overridden.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["FFlagShared"]);

        let merged_json = export_merged_json(&local, &ffm, FlagMergeMode::FfmWins);
        let parsed: serde_json::Map<String, Value> = serde_json::from_str(&merged_json).unwrap();
        assert_eq!(parsed.get("FFlagShared").and_then(Value::as_str), Some("True"));
        assert_eq!(parsed.get("FFlagFfmOnly").and_then(Value::as_str), Some("True"));
        assert_eq!(parsed.get("FIntLocal").and_then(Value::as_i64), Some(4));
    }

    #[test]
    fn ui_troubleshooter_and_renderer_fix_button_work() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let p = std::env::temp_dir().join(format!("muttstrap-editor-ts-{}.json", std::process::id()));
        fs::write(&p, r#"{"forceLiveClientChannelEnabled":false}"#).unwrap();
        let store = Arc::new(Settings::open(p.clone()));
        let e = app.global::<FlagEditor>();
        wire(&app, &store);
        show(&e, &List::new(), &store);

        let risky = r#"{
            // broken comment + trailing comma + white screen flags
            "DebugSkyGray": "True"
            "FFlagDebugGraphicsPreferOpenGL": "True",
            "FFlagDebugGraphicsDisableDirect3D11": "True",
        }"#;
        e.invoke_analyze_import(risky.into());
        assert_eq!(e.get_import_error_count(), 0);
        assert_eq!(e.get_import_ready_count(), 3);
        assert!(e.get_import_fix_count() >= 3);
        assert_eq!(e.get_import_renderer_warn_count(), 1);
        assert!(e.get_import_diags().row_count() >= 4);
        assert_eq!(e.get_import_diff().row_count(), 3);

        // Apply import -> populates editor & surfaces renderer warning banner
        assert_eq!(e.invoke_import_json(risky.into()), "");
        assert!(!e.get_renderer_warning().is_empty());

        // 1-click Fix renderer flags replaces OpenGL/DisableDirect3D11 with PreferD3D11=True
        e.invoke_fix_renderer_flags();
        assert!(e.get_renderer_warning().is_empty());
        let names_after: Vec<String> = e.get_all().iter().map(|r| r.name.to_string()).collect();
        assert!(names_after.iter().any(|n| n == "FFlagDebugGraphicsPreferD3D11"));
        assert!(!names_after.iter().any(|n| n == "FFlagDebugGraphicsPreferOpenGL"));
        assert!(!names_after.iter().any(|n| n == "FFlagDebugGraphicsDisableDirect3D11"));

        fs::remove_file(&p).ok();
    }
}
