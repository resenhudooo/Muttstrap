//! Title-bar search: typing lists matching pages and major v1.0 features (in both English and the
//! active localized UI language); Enter or a click opens one (ui/app.slint).
use crate::i18n;
use crate::settings::Settings;
use crate::{AppWindow, Prefs, SearchHit};
use slint::ComponentHandle;
use std::sync::Arc;

struct SearchEntry {
    page: usize,
    label: &'static str,
    keywords: &'static [&'static str],
    is_page: bool,
}

/// All nav pages, the FastFlag Editor (page 15), and direct feature shortcuts across Muttstrap v1.0.
const ENTRIES: &[SearchEntry] = &[
    // Primary pages in nav order
    SearchEntry { page: 0, label: "Home", keywords: &["friends", "join game", "continue playing", "launch"], is_page: true },
    SearchEntry { page: 1, label: "Shop", keywords: &["catalog", "avatar", "free items", "accessories", "clothing"], is_page: true },
    SearchEntry { page: 2, label: "Flag Presets", keywords: &["game presets", "all game", "fps preset"], is_page: true },
    SearchEntry { page: 4, label: "Integrations", keywords: &["activity tracking", "auto rejoin", "bloxstraprpc"], is_page: true },
    SearchEntry { page: 5, label: "Global", keywords: &["gbs xml", "mouse sensitivity", "graphics quality", "frameratecap"], is_page: true },
    SearchEntry { page: 6, label: "Mods", keywords: &["custom font", "cursor", "shiftlock", "sounds", "emoji", "overlay"], is_page: true },
    SearchEntry { page: 7, label: "FastFlag", keywords: &["fps limit", "msaa", "no texture", "shadows", "postfx"], is_page: true },
    SearchEntry { page: 8, label: "FastFlag Settings", keywords: &["hyperthreading", "dynamic resolution", "disconnect", "telemetry"], is_page: true },
    SearchEntry { page: 9, label: "Macro", keywords: &["keybinds", "volleyball", "battlegrounds", "blade ball", "blox fruits"], is_page: true },
    SearchEntry { page: 10, label: "Optimizer", keywords: &["tweaks", "windows", "gpu", "nvidia", "amd", "restore point"], is_page: true },
    SearchEntry { page: 11, label: "Console", keywords: &["logs", "apply", "sync", "diagnostics"], is_page: true },
    SearchEntry { page: 12, label: "Appearance", keywords: &["backdrop", "palette", "locale", "ui"], is_page: true },
    SearchEntry { page: 13, label: "Settings", keywords: &["channel", "live", "protocol", "lower fps", "background fps"], is_page: true },
    SearchEntry { page: 14, label: "About", keywords: &["credits", "licenses", "slint", "bloxstrap", "exploitstrap"], is_page: true },
    SearchEntry { page: 15, label: "FastFlag Editor", keywords: &["known flags", "conflicts", "json"], is_page: true },
    SearchEntry { page: 16, label: "System Advisor", keywords: &["hardware", "scan", "recommend", "cpu", "gpu", "ram", "fps", "diagnostic", "fix all"], is_page: true },

    // Major v1.0 feature entries (searchable by exact feature name)
    SearchEntry { page: 0, label: "Accounts", keywords: &["multi account", "cookie", "dpapi", "cross-device login", "bulk launch"], is_page: false },
    SearchEntry { page: 0, label: "Server Browser", keywords: &["best server", "lowest ping", "small server", "large server"], is_page: false },
    SearchEntry { page: 0, label: "Datacenter", keywords: &["region", "server location", "ipinfo"], is_page: false },
    SearchEntry { page: 4, label: "Discord RPC", keywords: &["rich presence", "studio rpc", "activity joining"], is_page: false },
    SearchEntry { page: 4, label: "Stream Mode", keywords: &["streamer", "hide", "mask", "window title"], is_page: false },
    SearchEntry { page: 4, label: "Custom Integrations", keywords: &["launch app", "auto close"], is_page: false },
    SearchEntry { page: 10, label: "Ping Shield", keywords: &["qos", "dscp", "network", "latency"], is_page: false },
    SearchEntry { page: 10, label: "Window Tiler", keywords: &["grid", "multi window", "arrange"], is_page: false },
    SearchEntry { page: 10, label: "GPU Profiles", keywords: &["nvidia", "amd", "lod", "directx"], is_page: false },
    SearchEntry { page: 11, label: "Crash Analyzer", keywords: &["crash", "verdict", "troubleshoot"], is_page: false },
    SearchEntry { page: 11, label: "Health Check", keywords: &["diagnostics", "cdn", "max_path"], is_page: false },
    SearchEntry { page: 12, label: "Shortcuts", keywords: &["desktop", "start menu", "lnk"], is_page: false },
    SearchEntry { page: 12, label: "Themes", keywords: &["palette", "dark", "colors"], is_page: false },
    SearchEntry { page: 12, label: "Mica", keywords: &["backdrop", "dwm", "win11"], is_page: false },
    SearchEntry { page: 12, label: "Acrylic", keywords: &["backdrop", "dwm", "blur"], is_page: false },
    SearchEntry { page: 12, label: "Language", keywords: &["locale", "translation", "culture", "i18n"], is_page: false },
    SearchEntry { page: 13, label: "Version Profiles", keywords: &["versions manager", "park and rename", "pin version"], is_page: false },
    SearchEntry { page: 13, label: "Downgrade", keywords: &["historical build", "version hash", "pin"], is_page: false },
    SearchEntry { page: 13, label: "Import", keywords: &["importer", "migrate", "bloxstrap", "fishstrap", "voidstrap", "masterstrap"], is_page: false },
    SearchEntry { page: 13, label: "Privacy Mode", keywords: &["cookies", "robloxcookies.dat", "truncate"], is_page: false },
    SearchEntry { page: 13, label: "Disk Cleanup", keywords: &["clear cache", "logs", "http cache", "shader cache", "temp"], is_page: false },
    SearchEntry { page: 13, label: "Multi Roblox", keywords: &["multiinstance", "singleton", "multiple clients"], is_page: false },
];

/// Max entries shown in the title-bar dropdown so short queries never overflow the window.
const MAX_DROPDOWN_HITS: usize = 10;

/// Sort order: prefix match, label match, primary page, page index, entry index (false sorts first).
type SortKey = (bool, bool, bool, usize, usize);

/// Pages and features matching `query` (ignoring case) in both English and `locale`:
/// prefix label matches first, then label substring matches, then keyword matches; primary pages precede sub-features.
fn matches_in_locale(query: &str, locale: &str) -> Vec<(usize, String)> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return vec![];
    }
    let mut scored: Vec<(SortKey, (usize, String))> = ENTRIES
        .iter()
        .enumerate()
        .filter_map(|(idx, e)| {
            let lbl = e.label.to_lowercase();
            let loc = if e.is_page {
                i18n::localized_page_label(locale, e.page)
            } else {
                ""
            };
            let loc_lower = loc.to_lowercase();
            let prefix = lbl.starts_with(&q) || (!loc_lower.is_empty() && loc_lower.starts_with(&q));
            let label_contains = prefix || lbl.contains(&q) || (!loc_lower.is_empty() && loc_lower.contains(&q));
            let kw_contains = !label_contains && e.keywords.iter().any(|kw| kw.contains(&q));
            if label_contains || kw_contains {
                let display = if e.is_page && !loc.is_empty() {
                    loc.to_owned()
                } else {
                    e.label.to_owned()
                };
                Some(((!prefix, !label_contains, !e.is_page, e.page, idx), (e.page, display)))
            } else {
                None
            }
        })
        .collect();
    scored.sort_by_key(|(key, _)| *key);
    scored.into_iter().map(|(_, hit)| hit).collect()
}

#[cfg(test)]
fn matches(query: &str) -> Vec<(usize, String)> {
    matches_in_locale(query, "en")
}

pub fn wire(app: &AppWindow, _store: &Arc<Settings>) {
    let weak = app.as_weak();
    app.on_search_edited(move |query| {
        let Some(app) = weak.upgrade() else { return };
        let locale = app.global::<Prefs>().get_locale().to_string();
        let hits: Vec<SearchHit> = matches_in_locale(&query, &locale)
            .into_iter()
            .take(MAX_DROPDOWN_HITS)
            .map(|(page, name)| SearchHit { label: name.into(), page: page as i32 })
            .collect();
        app.set_search_hits(slint::ModelRc::new(slint::VecModel::from(hits)));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_ignore_case_and_rank_prefixes_first() {
        assert_eq!(matches("settings"), [(13, "Settings".into()), (8, "FastFlag Settings".into())]);
        assert_eq!(
            matches(" FLAG "),
            [
                (2, "Flag Presets".into()),
                (7, "FastFlag".into()),
                (8, "FastFlag Settings".into()),
                (15, "FastFlag Editor".into())
            ]
        );
        assert_eq!(
            matches("fast"),
            [(7, "FastFlag".into()), (8, "FastFlag Settings".into()), (15, "FastFlag Editor".into())]
        );
        assert!(matches("").is_empty());
        assert!(matches("zzz").is_empty());
        // Localized query matches in Turkish ("Ayarlar" -> Settings)
        let tr_hits = matches_in_locale("ayarlar", "tr");
        assert_eq!(tr_hits.first(), Some(&(13, "Ayarlar".into())));
    }

    #[test]
    fn covers_all_v1_feature_entries() {
        let required: &[(&str, usize)] = &[
            ("Version Profiles", 13),
            ("Downgrade", 13),
            ("Accounts", 0),
            ("Server Browser", 0),
            ("Datacenter", 0),
            ("Optimizer", 10),
            ("System Advisor", 16),
            ("Ping Shield", 10),
            ("Macro", 9),
            ("Discord RPC", 4),
            ("Stream Mode", 4),
            ("Mods", 6),
            ("Flag Presets", 2),
            ("Import", 13),
            ("Crash Analyzer", 11),
            ("Health Check", 11),
            ("Privacy Mode", 13),
            ("Disk Cleanup", 13),
            ("Shop", 1),
            ("Shortcuts", 12),
            ("Themes", 12),
            ("Mica", 12),
            ("Acrylic", 12),
            ("Language", 12),
        ];
        for (query, want_page) in required {
            let hits = matches(query);
            assert!(
                hits.first().is_some_and(|(p, l)| *p == *want_page && l.eq_ignore_ascii_case(query)),
                "query '{query}' expected top hit on page {want_page}, got {hits:?}"
            );
        }
    }

    #[test]
    fn typing_fills_the_hit_list() {
        use slint::Model;
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let store = Arc::new(Settings::open(std::env::temp_dir().join("muttstrap-search-unused.json")));
        wire(&app, &store);
        app.invoke_search_edited("cons".into());
        let hits = app.get_search_hits();
        assert_eq!(hits.row_count(), 1);
        assert_eq!(hits.row_data(0).map(|h| (h.label.to_string(), h.page)), Some(("Console".into(), 11)));
    }
}
