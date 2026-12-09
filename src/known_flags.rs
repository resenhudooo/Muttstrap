//! Available FastFlag catalog powered by Muttstrap's local Self-Dumper (`offset_loader` / `offset_discovery`),
//! bundled offline baseline (`assets/allowlist.json`), Layer-2 Live Memory offset lookup, and
//! FlagEditor conflict inspector.
use crate::fastflags::{self, Flags};
use crate::mods::ModsSettings;
use crate::offset_loader::{self, LoadedOffsets};
use crate::settings::{self, Settings};
use crate::{live_flags, AppWindow, ConsoleBridge, FlagEditor};
use serde::{Deserialize, Serialize};
use slint::ComponentHandle;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const BUNDLED_BASELINE_JSON: &str = include_str!("../assets/allowlist.json");

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
struct CachedFlags {
    updated_unix: u64,
    target_build: Option<String>,
    source_id: String,
    names: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct KnownSet {
    /// Uppercase -> canonical casing
    canonical: BTreeMap<String, String>,
    /// O(1) lookup: uppercase full prefixed name -> canonical casing
    canonical_ci: HashMap<String, String>,
    /// O(1) lookup: uppercase bare clean name -> canonical prefixed casing
    by_clean_upper: HashMap<String, String>,
    /// Uppercase fast membership (both prefixed full names and bare clean names)
    upper: HashSet<String>,
    /// Roblox build version reported by the Self-Dumper catalog (e.g. "version-2c6fd5e09aaf4cfa")
    target_build: Option<String>,
    /// Local source identifier (e.g. "live_discovery", "ffm_cache")
    source_id: String,
}

impl KnownSet {
    pub fn from_names<I: IntoIterator<Item = String>>(iter: I) -> Self {
        Self::from_parts(iter, None, String::new())
    }

    pub fn from_parts<I: IntoIterator<Item = String>>(
        iter: I,
        target_build: Option<String>,
        source_id: String,
    ) -> Self {
        let mut canonical = BTreeMap::new();
        let mut upper = HashSet::new();
        for name in iter {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                continue;
            }
            let u = trimmed.to_ascii_uppercase();
            canonical.entry(u.clone()).or_insert_with(|| trimmed.to_owned());
            upper.insert(u);
            let clean = fastflags::clean_flag_name(trimmed).to_ascii_uppercase();
            if !clean.is_empty() {
                upper.insert(clean);
            }
        }
        let mut canonical_ci = HashMap::with_capacity(canonical.len());
        let mut by_clean_upper = HashMap::with_capacity(canonical.len());
        for (u, name) in &canonical {
            if fastflags::has_valid_prefix(name) {
                canonical_ci.insert(u.clone(), name.clone());
                let clean = fastflags::clean_flag_name(name).to_ascii_uppercase();
                if !clean.is_empty() {
                    by_clean_upper.entry(clean).or_insert_with(|| name.clone());
                }
            }
        }
        Self {
            canonical,
            canonical_ci,
            by_clean_upper,
            upper,
            target_build,
            source_id,
        }
    }

    pub fn from_loaded_offsets(loaded: &LoadedOffsets) -> Self {
        Self::from_parts(
            loaded.flags.values().map(|f| f.full_name.clone()),
            loaded.target_build.clone(),
            loaded.source_id.clone(),
        )
    }

    pub fn is_known(&self, name: &str) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return false;
        }
        if self.upper.contains(&trimmed.to_ascii_uppercase()) {
            return true;
        }
        let clean = fastflags::clean_flag_name(trimmed).to_ascii_uppercase();
        !clean.is_empty() && self.upper.contains(&clean)
    }

    /// O(1) canonical casing lookup against this set (no scanning, no cloning).
    /// Prefixed names match exact full name only; bare names match by clean suffix.
    pub fn lookup_canonical_in(&self, raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let upper = trimmed.to_ascii_uppercase();
        if fastflags::is_prefixed_flag_name(trimmed) {
            self.canonical_ci.get(&upper).cloned()
        } else {
            self.by_clean_upper.get(&upper).cloned()
        }
    }

    pub fn len(&self) -> usize {
        self.canonical.len()
    }

    /// Flag names containing `query` (any casing), names that start with it first; at most `limit`,
    /// plus how many matched in total.
    pub fn search(&self, query: &str, limit: usize) -> (Vec<String>, usize) {
        let q = query.trim().to_ascii_uppercase();
        let (mut starts, mut contains) = (Vec::new(), Vec::new());
        for (upper, name) in &self.canonical {
            let clean = fastflags::clean_flag_name(upper);
            if q.is_empty() || upper.starts_with(&q) || clean.starts_with(&q) {
                starts.push(name);
            } else if upper.contains(&q) {
                contains.push(name);
            }
        }
        let total = starts.len() + contains.len();
        (starts.into_iter().chain(contains).take(limit).cloned().collect(), total)
    }

    pub fn is_empty(&self) -> bool {
        self.canonical.is_empty()
    }

    pub fn target_build(&self) -> Option<&str> {
        self.target_build.as_deref().filter(|s| !s.trim().is_empty())
    }

    #[cfg(test)]
    pub fn source_id(&self) -> &str {
        &self.source_id
    }

    pub fn format_loaded_status(&self) -> String {
        match self.target_build() {
            Some(ver) => format!("Available Flags: {} loaded ({ver})", self.len()),
            None => format!("Available Flags: {} loaded", self.len()),
        }
    }

}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlagBadge {
    /// On Roblox's ClientAppSettings allowlist (`assets/allowlist.json`): the flag file applies it.
    Known,
    /// Real flag, but not allowlisted: Roblox ignores it in the file, only the Live option applies it.
    LiveMemory,
    /// Not found in local Self-Dumper catalog or allowlist.
    Unknown,
    Unloaded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShadowSource {
    FastFlagOverlay,
    ChannelPin,
}

impl ShadowSource {
    pub fn label(&self) -> &'static str {
        match self {
            ShadowSource::FastFlagOverlay => "FastFlag Preset",
            ShadowSource::ChannelPin => "Channel Pin",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlagInspection {
    pub name: String,
    pub user_value: String,
    pub badge: FlagBadge,
    pub shadowed_by: Option<(ShadowSource, String)>,
}

impl FlagInspection {
    pub fn badge_text(&self) -> &'static str {
        match self.badge {
            FlagBadge::Known => "Available",
            FlagBadge::LiveMemory => "Live Only",
            FlagBadge::Unknown => "Unknown",
            FlagBadge::Unloaded => "",
        }
    }

    pub fn apply_tier(&self) -> i32 {
        match self.badge {
            FlagBadge::Known => 0,
            FlagBadge::LiveMemory => 1,
            FlagBadge::Unknown | FlagBadge::Unloaded => 2,
        }
    }

    pub fn conflict_text(&self) -> String {
        match &self.shadowed_by {
            Some((src, val)) if val == "<cleared>" => format!("Cleared by {}", src.label()),
            Some((src, val)) => format!("Overridden by {} ({val})", src.label()),
            None if self.badge == FlagBadge::LiveMemory => "Roblox ignores this flag in the file; only the Live option applies it".into(),
            None if self.badge == FlagBadge::Unknown => "Not found in Self-Dumper catalog or allowlist".into(),
            None => String::new(),
        }
    }
}

/// Returns the curated offline baseline flag set shipped in `assets/allowlist.json`.
pub fn bundled_baseline() -> &'static KnownSet {
    static BUNDLED: OnceLock<KnownSet> = OnceLock::new();
    BUNDLED.get_or_init(|| {
        #[derive(Deserialize)]
        struct Doc {
            flags: Vec<String>,
        }
        let names = serde_json::from_str::<Doc>(BUNDLED_BASELINE_JSON)
            .map(|d| d.flags)
            .unwrap_or_default();
        KnownSet::from_names(names)
    })
}

static STATE: Mutex<Option<KnownSet>> = Mutex::new(None);

pub fn cache_path() -> PathBuf {
    settings::app_dir().join("known-flags-cache.json")
}

pub fn load_from_cache(path: &Path) -> Option<KnownSet> {
    let bytes = fs::read(path).ok()?;
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let cached = serde_json::from_slice::<CachedFlags>(body).ok()?;
    if cached.names.is_empty() {
        return None;
    }
    Some(KnownSet::from_parts(
        cached.names,
        cached.target_build,
        cached.source_id,
    ))
}

pub fn save_cache(path: &Path, set: &KnownSet) -> Result<(), String> {
    let updated_unix = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let payload = CachedFlags {
        updated_unix,
        target_build: set.target_build.clone(),
        source_id: set.source_id.clone(),
        names: set.canonical.values().cloned().collect(),
    };
    let bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    settings::write_atomic(path, &bytes).map_err(|e| e.to_string())
}

pub fn snapshot() -> Option<KnownSet> {
    STATE.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Zero-clone O(1) canonical casing lookup against the currently loaded `KnownSet`.
pub fn lookup_canonical(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let guard = STATE.lock().unwrap_or_else(|p| p.into_inner());
    guard.as_ref().and_then(|set| set.lookup_canonical_in(trimmed))
}

#[cfg(test)]
pub fn set_for_test(set: Option<KnownSet>) -> Option<KnownSet> {
    let mut guard = STATE.lock().unwrap_or_else(|p| p.into_inner());
    std::mem::replace(&mut *guard, set)
}

/// Evaluates each user flag for 3-tier apply path (`Available`, `Live Only`, `Unknown`)
/// and higher-precedence shadowing (`fastflags::overlay` or `CHANNEL_PIN`).
pub fn inspect_conflicts(
    user_flags: &[(String, String)],
    settings: &Settings,
    mods: Option<&ModsSettings>,
    known: Option<&KnownSet>,
) -> Vec<FlagInspection> {
    inspect_conflicts_with_live(user_flags, settings, mods, known, &live_flags::has_live_offset)
}

pub fn inspect_conflicts_with_live(
    user_flags: &[(String, String)],
    settings: &Settings,
    mods: Option<&ModsSettings>,
    known: Option<&KnownSet>,
    has_live: &dyn Fn(&str) -> bool,
) -> Vec<FlagInspection> {
    let base_overlay: Flags = fastflags::base_overlay_with(settings, mods);
    let pin_active = settings.switch(settings::FORCE_LIVE_CHANNEL);
    let manage_active = settings.switch(settings::MANAGE_FAST_FLAGS);
    let bundled = bundled_baseline();

    user_flags
        .iter()
        .map(|(name, user_val)| {
            let upper = name.trim().to_ascii_uppercase();
            // Roblox only reads allowlisted flags from ClientAppSettings.json
            let badge = if bundled.is_known(name) {
                FlagBadge::Known
            } else if known.is_some_and(|s| s.is_known(name)) || has_live(name) {
                FlagBadge::LiveMemory
            } else if known.is_some_and(|s| !s.is_empty()) {
                FlagBadge::Unknown
            } else {
                FlagBadge::Unloaded
            };

            let shadowed_by = if pin_active
                && fastflags::CHANNEL_PIN.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
            {
                let pin_val = fastflags::CHANNEL_PIN
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map(|(_, v)| (*v).to_owned())
                    .unwrap_or_default();
                Some((ShadowSource::ChannelPin, pin_val))
            } else if manage_active && base_overlay.contains_key(&upper) {
                Some((ShadowSource::FastFlagOverlay, base_overlay[&upper].1.clone()))
            } else {
                None
            };

            FlagInspection {
                name: name.clone(),
                user_value: user_val.clone(),
                badge,
                shadowed_by,
            }
        })
        .collect()
}

/// Adopts freshly dumped/loaded offsets into `known_flags` and saves `known-flags-cache.json`.
pub fn adopt_loaded_offsets(loaded: &LoadedOffsets) -> KnownSet {
    let set = KnownSet::from_loaded_offsets(loaded);
    if !set.is_empty() {
        let _ = save_cache(&cache_path(), &set);
        *STATE.lock().unwrap_or_else(|p| p.into_inner()) = Some(set.clone());
    }
    set
}

fn refresh_via_self_dumper(weak: slint::Weak<AppWindow>, store: Arc<Settings>) {
    std::thread::spawn(move || {
        let weak_prog = weak.clone();
        let on_status = move |msg: &str| {
            let m = msg.to_owned();
            let _ = weak_prog.upgrade_in_event_loop(move |app| {
                app.global::<FlagEditor>().set_inspector_status(m.clone().into());
                app.global::<ConsoleBridge>().set_live_engine_status(m.clone().into());
                app.set_status(m.into());
            });
        };
        let res = live_flags::sync_update_and_self_dump(&store, true, &on_status);
        let _ = weak.upgrade_in_event_loop(move |app| {
            crate::flag_editor::refresh_rows(&app, &store);
            app.global::<ConsoleBridge>()
                .set_live_engine_status(live_flags::status_summary().into());
            app.set_status("Ready".into());
            match res {
                Ok(msg) => {
                    let status = snapshot()
                        .map(|s| s.format_loaded_status())
                        .unwrap_or(msg);
                    app.global::<FlagEditor>().set_inspector_status(status.into());
                }
                Err(e) => {
                    crate::log::line("Flags", &format!("Self-Dumper refresh failed: {e}"));
                    app.global::<FlagEditor>()
                        .set_inspector_status(format!("Self-Dump warn: {e}").into());
                }
            }
        });
    });
}

/// Loads cached available flags synchronously from Muttstrap's local Self-Dumper / disk caches.
/// Zero external offset APIs are ever contacted.
/// Most rows the flag browser shows at once (typing more narrows the list).
const BROWSE_LIMIT: usize = 300;

/// FastFlag Editor "Browse all flags": search the known flag list, copy a name to the clipboard.
pub fn wire_browser(app: &AppWindow) {
    let e = app.global::<FlagEditor>();
    let weak = app.as_weak();
    e.on_browse_search(move || {
        let Some(app) = weak.upgrade() else { return };
        let e = app.global::<FlagEditor>();
        match snapshot() {
            Some(set) if !set.is_empty() => {
                let (names, total) = set.search(&e.get_browse_query(), BROWSE_LIMIT);
                let rows: Vec<slint::SharedString> = names.into_iter().map(Into::into).collect();
                e.set_browse_results(slint::ModelRc::from(std::rc::Rc::new(slint::VecModel::from(rows))));
                e.set_browse_total(total as i32);
            }
            _ => {
                e.set_browse_results(slint::ModelRc::default());
                e.set_browse_total(0);
                e.set_browse_note("The flag list isn't loaded yet. Close this and press Refresh Flags, then try again.".into());
            }
        }
    });
    let weak = app.as_weak();
    e.on_browse_copy(move |name| {
        let Some(app) = weak.upgrade() else { return };
        let ok = crate::win::tray::copy_clipboard_text(&name);
        let note = if ok { format!("Copied {name}") } else { "Could not copy to the clipboard.".into() };
        app.global::<FlagEditor>().set_browse_note(note.into());
    });
    // Dev aid: MUTTSTRAP_DEV_BROWSE=<query> opens the browser with that search (for snapshots).
    if let Ok(q) = std::env::var("MUTTSTRAP_DEV_BROWSE") {
        e.set_browse_query(q.into());
        e.set_browse_open(true);
        e.invoke_browse_search();
    }
}

pub fn wire(app: &AppWindow, store: &Arc<Settings>) {
    if STATE.lock().unwrap_or_else(|p| p.into_inner()).is_none() {
        let initial = load_from_cache(&cache_path())
            .or_else(|| offset_loader::load_cache_file(&offset_loader::cache_path()).map(|l| KnownSet::from_loaded_offsets(&l)))
            .or_else(|| {
                crate::ffm_bridge::ffm_dir()
                    .and_then(|d| offset_loader::load_latest_from_ffm_cache(&d))
                    .map(|l| KnownSet::from_loaded_offsets(&l))
            });
        if let Some(cached) = initial {
            *STATE.lock().unwrap_or_else(|p| p.into_inner()) = Some(cached);
        }
    }
    crate::flag_editor::refresh_rows(app, store);

    let weak = app.as_weak();
    let store_c = store.clone();
    app.global::<FlagEditor>().on_refresh_known_flags(move || {
        let Some(app) = weak.upgrade() else { return };
        app.global::<FlagEditor>()
            .set_inspector_status("Checking Roblox & starting Self-Dumper…".into());
        refresh_via_self_dumper(app.as_weak(), store_c.clone());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_search_puts_prefix_matches_first_and_counts_all() {
        let set = KnownSet::from_names(["FFlagDebugGraphicsPreferD3D11", "DFIntTextureQualityOverride", "FIntDebugTextureManagerSkipMips", "FFlagShadowMap"].map(String::from));
        let (names, total) = set.search("texture", 10);
        assert_eq!(total, 2);
        assert_eq!(names.len(), 2);
        let (first, _) = set.search("shadow", 10);
        assert_eq!(first, vec!["FFlagShadowMap".to_string()], "bare name start counts as a prefix match");
        let (capped, all) = set.search("", 2);
        assert_eq!((capped.len(), all), (2, 4));
    }
    use crate::offset_discovery::{DiscoveredFlag, FlagValueType, StructOffsets};
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn from_loaded_offsets_matches_prefixed_and_clean_names_with_version_and_roundtrips_cache() {
        let mut flags = HashMap::new();
        flags.insert(
            "DebugDisplayFPS".into(),
            DiscoveredFlag {
                rva: 0x200000,
                full_name: "FFlagDebugDisplayFPS".into(),
                flag_type: FlagValueType::Bool,
                value: None,
            },
        );
        flags.insert(
            "TaskSchedulerTargetFps".into(),
            DiscoveredFlag {
                rva: 0x200010,
                full_name: "DFIntTaskSchedulerTargetFps".into(),
                flag_type: FlagValueType::Int,
                value: None,
            },
        );
        flags.insert(
            "Test".into(),
            DiscoveredFlag {
                rva: 0x200020,
                full_name: "FStringTest".into(),
                flag_type: FlagValueType::String,
                value: None,
            },
        );
        let loaded = LoadedOffsets {
            source_id: "live_discovery".into(),
            target_build: Some("version-2c6fd5e09aaf4cfa".into()),
            generated_at: 1730000000,
            structs: StructOffsets { pointer: 0x6543210, to_flag: 0x38, to_value: 0x40 },
            flags,
        };
        let set = KnownSet::from_loaded_offsets(&loaded);
        assert_eq!(set.len(), 3);
        assert_eq!(set.target_build(), Some("version-2c6fd5e09aaf4cfa"));
        assert_eq!(set.source_id(), "live_discovery");
        assert!(set.is_known("fflagdebugdisplayfps"));
        assert!(set.is_known("DebugDisplayFPS"), "must also match bare clean flag name");
        assert!(!set.is_known("FFlagDoesNotExist"));
        assert_eq!(set.search("DisplayFPS", 10).0, vec!["FFlagDebugDisplayFPS".to_owned()]);
        assert_eq!(
            set.format_loaded_status(),
            "Available Flags: 3 loaded (version-2c6fd5e09aaf4cfa)"
        );

        let dir = std::env::temp_dir().join(format!("muttstrap-kf-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cache = dir.join("known-flags-cache.json");
        save_cache(&cache, &set).unwrap();
        let reloaded = load_from_cache(&cache).unwrap();
        assert_eq!(reloaded.len(), 3);
        assert_eq!(reloaded.target_build(), Some("version-2c6fd5e09aaf4cfa"));
        assert_eq!(reloaded.source_id(), "live_discovery");
        assert!(reloaded.is_known("FStringTest"));
        assert!(reloaded.is_known("Test"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn inspect_conflicts_catches_unknown_and_shadow_sources() {
        let dir = std::env::temp_dir().join(format!("muttstrap-kf-inspect-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sp = dir.join("settings.json");
        fs::write(&sp, json!({ "fpsCounter": true }).to_string()).unwrap();
        let store = Settings::open(sp);
        let known = KnownSet::from_names([
            "FFlagEnableDesktopApp".into(),
            "FFlagDebugDisplayFPS".into(),
            "FFlagValidUserOnly".into(),
        ]);

        let user = vec![
            ("FFlagEnableDesktopApp".into(), "True".into()),       // shadowed by CHANNEL_PIN
            ("FFlagDebugDisplayFPS".into(), "False".into()),       // shadowed by fastflags::overlay
            ("FFlagTotallyFakeUnknownFlag".into(), "True".into()), // unknown
            ("FFlagValidUserOnly".into(), "True".into()),          // known, unshadowed
        ];

        let out = inspect_conflicts_with_live(
            &user,
            &store,
            None,
            Some(&known),
            &|n| n.eq_ignore_ascii_case("DFIntLiveOnlyFlag"),
        );
        assert_eq!(out[0].badge, FlagBadge::LiveMemory, "known but not allowlisted");
        assert_eq!(out[0].badge_text(), "Live Only");
        assert_eq!(out[0].apply_tier(), 1);
        assert_eq!(out[1].badge, FlagBadge::Known, "allowlisted");
        assert_eq!(out[1].badge_text(), "Available");
        assert_eq!(out[1].apply_tier(), 0);
        assert_eq!(out[0].shadowed_by, Some((ShadowSource::ChannelPin, "False".into())));
        assert_eq!(out[1].shadowed_by, Some((ShadowSource::FastFlagOverlay, "True".into())));

        assert_eq!(out[2].badge, FlagBadge::Unknown);
        assert_eq!(out[2].apply_tier(), 2);
        assert_eq!(out[2].shadowed_by, None);

        assert_eq!(out[3].badge, FlagBadge::LiveMemory);
        assert_eq!(out[3].shadowed_by, None);

        let live_only = inspect_conflicts_with_live(
            &[("DFIntLiveOnlyFlag".into(), "42".into())],
            &store,
            None,
            Some(&known),
            &|n| n.eq_ignore_ascii_case("DFIntLiveOnlyFlag"),
        );
        assert_eq!(live_only[0].badge, FlagBadge::LiveMemory);
        assert_eq!(live_only[0].badge_text(), "Live Only");
        assert_eq!(live_only[0].apply_tier(), 1);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn lookup_canonical_is_o1_on_16k_known_set() {
        let mut names: Vec<String> = (0..16_000).map(|i| format!("FFlagSyntheticCatalogItem{i:05}")).collect();
        names.push("DFFlagDisableDPIScale".into());
        let set = KnownSet::from_names(names);

        assert_eq!(
            set.lookup_canonical_in("fflagsyntheticcatalogitem12345").as_deref(),
            Some("FFlagSyntheticCatalogItem12345")
        );
        assert_eq!(
            set.lookup_canonical_in("SyntheticCatalogItem12345").as_deref(),
            Some("FFlagSyntheticCatalogItem12345")
        );
        assert_eq!(set.lookup_canonical_in("DFFlagSyntheticCatalogItem12345"), None);

        let started = std::time::Instant::now();
        for i in 0..2_000 {
            let idx = (i * 7) % 16_000;
            let q = if i % 2 == 0 {
                format!("fflagsyntheticcatalogitem{idx:05}")
            } else {
                format!("SyntheticCatalogItem{idx:05}")
            };
            let found = set.lookup_canonical_in(&q);
            assert_eq!(found, Some(format!("FFlagSyntheticCatalogItem{idx:05}")));
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "lookup took {:?}", started.elapsed());
    }
}
