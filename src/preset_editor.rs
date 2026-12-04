//! Flag Presets editor: create / edit your own presets (name, colour, which game, Auto-execute), edit their
//! flags one by one (on/off, value, delete), paste JSON, import, export.
//!
//! The merge helpers here (analyse: new / identical / conflicts, then apply per pick) are used by the
//! Merge tab in `preset_merge.rs`.
use crate::auto_presets::{self, SCOPE_CUSTOM, SCOPE_GLOBAL};
use crate::presets::{self, UserPreset};
use crate::settings::Settings;
use crate::{flag_editor, AppWindow, EditFlagRow, FlagEditor, PresetFlagsPrefs};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

pub const GLOBAL_LABEL: &str = "Global (every game)";
pub const CUSTOM_LABEL: &str = "Other game (by Place ID)";

type List = Vec<(String, String)>;

// ---- pure helpers (tested below) ----

/// Kind shown on each flag row, from the name prefix Roblox uses.
pub fn kind_of(name: &str) -> &'static str {
    let has = |ps: &[&str]| ps.iter().any(|p| name.starts_with(p));
    if has(&["FFlag", "DFFlag", "SFFlag", "SDFFlag"]) {
        "Bool"
    } else if has(&["FInt", "DFInt", "SFInt", "SDFInt", "FLog", "DFLog"]) {
        "Int"
    } else if has(&["FFloat", "DFFloat"]) {
        "Float"
    } else if has(&["FString", "DFString", "SFString"]) {
        "String"
    } else {
        "Other"
    }
}

/// Result of comparing an incoming flag set with the preset being edited.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergePlan {
    pub to_add: List,
    pub identical: usize,
    /// (name, mine, incoming)
    pub conflicts: Vec<(String, String, String)>,
}

fn same_value(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

pub fn analyze_merge(current: &List, incoming: &List) -> MergePlan {
    let mut plan = MergePlan::default();
    for (name, val) in incoming {
        match current.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
            None => flag_editor::upsert(&mut plan.to_add, name, val),
            Some((_, mine)) if same_value(mine, val) => plan.identical += 1,
            Some((_, mine)) => plan.conflicts.push((name.clone(), mine.clone(), val.clone())),
        }
    }
    plan
}

/// Applies `plan`: new flags are always added; a conflict takes the incoming value only when chosen.
/// Returns (added, replaced, kept).
pub fn apply_merge(current: &mut List, plan: &MergePlan, use_incoming: &dyn Fn(&str) -> bool) -> (usize, usize, usize) {
    for (n, v) in &plan.to_add {
        flag_editor::upsert(current, n, v);
    }
    let (mut replaced, mut kept) = (0, 0);
    for (n, _, incoming) in &plan.conflicts {
        if use_incoming(n) {
            flag_editor::upsert(current, n, incoming);
            replaced += 1;
        } else {
            kept += 1;
        }
    }
    (plan.to_add.len(), replaced, kept)
}

/// Checks a flag before it goes into a preset; returns the cleaned name.
pub fn check_flag(raw_name: &str, value: &str) -> Result<String, String> {
    let name = crate::fastflags::normalize_flag_name(raw_name);
    flag_editor::validate_name(&name)?;
    if presets::is_stripped_flag(&name) {
        return Err("That flag can't go in a preset (FPS and network send-rate flags are set elsewhere).".into());
    }
    flag_editor::validate_value(&name, value)?;
    Ok(name)
}

pub fn scope_label(scope: &str) -> String {
    let s = scope.trim();
    if s.is_empty() || s.eq_ignore_ascii_case(SCOPE_GLOBAL) || s.eq_ignore_ascii_case("allgame") {
        GLOBAL_LABEL.into()
    } else if s.eq_ignore_ascii_case(SCOPE_CUSTOM) {
        CUSTOM_LABEL.into()
    } else {
        auto_presets::catalog_name(s).unwrap_or_else(|| CUSTOM_LABEL.into())
    }
}

fn scope_from_label(label: &str) -> String {
    let trimmed = label.trim();
    if trimmed.is_empty() || trimmed == GLOBAL_LABEL {
        return SCOPE_GLOBAL.into();
    }
    presets::games()
        .into_iter()
        .find(|g| g.name == trimmed)
        .map_or_else(|| SCOPE_CUSTOM.into(), |g| g.tag)
}

fn scope_options() -> Vec<slint::SharedString> {
    let mut v = vec![GLOBAL_LABEL.into()];
    v.extend(presets::games().into_iter().filter(|g| g.tag != "allgame").map(|g| g.name.into()));
    v.push(CUSTOM_LABEL.into());
    v
}

pub fn color_hex(c: slint::Color) -> String {
    format!("#{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn new_id(name: &str) -> String {
    let slug: String =
        name.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    format!("user-{}-{}", slug.trim_matches('-'), unix_now())
}

// ---- UI state ----

#[derive(Default)]
struct EditorState {
    draft: Option<UserPreset>,
}

type Shared = Rc<RefCell<EditorState>>;

thread_local! {
    static ACTIVE_EDITOR: RefCell<Option<Shared>> = const { RefCell::new(None) };
}

/// Clears all flags and disabled entries from a draft preset; returns how many flags were removed.
pub fn clear_draft_flags(preset: &mut UserPreset) -> usize {
    let count = preset.flags.len();
    preset.flags.clear();
    preset.disabled.clear();
    count
}

fn set_msg(app: &AppWindow, text: &str, error: bool) {
    let p = app.global::<PresetFlagsPrefs>();
    p.set_edit_msg(text.into());
    p.set_edit_msg_error(error);
}

/// Copies the draft's flags into the visible rows (search applied) and the counters.
fn show_rows(app: &AppWindow, d: &UserPreset) {
    let p = app.global::<PresetFlagsPrefs>();
    let q = p.get_edit_search().to_lowercase();
    let rows: Vec<EditFlagRow> = d
        .flags
        .iter()
        .filter(|(n, v)| q.is_empty() || n.to_lowercase().contains(&q) || v.to_lowercase().contains(&q))
        .map(|(n, v)| EditFlagRow {
            name: n.as_str().into(),
            value: v.as_str().into(),
            kind: kind_of(n).into(),
            enabled: !d.disabled.iter().any(|x| x.eq_ignore_ascii_case(n)),
        })
        .collect();
    p.set_edit_rows(ModelRc::from(Rc::new(VecModel::from(rows))));
    p.set_edit_total(d.flags.len() as i32);
    p.set_edit_on(d.active_flags().len() as i32);
}

/// Reads the name / colour / game / Auto-execute fields from the UI into the draft.
fn pull_meta(app: &AppWindow, d: &mut UserPreset) {
    let p = app.global::<PresetFlagsPrefs>();
    d.name = p.get_edit_name().trim().to_owned();
    d.color = color_hex(p.get_edit_color());
    d.scope = scope_from_label(&p.get_edit_scope());
    d.place_ids = p.get_edit_place_ids().trim().to_owned();
    d.auto_run = p.get_edit_auto_run();
}

fn save_current_draft_to(app: &AppWindow, st: &Shared, store: &Settings, path: &std::path::Path) -> bool {
    let mut s = st.borrow_mut();
    let Some(d) = s.draft.as_mut() else { return true };
    pull_meta(app, d);
    if d.name.is_empty() {
        set_msg(app, "Give the preset a name first.", true);
        return false;
    }
    if d.scope == SCOPE_CUSTOM && auto_presets::parse_place_ids(&d.place_ids).is_empty() {
        set_msg(
            app,
            "\"Other game\" needs at least one Place ID (the number in the game's Roblox link).",
            true,
        );
        return false;
    }
    if d.id.is_empty() {
        d.id = new_id(&d.name);
    }
    match presets::save_user_preset(path, d.clone()) {
        Ok(list) => {
            if let Some(saved) = list.into_iter().find(|p| p.id.eq_ignore_ascii_case(&d.id)) {
                *d = saved;
            }
            let p = app.global::<PresetFlagsPrefs>();
            p.set_edit_id(d.id.as_str().into());
            p.set_edit_is_new(false);
            p.set_edit_dirty(false);
            p.set_edit_confirm_clear(false);
            show_rows(app, d);
            let note = if d.auto_run {
                " Auto-execute is ON: it applies on your next launch."
            } else {
                ""
            };
            set_msg(app, &format!("Saved '{}'.{note}", d.name), false);
            drop(s);
            presets::refresh_user_and_ffm_presets(app, store);
            flag_editor::refresh_count(app, store);
            if !cfg!(test) {
                let _ = crate::ffm_bridge::maybe_prompt_conflict(app, store, "Flag Presets");
            }
            true
        }
        Err(e) => {
            set_msg(app, &e, true);
            false
        }
    }
}

fn save_current_draft(app: &AppWindow, st: &Shared, store: &Settings) -> bool {
    save_current_draft_to(app, st, store, &presets::user_presets_path())
}

pub fn save_active_draft_if_dirty_to(app: &AppWindow, store: &Settings, path: &std::path::Path) -> bool {
    let p = app.global::<PresetFlagsPrefs>();
    if p.get_edit_id().is_empty() || !p.get_edit_dirty() {
        return true;
    }
    let st = ACTIVE_EDITOR.with(|slot| slot.borrow().clone());
    match st {
        Some(st) => save_current_draft_to(app, &st, store, path),
        None => true,
    }
}

/// Saves the open Preset Editor draft if it has unsaved changes; clears `edit-dirty` on success.
pub fn save_active_draft_if_dirty(app: &AppWindow, store: &Settings) -> bool {
    save_active_draft_if_dirty_to(app, store, &presets::user_presets_path())
}

fn open_editor(app: &AppWindow, st: &Shared, preset: UserPreset, is_new: bool) {
    let p = app.global::<PresetFlagsPrefs>();
    p.set_scope_options(ModelRc::from(Rc::new(VecModel::from(scope_options()))));
    p.set_edit_id(if preset.id.is_empty() { "new".into() } else { preset.id.as_str().into() });
    p.set_edit_is_new(is_new);
    p.set_edit_name(preset.name.as_str().into());
    p.set_edit_color(crate::splash::slint_color(&preset.color, "#00d4aa"));
    p.set_edit_scope(scope_label(&preset.scope).into());
    p.set_edit_place_ids(preset.place_ids.as_str().into());
    p.set_edit_auto_run(preset.auto_run);
    p.set_edit_search("".into());
    p.set_edit_new_name("".into());
    p.set_edit_new_value("".into());
    p.set_edit_panel("".into());
    p.set_edit_confirm_clear(false);
    p.set_edit_dirty(is_new);
    set_msg(app, "", false);
    show_rows(app, &preset);
    st.borrow_mut().draft = Some(preset);
}

/// Runs `f` on the draft, then refreshes the rows and marks it unsaved.
fn edit(app: &AppWindow, st: &Shared, f: impl FnOnce(&mut UserPreset) -> Result<String, String>) {
    let mut s = st.borrow_mut();
    let Some(d) = s.draft.as_mut() else { return };
    match f(d) {
        Ok(msg) => {
            show_rows(app, d);
            app.global::<PresetFlagsPrefs>().set_edit_dirty(true);
            set_msg(app, &msg, false);
        }
        Err(e) => set_msg(app, &e, true),
    }
}

/// Adds everything `imported` found to the draft (blocked / invalid flags skipped, switched-off FFM
/// flags kept but off) and says what happened in plain words.
fn add_imported(d: &mut UserPreset, imported: &crate::flag_import::Imported, verb: &str) -> String {
    let (mut added, mut blocked) = (0, 0);
    for (n, v) in &imported.flags {
        match check_flag(n, v) {
            Ok(name) => {
                flag_editor::upsert(&mut d.flags, &name, v);
                d.disabled.retain(|x| !x.eq_ignore_ascii_case(&name));
                if imported.disabled.iter().any(|x| x.eq_ignore_ascii_case(&name)) {
                    d.disabled.push(name);
                }
                added += 1;
            }
            Err(_) => blocked += 1,
        }
    }
    let mut msg = format!("{verb} {added} flags ({}).", imported.format);
    let off = imported.disabled.len();
    if off > 0 {
        msg.push_str(&format!(" {off} were off in the source and stay off."));
    }
    if blocked + imported.skipped > 0 {
        msg.push_str(&format!(" {} skipped (unreadable, blocked FPS / send-rate, or bad value).", blocked + imported.skipped));
    }
    if imported.guessed_prefix > 0 {
        msg.push_str(&format!(" {} had no FFlag/FInt prefix, so one was added from their type.", imported.guessed_prefix));
    }
    msg.push_str(" Same-name flags were replaced. Press Save to keep it.");
    msg
}

pub fn wire(app: &AppWindow, store: &Arc<Settings>) {
    let st: Shared = Rc::default();
    ACTIVE_EDITOR.with(|slot| *slot.borrow_mut() = Some(st.clone()));
    let p = app.global::<PresetFlagsPrefs>();
    p.set_scope_options(ModelRc::from(Rc::new(VecModel::from(scope_options()))));
    // Dev aid: MUTTSTRAP_DEV_PRESET_TAB=0|1|2 opens that Flag Presets tab (2 = Imported, scanned now) for snapshots.
    if let Some(tab) = std::env::var("MUTTSTRAP_DEV_PRESET_TAB").ok().and_then(|s| s.parse::<i32>().ok()) {
        p.set_list_tab(tab);
        if tab == 2 {
            crate::imported_sets::show(app, crate::imported_sets::collect());
        }
    }

    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_new_preset(move |scope| {
            let Some(app) = weak.upgrade() else { return };
            let game = auto_presets::catalog_name(&scope);
            let preset = UserPreset {
                name: game.map_or_else(|| "My Global Preset".into(), |g| format!("My {g} Preset")),
                color: "#00d4aa".into(),
                source: "user".into(),
                created_at: unix_now(),
                scope: if scope.is_empty() { SCOPE_GLOBAL.into() } else { scope.to_string() },
                ..Default::default()
            };
            open_editor(&app, &st, preset, true);
            set_msg(&app, "New preset: add flags below, paste JSON, or merge a preset in. Then Save.", false);
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_new_from_current(move || {
            let Some(app) = weak.upgrade() else { return };
            let all = app.global::<FlagEditor>().get_all();
            let flags: List = all
                .iter()
                .filter_map(|r| check_flag(&r.name, &r.value).ok().map(|n| (n, r.value.to_string())))
                .collect();
            let count = flags.len();
            let preset = UserPreset {
                name: "My current flags".into(),
                color: "#335fff".into(),
                source: "user".into(),
                created_at: unix_now(),
                scope: SCOPE_GLOBAL.into(),
                flags,
                ..Default::default()
            };
            open_editor(&app, &st, preset, true);
            set_msg(&app, &format!("Copied {count} flags from your FastFlag Editor. Name it, pick a game if you want, then Save."), false);
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_edit_preset(move |id| {
            let Some(app) = weak.upgrade() else { return };
            match presets::load_user_presets(&presets::user_presets_path()).into_iter().find(|p| p.id == id.as_str()) {
                Some(preset) => open_editor(&app, &st, preset, false),
                None => app.global::<PresetFlagsPrefs>().set_status("That preset no longer exists.".into()),
            }
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_customize_bundled(move |preset_id| {
            let Some(app) = weak.upgrade() else { return };
            let Some(entry) = presets::catalog_entries().into_iter().find(|e| e.preset_id == preset_id.as_str()) else {
                return;
            };
            let flags = presets::raw_preset_json(&entry.preset_id).and_then(|j| presets::sanitize_preset(j).ok());
            let preset = UserPreset {
                name: format!("My {}", entry.preset_id),
                color: "#00d4aa".into(),
                source: "bundled_copy".into(),
                created_at: unix_now(),
                flags: flags.unwrap_or_default(),
                scope: if entry.game_tag == "allgame" { SCOPE_GLOBAL.into() } else { entry.game_tag.clone() },
                ..Default::default()
            };
            open_editor(&app, &st, preset, true);
            set_msg(&app, "Copied the built-in preset. Change anything you like, then Save.", false);
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_close_editor(move || {
            if let Some(app) = weak.upgrade() {
                let p = app.global::<PresetFlagsPrefs>();
                p.set_edit_id("".into());
                p.set_edit_dirty(false);
                p.set_edit_confirm_clear(false);
                st.borrow_mut().draft = None;
            }
        });
    }
    {
        let (weak, st, store) = (app.as_weak(), st.clone(), store.clone());
        p.on_save_editor(move || {
            let Some(app) = weak.upgrade() else { return };
            let _ = save_current_draft(&app, &st, &store);
        });
    }
    {
        let (weak, st, store) = (app.as_weak(), st.clone(), store.clone());
        p.on_delete_editor(move || {
            let Some(app) = weak.upgrade() else { return };
            let id = st.borrow().draft.as_ref().map(|d| d.id.clone()).unwrap_or_default();
            if !id.is_empty() {
                if let Err(e) = presets::delete_user_preset(&presets::user_presets_path(), &id) {
                    set_msg(&app, &e, true);
                    return;
                }
            }
            st.borrow_mut().draft = None;
            let p = app.global::<PresetFlagsPrefs>();
            p.set_edit_id("".into());
            p.set_edit_dirty(false);
            p.set_edit_confirm_clear(false);
            p.set_status("Preset deleted.".into());
            p.set_status_error(false);
            presets::refresh_user_and_ffm_presets(&app, &store);
            flag_editor::refresh_count(&app, &store);
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_export_editor(move || {
            let Some(app) = weak.upgrade() else { return };
            let Some(mut d) = st.borrow().draft.clone() else { return };
            pull_meta(&app, &mut d);
            let json = flag_editor::to_json(&d.active_flags());
            let copied = crate::win::tray::copy_clipboard_text(&json);
            let file_name = format!("{}.json", d.name.replace(|c: char| !c.is_alphanumeric() && c != ' ', "_"));
            let saved = crate::win::file_dialog::save_file("Export preset flags", "JSON (*.json)\0*.json\0", &file_name, "json");
            let msg = match saved {
                Some(path) => match crate::settings::write_atomic(std::path::Path::new(&path), json.as_bytes()) {
                    Ok(()) => format!("Exported {} flags to {path}{}", d.active_flags().len(), if copied { " and copied them." } else { "." }),
                    Err(e) => format!("Could not write the file: {e}"),
                },
                None if copied => "Copied the flags as JSON. Paste them anywhere (FFM, Bloxstrap, Discord).".into(),
                None => "Export cancelled.".into(),
            };
            set_msg(&app, &msg, false);
        });
    }
    {
        let weak = app.as_weak();
        p.on_refresh_imported(move || {
            if let Some(app) = weak.upgrade() {
                crate::imported_sets::refresh(&app);
            }
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_open_imported(move |idx| {
            let Some(app) = weak.upgrade() else { return };
            let Some(set) = crate::imported_sets::get(idx) else { return };
            let flags: List = set.flags.iter().filter_map(|(n, v)| check_flag(n, v).ok().map(|n| (n, v.clone()))).collect();
            let skipped = set.flags.len() - flags.len();
            let preset = UserPreset {
                name: set.label.clone(),
                color: if set.source == "FFM" { "#06b6d4".into() } else { "#f59e0b".into() },
                source: format!("import:{}", set.source),
                created_at: unix_now(),
                scope: SCOPE_GLOBAL.into(),
                flags,
                ..Default::default()
            };
            open_editor(&app, &st, preset, true);
            let extra = if skipped > 0 { format!(" {skipped} blocked or invalid flags were left out.") } else { String::new() };
            set_msg(&app, &format!("Copied from {}. Rename it, pick a game if you want, then Save.{extra}", set.source), false);
        });
    }
    {
        let (weak, store) = (app.as_weak(), store.clone());
        p.on_autorun_imported(move |idx| {
            let Some(app) = weak.upgrade() else { return };
            let Some(set) = crate::imported_sets::get(idx) else { return };
            let preset = UserPreset {
                id: new_id(&set.label),
                name: set.label.clone(),
                color: if set.source == "FFM" { "#06b6d4".into() } else { "#f59e0b".into() },
                source: format!("import:{}", set.source),
                created_at: unix_now(),
                scope: SCOPE_GLOBAL.into(),
                auto_run: true,
                flags: set.flags.iter().filter_map(|(n, v)| check_flag(n, v).ok().map(|n| (n, v.clone()))).collect(),
                ..Default::default()
            };
            let p = app.global::<PresetFlagsPrefs>();
            match presets::save_user_preset(&presets::user_presets_path(), preset) {
                Ok(_) => {
                    p.set_status(format!("'{}' is now a preset with Auto-execute ON. It applies on your next launch.", set.label).into());
                    p.set_status_error(false);
                    p.set_list_tab(0);
                }
                Err(e) => {
                    p.set_status(e.into());
                    p.set_status_error(true);
                }
            }
            presets::refresh_user_and_ffm_presets(&app, &store);
            flag_editor::refresh_count(&app, &store);
            if !cfg!(test) {
                let _ = crate::ffm_bridge::maybe_prompt_conflict(&app, &store, "Flag Presets");
            }
        });
    }
    {
        let (weak, store) = (app.as_weak(), store.clone());
        p.on_set_auto_run(move |id, on| {
            let Some(app) = weak.upgrade() else { return };
            let path = presets::user_presets_path();
            let Some(mut preset) = presets::load_user_presets(&path).into_iter().find(|p| p.id == id.as_str()) else {
                return;
            };
            preset.auto_run = on;
            if on {
                preset.hidden = false;
            }
            let name = preset.name.clone();
            let p = app.global::<PresetFlagsPrefs>();
            match presets::save_user_preset(&path, preset) {
                Ok(_) => {
                    p.set_status(
                        if on {
                            format!("Auto-execute ON for '{name}'. It applies on your next launch.")
                        } else {
                            format!("Auto-execute OFF for '{name}'.")
                        }
                        .into(),
                    );
                    p.set_status_error(false);
                }
                Err(e) => {
                    p.set_status(e.into());
                    p.set_status_error(true);
                }
            }
            presets::refresh_user_and_ffm_presets(&app, &store);
            flag_editor::refresh_count(&app, &store);
            if on && !cfg!(test) {
                let _ = crate::ffm_bridge::maybe_prompt_conflict(&app, &store, "Flag Presets");
            }
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_edit_search_changed(move || {
            let Some(app) = weak.upgrade() else { return };
            if let Some(d) = st.borrow().draft.as_ref() {
                show_rows(&app, d);
            }
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_edit_meta_changed(move || {
            if let Some(app) = weak.upgrade() {
                app.global::<PresetFlagsPrefs>().set_edit_dirty(true);
                if let Some(d) = st.borrow_mut().draft.as_mut() {
                    pull_meta(&app, d);
                }
            }
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_edit_add_flag(move || {
            let Some(app) = weak.upgrade() else { return };
            let p = app.global::<PresetFlagsPrefs>();
            let (raw, val) = (p.get_edit_new_name().to_string(), p.get_edit_new_value().trim().to_owned());
            edit(&app, &st, |d| {
                let name = check_flag(&raw, &val)?;
                let existed = d.flags.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name));
                flag_editor::upsert(&mut d.flags, &name, &val);
                Ok(if existed { format!("Updated {name}.") } else { format!("Added {name}.") })
            });
            if !p.get_edit_msg_error() {
                p.set_edit_new_name("".into());
                p.set_edit_new_value("".into());
            }
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_edit_set_value(move |name, value| {
            let Some(app) = weak.upgrade() else { return };
            edit(&app, &st, |d| {
                let v = value.trim().to_owned();
                flag_editor::validate_value(&name, &v)?;
                flag_editor::upsert(&mut d.flags, &name, &v);
                Ok(format!("{name} = {v}"))
            });
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_edit_toggle_flag(move |name, on| {
            let Some(app) = weak.upgrade() else { return };
            edit(&app, &st, |d| {
                d.disabled.retain(|x| !x.eq_ignore_ascii_case(&name));
                if !on {
                    d.disabled.push(name.to_string());
                }
                Ok(String::new())
            });
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_edit_remove_flag(move |name| {
            let Some(app) = weak.upgrade() else { return };
            edit(&app, &st, |d| {
                flag_editor::delete(&mut d.flags, &name);
                d.disabled.retain(|x| !x.eq_ignore_ascii_case(&name));
                Ok(format!("Removed {name}."))
            });
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_edit_clear_all(move || {
            let Some(app) = weak.upgrade() else { return };
            app.global::<PresetFlagsPrefs>().set_edit_confirm_clear(false);
            edit(&app, &st, |d| {
                let count = clear_draft_flags(d);
                Ok(format!("Cleared {count} flags from draft. Press Save to keep changes."))
            });
        });
    }
    {
        let weak = app.as_weak();
        p.on_open_panel(move |which| {
            let Some(app) = weak.upgrade() else { return };
            let p = app.global::<PresetFlagsPrefs>();
            let next = if p.get_edit_panel() == which { "".into() } else { which.clone() };
            p.set_edit_panel(next);
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_paste_apply(move || {
            let Some(app) = weak.upgrade() else { return };
            let text = app.global::<PresetFlagsPrefs>().get_paste_text().to_string();
            edit(&app, &st, |d| {
                let imported = crate::flag_import::parse_any(&text)?;
                Ok(add_imported(d, &imported, "Pasted"))
            });
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_import_file(move || {
            let Some(app) = weak.upgrade() else { return };
            let Some(path) = crate::win::file_dialog::pick_file(
                "Import flags",
                "Flag files (*.json;*.txt;*.b64;*.ffm)\0*.json;*.txt;*.b64;*.ffm\0All files (*.*)\0*.*\0",
            ) else {
                return;
            };
            let text = match std::fs::read(&path) {
                Ok(bytes) if bytes.len() <= 4 * 1024 * 1024 => String::from_utf8_lossy(&bytes).into_owned(),
                Ok(_) => return set_msg(&app, "That file is too big to be a flag list (over 4 MB).", true),
                Err(e) => return set_msg(&app, &format!("Cannot read that file: {e}"), true),
            };
            let p = app.global::<PresetFlagsPrefs>();
            let mut new_name = None;
            edit(&app, &st, |d| {
                let imported = crate::flag_import::parse_any(&text)?;
                // a brand-new preset takes the imported preset's name
                if p.get_edit_is_new() {
                    new_name = imported.name.clone();
                }
                Ok(add_imported(d, &imported, "Imported"))
            });
            if let Some(name) = new_name {
                p.set_edit_name(name.as_str().into());
                if let Some(d) = st.borrow_mut().draft.as_mut() {
                    d.name = name;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(v: &[(&str, &str)]) -> List {
        v.iter().map(|(a, b)| ((*a).into(), (*b).into())).collect()
    }

    #[test]
    fn merge_finds_new_identical_and_conflicts_and_keeps_mine_by_default() {
        let mut mine = l(&[("FFlagA", "True"), ("DFIntB", "1"), ("DFIntC", "5")]);
        let incoming = l(&[("fflaga", "true"), ("DFIntB", "2"), ("FFlagNew", "False")]);
        let plan = analyze_merge(&mine, &incoming);
        assert_eq!(plan.identical, 1, "same value ignoring case is identical");
        assert_eq!(plan.to_add, l(&[("FFlagNew", "False")]));
        assert_eq!(plan.conflicts, vec![("DFIntB".into(), "1".into(), "2".into())]);
        let (a, r, k) = apply_merge(&mut mine, &plan, &|_| false);
        assert_eq!((a, r, k), (1, 0, 1));
        assert!(mine.contains(&("DFIntB".into(), "1".into())));
        let (_, r, _) = apply_merge(&mut mine, &plan, &|n| n == "DFIntB");
        assert_eq!(r, 1);
        assert!(mine.contains(&("DFIntB".into(), "2".into())));
        assert!(mine.contains(&("DFIntC".into(), "5".into())), "flags not in the incoming set stay");
    }

    #[test]
    fn flag_checks_and_kinds() {
        assert_eq!(kind_of("FFlagX"), "Bool");
        assert_eq!(kind_of("DFIntX"), "Int");
        assert_eq!(kind_of("FFloatX"), "Float");
        assert_eq!(kind_of("FStringX"), "String");
        assert!(check_flag("DFIntTaskSchedulerTargetFps", "999").is_err(), "FPS flags are blocked in presets");
        assert!(check_flag("FFlagX", "maybe").is_err());
        assert_eq!(check_flag(" FFlagX ", "True").unwrap(), "FFlagX");
        assert_eq!(scope_label("global"), GLOBAL_LABEL);
        assert_eq!(scope_label("custom"), CUSTOM_LABEL);
        assert_eq!(scope_from_label(GLOBAL_LABEL), "global");
        assert_eq!(scope_from_label(""), "global");
        assert_eq!(color_hex(slint::Color::from_rgb_u8(0, 212, 170)), "#00d4aa");
    }

    #[test]
    fn clear_draft_flags_and_save_active_draft_if_dirty_clears_unsaved() {
        let mut p = UserPreset {
            id: "draft-1".into(),
            name: "Draft".into(),
            flags: l(&[("FFlagA", "True"), ("DFIntB", "2")]),
            disabled: vec!["FFlagA".into()],
            ..Default::default()
        };
        assert_eq!(clear_draft_flags(&mut p), 2);
        assert!(p.flags.is_empty());
        assert!(p.disabled.is_empty());

        let dir = std::env::temp_dir().join(format!("muttstrap-pe-dirty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let presets_path = dir.join("user-presets.json");

        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let store = std::sync::Arc::new(Settings::open(dir.join("settings.json")));
        assert!(save_active_draft_if_dirty_to(&app, &store, &presets_path), "clean/closed editor returns true");

        wire(&app, &store);
        let prefs = app.global::<PresetFlagsPrefs>();
        prefs.invoke_new_preset("global".into());
        assert!(prefs.get_edit_dirty());
        prefs.set_edit_name("AutoExec Test".into());
        prefs.set_edit_auto_run(true);
        prefs.invoke_edit_meta_changed();
        assert!(prefs.get_edit_dirty());

        assert!(save_active_draft_if_dirty_to(&app, &store, &presets_path));
        assert!(!prefs.get_edit_dirty(), "save_active_draft_if_dirty must clear UNSAVED");
        let saved = presets::load_user_presets(&presets_path);
        assert_eq!(saved.len(), 1);
        assert!(saved[0].auto_run);

        // Toggling only Auto-execute marks dirty again and subsequent dirty save clears it.
        prefs.set_edit_auto_run(false);
        prefs.invoke_edit_meta_changed();
        assert!(prefs.get_edit_dirty());
        assert!(save_active_draft_if_dirty_to(&app, &store, &presets_path));
        assert!(!prefs.get_edit_dirty());
        let saved2 = presets::load_user_presets(&presets_path);
        assert!(!saved2[0].auto_run);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
