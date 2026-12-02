//! Flag Presets "Merge" tab: two presets into a new one, the way FFM merges (analyse, then decide each
//! clash one at a time with "keep A" / "use B", bulk buttons, Prev / Next). A and B are never changed;
//! flags only B has are added, identical ones skipped, and the result is saved as "A + B".
use crate::preset_editor::{analyze_merge, apply_merge, check_flag, kind_of, MergePlan};
use crate::presets::{self, UserPreset};
use crate::{AppWindow, PresetFlagsPrefs};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::rc::Rc;

type List = Vec<(String, String)>;

const MY: &str = "My preset: ";
const FFM: &str = "FFM: ";

/// One side of the merge.
struct Side {
    name: String,
    flags: List,
    disabled: Vec<String>,
    color: String,
    scope: String,
    place_ids: String,
}

impl Side {
    fn is_on(&self, name: &str) -> bool {
        !self.disabled.iter().any(|d| d.eq_ignore_ascii_case(name))
    }
}

#[derive(Default)]
struct State {
    sides: Option<(Side, Side)>,
    plan: MergePlan,
    /// per conflict: None = undecided, Some(true) = use B
    picks: Vec<Option<bool>>,
    at: usize,
}

type Shared = Rc<RefCell<State>>;

/// Everything that can be merged: the user's presets, every FFM preset (live), and the bundled ones.
fn sources() -> Vec<SharedString> {
    let mut v: Vec<SharedString> = presets::load_user_presets(&presets::user_presets_path())
        .into_iter()
        .map(|p| format!("{MY}{}", p.name).into())
        .collect();
    v.extend(crate::ffm_bridge::load_live_presets().into_iter().map(|p| SharedString::from(format!("{FFM}{}", p.name))));
    v.extend(presets::catalog_entries().into_iter().map(|e| SharedString::from(format!("{} - {}", e.game_name, e.label))));
    v
}

/// Keeps only flags a preset may hold (same check as the editor), cleaned names.
fn clean(flags: List) -> List {
    flags.into_iter().filter_map(|(n, v)| check_flag(&n, &v).ok().map(|n| (n, v))).collect()
}

fn load_side(label: &str) -> Result<Side, String> {
    let plain = |name: &str, flags: List| Side {
        name: name.to_owned(),
        flags: clean(flags),
        disabled: Vec::new(),
        color: String::new(),
        scope: String::new(),
        place_ids: String::new(),
    };
    if let Some(name) = label.strip_prefix(MY) {
        let p = presets::load_user_presets(&presets::user_presets_path())
            .into_iter()
            .find(|p| p.name == name)
            .ok_or("That preset no longer exists.")?;
        return Ok(Side { name: p.name, flags: clean(p.flags), disabled: p.disabled, color: p.color, scope: p.scope, place_ids: p.place_ids });
    }
    if let Some(name) = label.strip_prefix(FFM) {
        let p = crate::ffm_bridge::load_live_presets().into_iter().find(|p| p.name == name).ok_or("That FFM preset no longer exists.")?;
        return Ok(Side { color: p.color.clone(), ..plain(&p.name, p.flags) });
    }
    let entry = presets::catalog_entries()
        .into_iter()
        .find(|e| format!("{} - {}", e.game_name, e.label) == label)
        .ok_or("Pick a preset for A and B first.")?;
    let flags = presets::raw_preset_json(&entry.preset_id).ok_or("That preset could not be read.").and_then(|raw| presets::sanitize_preset(raw).map_err(|_| "That preset could not be read."))?;
    Ok(plain(label, flags))
}

fn msg(app: &AppWindow, text: &str, error: bool) {
    let p = app.global::<PresetFlagsPrefs>();
    p.set_mg_msg(text.into());
    p.set_mg_msg_error(error);
}

/// Copies the merge state (counts + the clash on screen) to the UI.
fn show(app: &AppWindow, s: &State) {
    let p = app.global::<PresetFlagsPrefs>();
    let Some((a, b)) = s.sides.as_ref() else {
        p.set_mg_ready(false);
        return;
    };
    p.set_mg_ready(true);
    p.set_mg_a_name(a.name.as_str().into());
    p.set_mg_b_name(b.name.as_str().into());
    p.set_mg_new(s.plan.to_add.len() as i32);
    p.set_mg_same(s.plan.identical as i32);
    p.set_mg_total(s.plan.conflicts.len() as i32);
    p.set_mg_decided(s.picks.iter().filter(|x| x.is_some()).count() as i32);
    p.set_mg_index(s.at as i32);
    if let Some((name, va, vb)) = s.plan.conflicts.get(s.at) {
        p.set_mg_flag(name.as_str().into());
        p.set_mg_kind(kind_of(name).into());
        p.set_mg_a_value(va.as_str().into());
        p.set_mg_b_value(vb.as_str().into());
        p.set_mg_a_on(a.is_on(name));
        p.set_mg_b_on(b.is_on(name));
        p.set_mg_pick(match s.picks[s.at] {
            None => -1,
            Some(false) => 0,
            Some(true) => 1,
        });
    }
}

/// The merged preset: A's flags, B's new ones, and each clash from the picked side.
fn build(a: &Side, b: &Side, plan: &MergePlan, picks: &[Option<bool>]) -> UserPreset {
    let use_b: Vec<&str> =
        plan.conflicts.iter().zip(picks).filter(|(_, p)| **p == Some(true)).map(|((n, _, _), _)| n.as_str()).collect();
    let mut flags = a.flags.clone();
    apply_merge(&mut flags, plan, &|n| use_b.iter().any(|x| x.eq_ignore_ascii_case(n)));
    let from_b = |n: &str| use_b.iter().any(|x| x.eq_ignore_ascii_case(n)) || plan.to_add.iter().any(|(x, _)| x.eq_ignore_ascii_case(n));
    let disabled = flags
        .iter()
        .filter(|(n, _)| if from_b(n) { !b.is_on(n) } else { !a.is_on(n) })
        .map(|(n, _)| n.clone())
        .collect();
    UserPreset {
        name: format!("{} + {}", a.name, b.name),
        color: if a.color.is_empty() { "#00d4aa".into() } else { a.color.clone() },
        source: "user".into(),
        created_at: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        scope: a.scope.clone(),
        place_ids: a.place_ids.clone(),
        flags,
        disabled,
        ..Default::default()
    }
}

pub fn wire(app: &AppWindow, store: &std::sync::Arc<crate::settings::Settings>) {
    let st: Shared = Rc::default();
    let p = app.global::<PresetFlagsPrefs>();
    {
        let weak = app.as_weak();
        p.on_mg_open(move || {
            let Some(app) = weak.upgrade() else { return };
            app.global::<PresetFlagsPrefs>().set_mg_sources(ModelRc::from(Rc::new(VecModel::from(sources()))));
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_mg_cancel(move || {
            let Some(app) = weak.upgrade() else { return };
            *st.borrow_mut() = State::default();
            show(&app, &st.borrow());
            msg(&app, "", false);
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_mg_compare(move || {
            let Some(app) = weak.upgrade() else { return };
            let p = app.global::<PresetFlagsPrefs>();
            let (la, lb) = (p.get_mg_a().to_string(), p.get_mg_b().to_string());
            if la.is_empty() || lb.is_empty() {
                return msg(&app, "Pick a preset for A and for B first.", true);
            }
            if la == lb {
                return msg(&app, "A and B are the same preset. Pick two different ones.", true);
            }
            let sides = match (load_side(&la), load_side(&lb)) {
                (Ok(a), Ok(b)) => (a, b),
                (Err(e), _) | (_, Err(e)) => return msg(&app, &e, true),
            };
            let plan = analyze_merge(&sides.0.flags, &sides.1.flags);
            let mut s = st.borrow_mut();
            s.picks = vec![None; plan.conflicts.len()];
            s.plan = plan;
            s.sides = Some(sides);
            s.at = 0;
            show(&app, &s);
            msg(&app, "", false);
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_mg_choose(move |use_b| {
            let Some(app) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let at = s.at;
            let Some(pick) = s.picks.get_mut(at) else { return };
            *pick = Some(use_b);
            // like FFM: jump to the next clash still undecided
            let n = s.picks.len();
            if let Some(next) = (1..n).map(|k| (at + k) % n).find(|&i| s.picks[i].is_none()) {
                s.at = next;
            }
            show(&app, &s);
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_mg_nav(move |delta| {
            let Some(app) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            let last = s.picks.len().saturating_sub(1) as i32;
            s.at = (s.at as i32 + delta).clamp(0, last) as usize;
            show(&app, &s);
        });
    }
    {
        let (weak, st) = (app.as_weak(), st.clone());
        p.on_mg_bulk(move |use_b| {
            let Some(app) = weak.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.picks.iter_mut().for_each(|p| *p = Some(use_b));
            show(&app, &s);
        });
    }
    {
        let (weak, st, store) = (app.as_weak(), st.clone(), store.clone());
        p.on_mg_commit(move || {
            let Some(app) = weak.upgrade() else { return };
            let preset = {
                let s = st.borrow();
                let Some((a, b)) = s.sides.as_ref() else { return };
                if s.picks.iter().any(Option::is_none) {
                    return msg(&app, "Decide every conflict first (or use a bulk button).", true);
                }
                build(a, b, &s.plan, &s.picks)
            };
            let (name, count) = (preset.name.clone(), preset.flags.len());
            match presets::save_user_preset(&presets::user_presets_path(), preset) {
                Ok(_) => {
                    presets::refresh_user_and_ffm_presets(&app, &store);
                    *st.borrow_mut() = State::default();
                    show(&app, &st.borrow());
                    msg(&app, &format!("Saved \"{name}\" ({count} flags) in My presets."), false);
                }
                Err(e) => msg(&app, &e, true),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn side(name: &str, flags: &[(&str, &str)], off: &[&str]) -> Side {
        Side {
            name: name.into(),
            flags: flags.iter().map(|(a, b)| ((*a).into(), (*b).into())).collect(),
            disabled: off.iter().map(|s| (*s).into()).collect(),
            color: String::new(),
            scope: "global".into(),
            place_ids: String::new(),
        }
    }

    #[test]
    fn merge_into_new_preset_follows_each_pick_and_keeps_on_off() {
        let a = side("A", &[("FFlagX", "True"), ("DFIntY", "1"), ("DFIntZ", "5")], &["DFIntZ"]);
        let b = side("B", &[("FFlagX", "False"), ("DFIntY", "2"), ("FFlagNew", "True")], &["FFlagNew"]);
        let plan = analyze_merge(&a.flags, &b.flags);
        assert_eq!(plan.conflicts.len(), 2);
        // keep A for FFlagX, use B for DFIntY
        let picks: Vec<Option<bool>> = plan.conflicts.iter().map(|(n, _, _)| Some(n == "DFIntY")).collect();
        let out = build(&a, &b, &plan, &picks);
        assert_eq!(out.name, "A + B");
        assert!(out.flags.contains(&("FFlagX".into(), "True".into())));
        assert!(out.flags.contains(&("DFIntY".into(), "2".into())));
        assert!(out.flags.contains(&("FFlagNew".into(), "True".into())));
        assert!(out.flags.contains(&("DFIntZ".into(), "5".into())), "A-only flags stay");
        assert!(out.disabled.contains(&"DFIntZ".to_string()), "A's off flag stays off");
        assert!(out.disabled.contains(&"FFlagNew".to_string()), "B's off flag stays off");
        assert_eq!(a.flags.len(), 3, "A itself is not changed");
    }
}
