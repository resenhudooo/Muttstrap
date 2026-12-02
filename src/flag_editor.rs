//! FastFlag Editor page: the user's own list in `%APPDATA%\Muttstrap\fastflags.json`.
//! Edits stay in the UI until the footer Save, which writes the list and then ClientAppSettings.json.
use crate::fastflags;
use crate::settings::{self, Settings};
use crate::{AppWindow, FlagEditor, FlagRow};
use serde_json::{Map, Value};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::{fs, io, path::Path, rc::Rc, sync::Arc, sync::Mutex};

/// (name, value text) in file order; names are unique case-insensitively.
pub type List = Vec<(String, String)>;

const BOOL_PREFIXES: [&str; 4] = ["FFlag", "DFFlag", "SFFlag", "SDFFlag"];
const INT_PREFIXES: [&str; 6] = ["FInt", "DFInt", "SFInt", "SDFInt", "FLog", "DFLog"];
const FLOAT_PREFIXES: [&str; 2] = ["FFloat", "DFFloat"];
const LOAD_ERROR: &str = "fastflags.json could not be read. Save keeps the old file as fastflags.json.bak.";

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
pub fn parse_import(text: &str) -> Result<List, String> {
    let text = text.trim().trim_start_matches('\u{feff}');
    let m = match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(m)) => m,
        Ok(_) => return Err("The JSON must be an object like {\"FFlagName\": \"True\"}".into()),
        Err(e) => return Err(format!("Not valid JSON: {e}")),
    };
    let mut list = List::new();
    for (k, v) in m {
        let name = fastflags::normalize_flag_name(&k);
        // cache / metadata keys that came in with an import (installed, ts, schema_version, ...) are dropped
        if !name.is_empty() && fastflags::looks_like_flag_name(&name) {
            upsert(&mut list, &name, &value_text(&v));
        }
    }
    Ok(list)
}

/// True when a saved flag file still carries keys that are not flags, so the next Save rewrites it clean.
fn has_non_flag_keys(text: &str) -> bool {
    serde_json::from_str::<Map<String, Value>>(text.trim().trim_start_matches('\u{feff}'))
        .is_ok_and(|m| m.keys().any(|k| !k.trim().is_empty() && !fastflags::looks_like_flag_name(&fastflags::normalize_flag_name(k))))
}

/// The list as pretty JSON, the shape fastflags.json and Export use.
pub fn to_json(list: &List) -> String {
    let m: Map<String, Value> = list.iter().map(|(n, v)| (n.clone(), value_json(v))).collect();
    serde_json::to_string_pretty(&Value::Object(m)).expect("object serializes")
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

/// Value rule by name prefix (spec 14). Unknown prefixes accept any value. The injector's 15-byte string
/// cap and FDouble refusal are not ported: Muttstrap only writes ClientAppSettings.json.
pub fn validate_value(name: &str, value: &str) -> Result<(), String> {
    let v = value.trim();
    if v.is_empty() {
        return Err("Enter a value".into());
    }
    let has = |prefixes: &[&str]| prefixes.iter().any(|p| name.starts_with(p));
    if has(&BOOL_PREFIXES) && !(v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("false")) {
        return Err("This flag takes True or False".into());
    }
    if has(&INT_PREFIXES) && v.parse::<i64>().is_err() {
        return Err("This flag takes a whole number".into());
    }
    if has(&FLOAT_PREFIXES) && v.parse::<f64>().is_err() {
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
    list.iter().filter(|(n, v)| q.is_empty() || n.to_lowercase().contains(&q) || v.to_lowercase().contains(&q)).collect()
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

/// Save's write of the editor list (worker thread); remembers the bytes so the next Save can tell
/// whether the file was changed outside Muttstrap.
pub fn save(json: &str) -> io::Result<()> {
    let mut known = KNOWN.lock().unwrap_or_else(|p| p.into_inner());
    write_user_flags(&fastflags::user_flags_path(), json, known.as_deref())?;
    *known = Some(json.as_bytes().to_vec());
    Ok(())
}

// ---- Slint plumbing ----

fn list_of(e: &FlagEditor) -> List {
    e.get_all().iter().map(|r| (r.name.to_string(), r.value.to_string())).collect()
}

/// Builds pretty JSON combining Muttstrap's list with enabled FFM flags per `mode`.
pub fn export_merged_json(
    list: &List,
    ffm_entries: &[crate::ffm_bridge::FfmFlagEntry],
    mode: crate::ffm_bridge::FlagMergeMode,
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
    to_json(&out)
}

/// Builds visible `FlagRow` items combining Muttstrap's inspected rows with FFM companion rows.
/// FFM-only rows get `origin = "FFM"` and `deletable = false` (never mutating `~/.FFlagManager`).
pub fn build_display_rows_with_ffm(
    inspected: &[crate::known_flags::FlagInspection],
    ffm_entries: &[crate::ffm_bridge::FfmFlagEntry],
    mode: crate::ffm_bridge::FlagMergeMode,
    filter_mode: i32,
    query: &str,
    known: Option<&crate::known_flags::KnownSet>,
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
                    || r.value.to_lowercase().contains(&q)
                    || r.conflict.to_lowercase().contains(&q)
                    || r.origin.to_lowercase().contains(&q))
        })
        .collect();
    (filtered, ffm_only_count)
}

/// Stores the full list in the UI with KnownFlags badges, FFM companion rows, and conflict inspection.
pub fn show_inspected(
    e: &FlagEditor,
    list: &List,
    store: &Settings,
    mods: Option<&crate::mods::ModsSettings>,
    known: Option<&crate::known_flags::KnownSet>,
) {
    let inspected = crate::known_flags::inspect_conflicts(list, store, mods, known);
    let filter_mode = e.get_filter_mode();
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
    let (mut filtered_rows, ffm_only_cnt) =
        build_display_rows_with_ffm(&inspected, &ffm_entries, ffm_mode, filter_mode, &e.get_search(), known);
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

/// Merges a sanitized game preset's flags into the editor and refreshes footer count & inspector.
pub fn apply_preset_flags(app: &AppWindow, store: &Settings, flags: &[(String, String)]) {
    let e = app.global::<FlagEditor>();
    if e.get_target_mode() == "studio" {
        e.invoke_switch_target_mode("player".into());
    }
    let mut list = list_of(&e);
    for (name, val) in flags {
        upsert(&mut list, name, val);
    }
    show(&e, &list, store);
    e.set_dirty(true);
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

/// One editing callback: runs `f` on the list, then refreshes rows, the dirty flag and the footer count.
/// Returns "" on success or the message to show under the dialog.
fn edit_handler(
    app: &AppWindow,
    store: &Arc<Settings>,
    f: fn(&mut List, &str, &str) -> Result<(), String>,
) -> impl Fn(SharedString, SharedString) -> SharedString + 'static {
    let (weak, store) = (app.as_weak(), store.clone());
    move |a, b| {
        let Some(app) = weak.upgrade() else { return "".into() };
        let e = app.global::<FlagEditor>();
        let mut list = list_of(&e);
        if let Err(msg) = f(&mut list, a.trim(), b.trim()) {
            return msg.into();
        }
        show(&e, &list, &store);
        if e.get_target_mode() == "studio" {
            let _ = save_for_target(true, &to_json(&list));
        } else {
            e.set_dirty(true);
            refresh_count(&app, &store);
        }
        "".into()
    }
}

pub fn wire(app: &AppWindow, store: &Arc<Settings>) {
    let e = app.global::<FlagEditor>();
    // Always reset to Player mode + clear stale draft so post-import reloads never show Player flags under Studio mode.
    e.set_target_mode("player".into());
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

    e.on_submit_flag(edit_handler(app, store, |list, name, value| {
        validate_name(name)?;
        validate_value(name, value)?;
        upsert(list, name, value);
        Ok(())
    }));
    let del = edit_handler(app, store, |list, name, _| {
        delete(list, name);
        Ok(())
    });
    e.on_delete_flag(move |name| {
        del(name, "".into());
    });
    let import = edit_handler(app, store, |list, text, _| {
        // a plain JSON object keeps the exact per-flag errors; anything else (FFM exports, base64, text) is read leniently
        let incoming = match parse_import(text) {
            Ok(l) => l,
            Err(_) => crate::flag_import::parse_any(text)?.active(),
        };
        for (n, v) in incoming {
            // same rules as Add, so every imported row can be edited later
            validate_name(&n).and_then(|_| validate_value(&n, &v)).map_err(|msg| format!("{n}: {msg}"))?;
            upsert(list, &n, &v);
        }
        Ok(())
    });
    e.on_import_json(move |text| import(text, "".into()));
    let weak = app.as_weak();
    e.on_export_json(move || weak.upgrade().map_or_else(Default::default, |a| to_json(&list_of(&a.global::<FlagEditor>())).into()));
    let weak = app.as_weak();
    let store_m = store.clone();
    e.on_export_merged(move || {
        weak.upgrade().map_or_else(Default::default, |a| {
            let list = list_of(&a.global::<FlagEditor>());
            let entries = crate::ffm_bridge::load_enabled_user_flags();
            let mode = crate::ffm_bridge::merge_mode(&store_m);
            export_merged_json(&list, &entries, mode).into()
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
        assert_eq!(names(&l), ["fflaga", "DFIntB", "FStringC"], "case-insensitive, last wins in place, blank names dropped");
        assert_eq!(l[0].1, "False");
        assert_eq!(l[1].1, "5");
        assert!(parse_import("[1,2]").is_err());
        assert!(parse_import("{broken").is_err());
        assert!(parse_import("").is_err());
        // metadata from a cache file is not a flag; bare FFM-style names are
        let mixed = r#"{"installed":"version-x","latest":"version-x","ts":"1","schema_version":"1","note":"n","EnablePowerTraceModule":"True","DFIntB":"2"}"#;
        assert_eq!(names(&parse_import(mixed).unwrap()), ["EnablePowerTraceModule", "DFIntB"]);
        assert!(has_non_flag_keys(mixed));
        assert!(!has_non_flag_keys(r#"{"FFlagA":"True","fflagb":"False"}"#));
        let built = fastflags::build_export(mixed);
        assert!(built.values().all(|(n, _)| n != "installed" && n != "note"), "metadata is never written for Roblox");
    }

    #[test]
    fn values_round_trip_typed() {
        let l: List = [("A", "true"), ("B", "922"), ("C", "True"), ("D", "1e5"), ("E", "\"q\""), ("F", "0.0.0.0"), ("G", "1.50"), ("H", "{\"a\":1}"), ("I", "[1]")]
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect();
        let v: Value = serde_json::from_str(&to_json(&l)).unwrap();
        assert_eq!(v["A"], true);
        assert_eq!(v["B"], 922);
        assert_eq!(v["C"], "True");
        assert_eq!(v["D"], "1e5", "kept as typed, not 100000.0");
        assert_eq!(v["E"], "q", "quoted text loses its quotes");
        assert_eq!(v["F"], "0.0.0.0");
        assert_eq!(v["G"], "1.50");
        assert_eq!(v["H"], "{\"a\":1}", "JSON-looking text stays a string");
        assert_eq!(v["I"], "[1]");
        assert_eq!(parse_import(&to_json(&l)).unwrap()[1].1, "922");
        // what Roblox receives matches the typed text
        let f = fastflags::build_export(&to_json(&l));
        assert_eq!(f["A"].1, "True");
        assert_eq!(f["B"].1, "922");
        assert_eq!(f["H"].1, "{\"a\":1}", "FString JSON config still reaches Roblox");
        assert_eq!(f["I"].1, "[1]");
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
        assert!(validate_value("DFFlagX", "1").is_err());
        assert!(validate_value("DFIntX", "-5").is_ok());
        assert!(validate_value("FIntX", "5.5").is_err());
        assert!(validate_value("FLogX", "abc").is_err());
        assert!(validate_value("FFloatX", "0.5").is_ok());
        assert!(validate_value("FStringX", "any text at all, no length cap").is_ok());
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
        assert_eq!(e.invoke_import_json("{\"FFlag Bad\": \"x\"}".into()), "FFlag Bad: A flag name has only letters, digits and _");
        assert_eq!(e.invoke_import_json("{\"DFIntB\": 5, \"FFlagC\": \"maybe\"}".into()), "FFlagC: This flag takes True or False");
        assert_eq!(app.get_flag_count(), 1, "a bad import changes nothing");
        assert_eq!(e.invoke_import_json("{\"DFIntB\": 5, \"fflaga\": false}".into()), "");
        assert_eq!(app.get_flag_count(), 2);
        e.set_search("dfint".into());
        e.invoke_search_changed();
        assert_eq!(e.get_rows().row_count(), 1);
        e.invoke_delete_flag("DFINTB".into());
        assert_eq!(app.get_flag_count(), 1);
        let v: Value = serde_json::from_str(&pending(&app).unwrap()).unwrap();
        assert_eq!(v, serde_json::json!({"fflaga": false}));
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
}
