//! User-made macros on the Macro page: name, card colour, card picture and any number of actions
//! (hotkey + script + mode). Saved inside macros.json; Export writes everything except the picture.
//! The engine side (hotkeys, Once / Hold / Toggle loops) lives in src/macro_engine.rs.
use crate::macro_engine::{self, MacroConfig};
use crate::{AppWindow, CustomActionRow, CustomMacroCard, MacroState};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

/// First card index used by custom macros (0..=3 are the built-in games).
pub const FIRST_CUSTOM_INDEX: usize = macro_engine::GAME_IDS.len();
pub const MODES: [&str; 3] = ["Once", "Hold", "Toggle"];
const MAX_IMAGE_BYTES: u64 = 4 * 1024 * 1024;
const EXPORT_KIND: &str = "muttstrap-macro";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CustomAction {
    pub id: String,
    pub name: String,
    pub hotkey: String,
    /// "Once" (run on each press), "Hold" (repeat while held), "Toggle" (press to start/stop looping)
    pub mode: String,
    pub script: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CustomMacro {
    pub id: String,
    pub name: String,
    pub color: String,
    /// stored copy of the card picture (never exported)
    pub image: String,
    pub actions: Vec<CustomAction>,
}

/// What Export writes: the macro without its picture, tagged so Import can recognise it.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportFile {
    kind: String,
    version: u32,
    #[serde(rename = "macro")]
    mac: CustomMacro,
}

pub fn normalize_mode(raw: &str) -> &'static str {
    MODES.iter().find(|m| m.eq_ignore_ascii_case(raw.trim())).copied().unwrap_or(MODES[0])
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn slug(name: &str) -> String {
    let s: String = name.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    s.trim_matches('-').chars().take(24).collect()
}

pub fn new_macro_id(name: &str, taken: &[CustomMacro]) -> String {
    let base = format!("custom-{}-{}", slug(name), unix_now());
    let mut id = base.clone();
    let mut n = 2;
    while taken.iter().any(|m| m.id == id) {
        id = format!("{base}-{n}");
        n += 1;
    }
    id
}

/// Checks one action: a keyboard hotkey and a script the engine can run.
pub fn validate_action(a: &CustomAction) -> Result<(), String> {
    if a.hotkey.trim().is_empty() {
        return Err("Set a hotkey (for example F, Q, F6 or Ctrl+E).".into());
    }
    match macro_engine::parse_hotkey(&a.hotkey) {
        Some(h) if !macro_engine::is_mouse_vk(h.vk) => {}
        Some(_) => return Err("Hotkeys must be keyboard keys (mouse buttons are not allowed).".into()),
        None => return Err(format!("'{}' is not a key Muttstrap knows. Try F, Q, F6, Space or Ctrl+E.", a.hotkey.trim())),
    }
    let ops = macro_engine::parse_script(&a.script)?;
    if ops.is_empty() {
        return Err("The script is empty. Example: tq,40 w60 te".into());
    }
    Ok(())
}

/// JSON for Export (no picture).
pub fn export_json(m: &CustomMacro) -> String {
    let mut mac = m.clone();
    mac.image.clear();
    serde_json::to_string_pretty(&ExportFile { kind: EXPORT_KIND.into(), version: 1, mac }).unwrap_or_default()
}

/// Reads an exported macro (or a bare macro object); gives it a fresh id and drops any picture path.
pub fn import_json(text: &str, taken: &[CustomMacro]) -> Result<CustomMacro, String> {
    let text = text.trim().trim_start_matches('\u{feff}');
    let mut m = serde_json::from_str::<ExportFile>(text)
        .map(|f| f.mac)
        .or_else(|_| serde_json::from_str::<CustomMacro>(text))
        .map_err(|_| "That file is not a Muttstrap macro export.".to_string())?;
    m.name = m.name.trim().chars().take(40).collect();
    if m.name.is_empty() {
        m.name = "Imported macro".into();
    }
    m.image.clear();
    m.id = new_macro_id(&m.name, taken);
    for (i, a) in m.actions.iter_mut().enumerate() {
        a.mode = normalize_mode(&a.mode).into();
        if a.id.trim().is_empty() {
            a.id = format!("a{i}");
        }
    }
    m.actions.retain(|a| macro_engine::parse_script(&a.script).is_ok());
    Ok(m)
}

fn image_dir() -> PathBuf {
    crate::settings::app_dir().join("macro-images")
}

/// Validates a PNG/JPG/WEBP and copies it into %APPDATA%\Muttstrap\macro-images; returns the stored path.
pub fn import_image(src: &Path, macro_id: &str) -> Result<PathBuf, String> {
    let ext = src.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).unwrap_or_default();
    let ext = match ext.as_str() {
        "png" => "png",
        "jpg" | "jpeg" => "jpg",
        "webp" => "webp",
        _ => return Err("The picture must be a PNG, JPG or WEBP image.".into()),
    };
    let size = std::fs::metadata(src).map_err(|e| format!("Cannot read the picture: {e}"))?.len();
    if size > MAX_IMAGE_BYTES {
        return Err("The picture must be smaller than 4 MB.".into());
    }
    let bytes = std::fs::read(src).map_err(|e| format!("Cannot read the picture: {e}"))?;
    image::load_from_memory(&bytes).map_err(|_| "That file is not a readable image.".to_owned())?;
    let dest = image_dir().join(format!("{macro_id}.{ext}"));
    crate::settings::write_atomic(&dest, &bytes).map_err(|e| format!("Cannot save the picture: {e}"))?;
    Ok(dest)
}

fn load_image(path: &str) -> Option<slint::Image> {
    let p = Path::new(path.trim());
    (!path.trim().is_empty() && p.is_file()).then(|| slint::Image::load_from_path(p).ok()).flatten()
}

// ---- UI ----

type State = Arc<Mutex<MacroConfig>>;

fn selected_custom(app: &AppWindow) -> Option<usize> {
    let idx = app.global::<MacroState>().get_selected_game();
    (idx >= FIRST_CUSTOM_INDEX as i32).then(|| idx as usize - FIRST_CUSTOM_INDEX)
}

/// Pushes the custom cards and the selected macro's editor fields to the UI.
pub fn show(app: &AppWindow, cfg: &MacroConfig) {
    let ui = app.global::<MacroState>();
    let cards: Vec<CustomMacroCard> = cfg
        .custom_macros
        .iter()
        .map(|m| {
            let img = load_image(&m.image);
            CustomMacroCard {
                id: m.id.as_str().into(),
                name: m.name.as_str().into(),
                color: crate::splash::slint_color(&m.color, "#00bcff"),
                has_image: img.is_some(),
                image: img.unwrap_or_default(),
                letter: m.name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "M".into()).into(),
                action_count: m.actions.len() as i32,
            }
        })
        .collect();
    ui.set_customs(ModelRc::from(Rc::new(VecModel::from(cards))));
    let Some(m) = selected_custom(app).and_then(|i| cfg.custom_macros.get(i)) else { return };
    ui.set_c_name(m.name.as_str().into());
    ui.set_c_color(crate::splash::slint_color(&m.color, "#00bcff"));
    ui.set_c_has_image(load_image(&m.image).is_some());
    let rows: Vec<CustomActionRow> = m
        .actions
        .iter()
        .map(|a| CustomActionRow {
            id: a.id.as_str().into(),
            name: a.name.as_str().into(),
            hotkey: a.hotkey.as_str().into(),
            mode: normalize_mode(&a.mode).into(),
            script: a.script.as_str().into(),
        })
        .collect();
    ui.set_c_actions(ModelRc::from(Rc::new(VecModel::from(rows))));
}

fn say(app: &AppWindow, text: &str, error: bool) {
    let ui = app.global::<MacroState>();
    ui.set_status_text(text.into());
    ui.set_status_error(error);
}

/// Saves `cfg`, restarts the engine when the edited macro is the active one, and refreshes the UI.
fn commit(app: &AppWindow, st: &State, cfg: MacroConfig, ok_msg: &str) {
    if let Err(e) = macro_engine::save_config(&macro_engine::config_path(), &cfg) {
        say(app, &e, true);
        return;
    }
    *st.lock().unwrap_or_else(|p| p.into_inner()) = cfg.clone();
    show(app, &cfg);
    if cfg.active_game.starts_with("custom-") {
        if let Err(e) = macro_engine::start_with_config(&cfg) {
            say(app, &e, true);
            return;
        }
    }
    say(app, ok_msg, false);
}

/// Runs `f` on the selected custom macro inside a copy of the config, then commits it.
fn edit_selected(app: &AppWindow, st: &State, f: impl FnOnce(&mut CustomMacro) -> Result<String, String>) {
    let Some(i) = selected_custom(app) else { return };
    let mut cfg = st.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let Some(m) = cfg.custom_macros.get_mut(i) else { return };
    match f(m) {
        Ok(msg) => commit(app, st, cfg, &msg),
        Err(e) => say(app, &e, true),
    }
}

pub fn wire(app: &AppWindow, st: State) {
    show(app, &st.lock().unwrap_or_else(|p| p.into_inner()));
    let ui = app.global::<MacroState>();

    {
        let (weak, st) = (app.as_weak(), st.clone());
        ui.on_create_custom(move || {
            let Some(app) = weak.upgrade() else { return };
            let mut cfg = st.lock().unwrap_or_else(|p| p.into_inner()).clone();
            let name = format!("My Macro {}", cfg.custom_macros.len() + 1);
            let m = CustomMacro {
                id: new_macro_id(&name, &cfg.custom_macros),
                name,
                color: "#00bcff".into(),
                image: String::new(),
                actions: vec![CustomAction {
                    id: "a0".into(),
                    name: "Double tap E".into(),
                    hotkey: String::new(),
                    mode: "Once".into(),
                    script: "te,30 w60 te,30".into(),
                }],
            };
            cfg.custom_macros.push(m);
            let idx = (FIRST_CUSTOM_INDEX + cfg.custom_macros.len() - 1) as i32;
            app.global::<MacroState>().set_selected_game(idx);
            commit(&app, &st, cfg, "New macro made. Rename it, pick a colour and picture, set a hotkey for its action, then turn it ON.");
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        ui.on_save_custom_meta(move || {
            let Some(app) = weak.upgrade() else { return };
            let ui = app.global::<MacroState>();
            let (name, color) = (ui.get_c_name().trim().to_owned(), crate::preset_editor::color_hex(ui.get_c_color()));
            edit_selected(&app, &st, |m| {
                if name.is_empty() {
                    return Err("Give the macro a name.".into());
                }
                m.name = name.chars().take(40).collect();
                m.color = color;
                Ok(format!("Saved '{}'.", m.name))
            });
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        ui.on_pick_custom_image(move || {
            let Some(app) = weak.upgrade() else { return };
            let Some(path) = crate::win::file_dialog::pick_file("Pick a card picture", "Images (*.png;*.jpg;*.jpeg;*.webp)\0*.png;*.jpg;*.jpeg;*.webp\0") else {
                return;
            };
            edit_selected(&app, &st, |m| {
                let dest = import_image(Path::new(&path), &m.id)?;
                m.image = dest.to_string_lossy().into_owned();
                Ok("Picture set.".into())
            });
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        ui.on_clear_custom_image(move || {
            let Some(app) = weak.upgrade() else { return };
            edit_selected(&app, &st, |m| {
                if !m.image.is_empty() {
                    let _ = std::fs::remove_file(&m.image);
                }
                m.image.clear();
                Ok("Picture removed.".into())
            });
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        ui.on_add_custom_action(move |name, hotkey, mode, script| {
            let Some(app) = weak.upgrade() else { return };
            let a = CustomAction {
                id: format!("a{}", unix_now()),
                name: if name.trim().is_empty() { "Action".into() } else { name.trim().to_owned() },
                hotkey: hotkey.trim().to_owned(),
                mode: normalize_mode(&mode).into(),
                script: script.trim().to_owned(),
            };
            edit_selected(&app, &st, |m| {
                validate_action(&a)?;
                if m.actions.iter().any(|x| x.hotkey.eq_ignore_ascii_case(&a.hotkey)) {
                    return Err(format!("Another action already uses {}. Pick a different hotkey.", a.hotkey));
                }
                let msg = format!("Added '{}' on {}.", a.name, a.hotkey);
                m.actions.push(a);
                Ok(msg)
            });
            let ui = app.global::<MacroState>();
            if !ui.get_status_error() {
                ui.set_c_new_name("".into());
                ui.set_c_new_hotkey("".into());
                ui.set_c_new_script("".into());
            }
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        ui.on_update_custom_action(move |id, name, hotkey, mode, script| {
            let Some(app) = weak.upgrade() else { return };
            edit_selected(&app, &st, |m| {
                let clash = m.actions.iter().any(|x| x.id != id.as_str() && !hotkey.trim().is_empty() && x.hotkey.eq_ignore_ascii_case(hotkey.trim()));
                if clash {
                    return Err(format!("Another action already uses {}.", hotkey.trim()));
                }
                let a = m.actions.iter_mut().find(|a| a.id == id.as_str()).ok_or("That action no longer exists.")?;
                let updated = CustomAction {
                    id: a.id.clone(),
                    name: name.trim().to_owned(),
                    hotkey: hotkey.trim().to_owned(),
                    mode: normalize_mode(&mode).into(),
                    script: script.trim().to_owned(),
                };
                validate_action(&updated)?;
                *a = updated;
                Ok(format!("Updated '{}'.", a.name))
            });
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        ui.on_delete_custom_action(move |id| {
            let Some(app) = weak.upgrade() else { return };
            edit_selected(&app, &st, |m| {
                m.actions.retain(|a| a.id != id.as_str());
                Ok("Action removed.".into())
            });
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        ui.on_delete_custom(move || {
            let Some(app) = weak.upgrade() else { return };
            let Some(i) = selected_custom(&app) else { return };
            let mut cfg = st.lock().unwrap_or_else(|p| p.into_inner()).clone();
            if i >= cfg.custom_macros.len() {
                return;
            }
            let removed = cfg.custom_macros.remove(i);
            if !removed.image.is_empty() {
                let _ = std::fs::remove_file(&removed.image);
            }
            if cfg.active_game == removed.id {
                macro_engine::stop();
                cfg.active_game.clear();
                app.global::<MacroState>().set_active_game("".into());
            }
            app.global::<MacroState>().set_selected_game(0);
            commit(&app, &st, cfg, &format!("Deleted '{}'.", removed.name));
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        ui.on_export_custom(move || {
            let Some(app) = weak.upgrade() else { return };
            let Some(m) = selected_custom(&app).and_then(|i| st.lock().unwrap_or_else(|p| p.into_inner()).custom_macros.get(i).cloned()) else {
                return;
            };
            let json = export_json(&m);
            let copied = crate::win::tray::copy_clipboard_text(&json);
            let file = format!("{}.muttmacro.json", slug(&m.name));
            let msg = match crate::win::file_dialog::save_file("Export macro", "Muttstrap macro (*.json)\0*.json\0", &file, "json") {
                Some(path) => match crate::settings::write_atomic(Path::new(&path), json.as_bytes()) {
                    Ok(()) => format!("Exported '{}' (without its picture) to {path}.", m.name),
                    Err(e) => format!("Could not write the file: {e}"),
                },
                None if copied => format!("Copied '{}' as JSON (without its picture). Share it anywhere.", m.name),
                None => "Export cancelled.".into(),
            };
            say(&app, &msg, false);
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        ui.on_import_custom(move || {
            let Some(app) = weak.upgrade() else { return };
            let Some(path) = crate::win::file_dialog::pick_file("Import a macro", "Muttstrap macro (*.json)\0*.json\0") else {
                return;
            };
            let text = match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) => return say(&app, &format!("Cannot read that file: {e}"), true),
            };
            let mut cfg = st.lock().unwrap_or_else(|p| p.into_inner()).clone();
            match import_json(&text, &cfg.custom_macros) {
                Ok(m) => {
                    let name = m.name.clone();
                    cfg.custom_macros.push(m);
                    let idx = (FIRST_CUSTOM_INDEX + cfg.custom_macros.len() - 1) as i32;
                    app.global::<MacroState>().set_selected_game(idx);
                    commit(&app, &st, cfg, &format!("Imported '{name}'. Add a picture if you like, check the hotkeys, then turn it ON."));
                }
                Err(e) => say(&app, &e, true),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_drops_picture_and_import_gets_new_id() {
        let m = CustomMacro {
            id: "custom-x-1".into(),
            name: "Spin".into(),
            color: "#ff2d95".into(),
            image: r"C:\secret\pic.png".into(),
            actions: vec![CustomAction { id: "a0".into(), name: "Spin".into(), hotkey: "F".into(), mode: "hold".into(), script: "tq,30 w40".into() }],
        };
        let json = export_json(&m);
        assert!(!json.contains("secret"), "the picture path must never be exported");
        let back = import_json(&json, std::slice::from_ref(&m)).unwrap();
        assert_ne!(back.id, m.id);
        assert!(back.image.is_empty());
        assert_eq!(back.actions[0].mode, "Hold");
        assert!(import_json("{\"nope\": 1}", &[]).is_ok_and(|m| m.name == "Imported macro" && m.actions.is_empty()));
        assert!(import_json("[1]", &[]).is_err());
    }

    #[test]
    fn actions_need_keyboard_hotkey_and_valid_script() {
        let ok = CustomAction { id: "a".into(), name: "x".into(), hotkey: "Ctrl+E".into(), mode: "Once".into(), script: "te w50 te".into() };
        assert!(validate_action(&ok).is_ok());
        assert!(validate_action(&CustomAction { hotkey: String::new(), ..ok.clone() }).is_err());
        assert!(validate_action(&CustomAction { script: "zz".into(), ..ok.clone() }).is_err());
        assert!(validate_action(&CustomAction { script: "   ".into(), ..ok.clone() }).is_err());
        assert_eq!(normalize_mode("toggle"), "Toggle");
        assert_eq!(normalize_mode("??"), "Once");
    }
}
