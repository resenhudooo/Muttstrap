//! Flag Presets "Imported" tab: flag lists found on this PC in FFM (current flags and its presets) and in
//! other bootstrappers (Bloxstrap, Fishstrap, Voidstrap, Froststrap, ...), so the user can pick one and
//! turn it into a preset. Read-only: nothing is changed in those apps.
use crate::importer::{self, SourceKind};
use crate::{ffm_bridge, flag_editor, flag_import, AppWindow, ImportedSet, PresetFlagsPrefs};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::rc::Rc;
use std::sync::Mutex;

#[derive(Clone, Debug, Default)]
pub struct Set {
    pub source: String,
    pub label: String,
    pub detail: String,
    pub flags: Vec<(String, String)>,
}

/// What the tab last showed, so a row's buttons can find its flags by index.
static SETS: Mutex<Vec<Set>> = Mutex::new(Vec::new());

/// Every flag list found right now. Touches the disk, so call it off the UI thread.
pub fn collect() -> Vec<Set> {
    let mut out = Vec::new();
    let ffm_now: Vec<(String, String)> = ffm_bridge::load_enabled_user_flags()
        .into_iter()
        .map(|e| (flag_import::prefixed(&e.name, &e.flag_type, &e.value), e.value))
        .collect();
    if !ffm_now.is_empty() {
        out.push(Set {
            source: "FFM".into(),
            label: "FFM: your current flags".into(),
            detail: "Switched-on flags in FlagManager right now".into(),
            flags: ffm_now,
        });
    }
    for p in ffm_bridge::load_live_presets() {
        if !p.flags.is_empty() {
            out.push(Set { source: "FFM".into(), label: format!("FFM preset: {}", p.name), detail: "Saved in FlagManager".into(), flags: p.flags });
        }
    }
    for src in importer::detect_sources_env() {
        if src.kind == SourceKind::FfmRfm {
            continue;
        }
        let mut flags: Vec<(String, String)> = Vec::new();
        for file in importer::find_flag_files_for(src.kind, &src.root) {
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
            if let Ok(found) = flag_import::parse_any(&text) {
                for (n, v) in found.active() {
                    flag_editor::upsert(&mut flags, &n, &v);
                }
            }
        }
        if !flags.is_empty() {
            out.push(Set {
                source: src.kind.display_name().into(),
                label: format!("{} flags", src.label),
                detail: src.root.display().to_string(),
                flags,
            });
        }
    }
    out
}

/// Shows `sets` in the tab and remembers them for the row buttons.
pub fn show(app: &AppWindow, sets: Vec<Set>) {
    let rows: Vec<ImportedSet> = sets
        .iter()
        .map(|s| ImportedSet {
            source: s.source.as_str().into(),
            label: s.label.as_str().into(),
            detail: s.detail.as_str().into(),
            flag_count: s.flags.len() as i32,
        })
        .collect();
    let p = app.global::<PresetFlagsPrefs>();
    p.set_imported(ModelRc::from(Rc::new(VecModel::from(rows))));
    p.set_imported_busy(false);
    *SETS.lock().unwrap_or_else(|e| e.into_inner()) = sets;
}

pub fn get(index: i32) -> Option<Set> {
    let i = usize::try_from(index).ok()?;
    SETS.lock().unwrap_or_else(|e| e.into_inner()).get(i).cloned()
}

/// Rescans in the background and refreshes the tab when done.
pub fn refresh(app: &AppWindow) {
    let p = app.global::<PresetFlagsPrefs>();
    if p.get_imported_busy() {
        return;
    }
    p.set_imported_busy(true);
    let weak = app.as_weak();
    std::thread::spawn(move || {
        let sets = collect();
        let _ = weak.upgrade_in_event_loop(move |app| show(&app, sets));
    });
}
