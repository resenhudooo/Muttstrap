//! 26 display cultures, locale normalization, and live Slint `Tr` localization engine.
use crate::settings::Settings;
use crate::{AppWindow, LangPrompt, Prefs, Tr};
use serde_json::Value;
use slint::ComponentHandle;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

const TRANSLATIONS_JSON: &str = include_str!("../assets/locales/translations.json");

/// One supported culture: (BCP-47 locale tag, native display label).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Culture {
    pub code: &'static str,
    pub label: &'static str,
}

/// Supported 26 UI cultures, English first then alphabetical by locale code.
pub const CULTURES: [Culture; 26] = [
    Culture { code: "en", label: "English" },
    Culture { code: "ar-AE", label: "العربية (الإمارات)" },
    Culture { code: "de", label: "Deutsch" },
    Culture { code: "es-ES", label: "Español (España)" },
    Culture { code: "fil", label: "Filipino" },
    Culture { code: "fr", label: "Français" },
    Culture { code: "he", label: "עברית" },
    Culture { code: "id", label: "Bahasa Indonesia" },
    Culture { code: "it", label: "Italiano" },
    Culture { code: "ja", label: "日本語" },
    Culture { code: "km", label: "ភាសាខ្មែរ" },
    Culture { code: "ko", label: "한국어" },
    Culture { code: "lo", label: "ລາວ" },
    Culture { code: "ms", label: "Bahasa Melayu" },
    Culture { code: "nl", label: "Nederlands" },
    Culture { code: "pl", label: "Polski" },
    Culture { code: "pt", label: "Português" },
    Culture { code: "ro", label: "Română" },
    Culture { code: "ru", label: "Русский" },
    Culture { code: "sv", label: "Svenska" },
    Culture { code: "th", label: "ไทย" },
    Culture { code: "tr", label: "Türkçe" },
    Culture { code: "uk", label: "Українська" },
    Culture { code: "vi", label: "Tiếng Việt" },
    Culture { code: "zh-Hans", label: "简体中文" },
    Culture { code: "zh-TW", label: "繁體中文" },
];

/// Normalizes a stored locale string into one of the 26 canonical locale codes.
/// Maps legacy `"ph"` -> `"fil"` and `"zh"` (or `"zh-CN"` / `"zh-SG"`) -> `"zh-Hans"`,
/// and falls back to `"en"` for unknown or empty values.
pub fn normalize_locale(raw: &str) -> &'static str {
    let trimmed = raw.trim().replace('_', "-");
    if trimmed.is_empty() {
        return "en";
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "ph" | "fil-ph" | "tl" | "tl-ph" => return "fil",
        "zh" | "zh-cn" | "zh-sg" | "zh-chs" => return "zh-Hans",
        "zh-hk" | "zh-mo" | "zh-cht" | "zh-hant" => return "zh-TW",
        _ => {}
    }
    if let Some(c) = CULTURES.iter().find(|c| c.code.eq_ignore_ascii_case(&trimmed)) {
        return c.code;
    }
    // Primary language fallback (e.g. "en-US" -> "en", "es" -> "es-ES", "ar" -> "ar-AE")
    if let Some((base, _)) = lower.split_once('-') {
        if let Some(c) = CULTURES.iter().find(|c| c.code.eq_ignore_ascii_case(base)) {
            return c.code;
        }
    }
    // region variants Windows reports (es-MX, ar-SA, ...) map to the one culture we ship
    match lower.split('-').next().unwrap_or("") {
        "es" => "es-ES",
        "ar" => "ar-AE",
        _ => "en",
    }
}

/// Display label for a locale code (normalized first).
pub fn label_for_locale(code: &str) -> &'static str {
    let norm = normalize_locale(code);
    CULTURES.iter().find(|c| c.code == norm).map_or("English", |c| c.label)
}

/// Resolves a UI combobox display label (or raw locale code) back to a canonical locale code.
pub fn locale_for_label(label: &str) -> &'static str {
    let t = label.trim();
    if let Some(c) = CULTURES.iter().find(|c| c.label == t) {
        return c.code;
    }
    normalize_locale(t)
}

/// All 26 display labels in combobox order.
pub fn all_labels() -> Vec<&'static str> {
    CULTURES.iter().map(|c| c.label).collect()
}

/// True for right-to-left locales (`ar-AE`, `he`).
pub fn is_rtl(code: &str) -> bool {
    matches!(normalize_locale(code), "ar-AE" | "he")
}

fn parsed_catalog() -> &'static HashMap<String, HashMap<String, String>> {
    static CATALOG: OnceLock<HashMap<String, HashMap<String, String>>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let root: Value = serde_json::from_str(TRANSLATIONS_JSON).expect("bundled translations.json is valid JSON");
        let mut out = HashMap::new();
        if let Some(obj) = root.as_object() {
            for (lang, entries) in obj {
                let mut map = HashMap::new();
                if let Some(eobj) = entries.as_object() {
                    for (k, v) in eobj {
                        if let Some(s) = v.as_str() {
                            map.insert(k.clone(), s.to_owned());
                        }
                    }
                }
                out.insert(lang.clone(), map);
            }
        }
        out
    })
}

/// Resolves a translation key for `code`, falling back to `"en"` and finally `key` itself.
pub fn t(code: &str, key: &str) -> &'static str {
    let norm = normalize_locale(code);
    let cat = parsed_catalog();
    if let Some(val) = cat.get(norm).and_then(|m| m.get(key)).filter(|s| !s.is_empty()) {
        return val.as_str();
    }
    if let Some(val) = cat.get("en").and_then(|m| m.get(key)).filter(|s| !s.is_empty()) {
        return val.as_str();
    }
    ""
}

/// First run only (no language saved yet): switch to the Windows display language when we ship it,
/// then ask once whether to keep it or go back to English.
pub fn offer_windows_language(app: &AppWindow, store: &Arc<Settings>) {
    if cfg!(test)
        || std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_some()
        || !store.get_str("locale", "").is_empty()
        || store.switch(crate::settings::WINDOWS_LANGUAGE_ASKED)
    {
        return;
    }
    let Some(code) = crate::win::ui_language().map(|l| normalize_locale(&l)) else {
        return;
    };
    if code == "en" {
        return;
    }
    let p = app.global::<Prefs>();
    p.set_locale(code.into());
    p.set_display_language(label_for_locale(code).into());

    let lp = app.global::<LangPrompt>();
    lp.set_title(t(code, "lang_prompt_title").into());
    lp.set_body(t(code, "lang_prompt_body").replace("{page}", t(code, "nav_appearance")).into());
    lp.set_keep_label(t(code, "lang_prompt_keep").replace("{lang}", label_for_locale(code)).into());
    lp.set_visible(true);

    let s = store.clone();
    lp.on_keep(move || remember_locale(&s, code));
    let (s, weak) = (store.clone(), app.as_weak());
    lp.on_english(move || {
        remember_locale(&s, "en");
        if let Some(a) = weak.upgrade() {
            let p = a.global::<Prefs>();
            p.set_locale("en".into());
            p.set_display_language(label_for_locale("en").into());
            apply_locale(&a, "en");
        }
    });
}

fn remember_locale(store: &Settings, code: &str) {
    store.set("locale", Value::from(code));
    store.set("displayLanguage", Value::from(label_for_locale(code)));
    store.set(crate::settings::WINDOWS_LANGUAGE_ASKED.0, Value::Bool(true));
    let _ = store.save();
}

/// Localized labels for the 16 searchable nav/editor pages in `code`.
pub fn localized_page_label(code: &str, page: usize) -> &'static str {
    let key = match page {
        0 => "nav_home",
        1 => "nav_shop",
        2 => "nav_preset_flags",
        4 => "nav_integrations",
        5 => "nav_global",
        6 => "nav_mods",
        7 => "nav_fastflag",
        8 => "nav_fastflag_settings",
        9 => "nav_macro",
        10 => "nav_optimizer",
        11 => "nav_console",
        12 => "nav_appearance",
        13 => "nav_settings",
        14 => "nav_about",
        15 => "nav_fastflag_editor",
        16 => "nav_advisor",
        _ => return "",
    };
    t(code, key)
}

/// Applies the selected culture live to Slint's `Tr` global (instant, no restart).
pub fn apply_locale(app: &AppWindow, code: &str) {
    let norm = normalize_locale(code);
    let tr = app.global::<Tr>();
    let g = |k: &str| slint::SharedString::from(t(norm, k));

    tr.set_rtl(is_rtl(norm));
    tr.set_sec_play(g("sec_play"));
    tr.set_sec_core(g("sec_core"));
    tr.set_sec_configure(g("sec_configure"));
    tr.set_sec_injection(g("sec_injection"));

    tr.set_nav_home(g("nav_home"));
    tr.set_nav_shop(g("nav_shop"));
    tr.set_nav_preset_flags(g("nav_preset_flags"));
    tr.set_nav_integrations(g("nav_integrations"));
    tr.set_nav_global(g("nav_global"));
    tr.set_nav_mods(g("nav_mods"));
    tr.set_nav_fastflag(g("nav_fastflag"));
    tr.set_nav_fastflag_settings(g("nav_fastflag_settings"));
    tr.set_nav_macro(g("nav_macro"));
    tr.set_nav_optimizer(g("nav_optimizer"));
    tr.set_nav_advisor(g("nav_advisor"));
    tr.set_nav_console(g("nav_console"));
    tr.set_nav_appearance(g("nav_appearance"));
    tr.set_nav_settings(g("nav_settings"));
    tr.set_nav_about(g("nav_about"));
    tr.set_nav_fastflag_editor(g("nav_fastflag_editor"));

    tr.set_title_subtitle(g("title_subtitle"));
    tr.set_search_placeholder(g("search_placeholder"));
    tr.set_btn_save_and_launch(g("btn_save_and_launch"));
    tr.set_btn_save(g("btn_save"));
    tr.set_btn_close(g("btn_close"));
    tr.set_btn_cancel(g("btn_cancel"));
    tr.set_status_ready(g("status_ready"));

    tr.set_hdr_appearance_title(g("hdr_appearance_title"));
    tr.set_hdr_appearance_sub(g("hdr_appearance_sub"));
    tr.set_sec_language(g("sec_language"));
    tr.set_lbl_language_desc(g("lbl_language_desc"));
    tr.set_sec_visual_theme(g("sec_visual_theme"));
    tr.set_lbl_theme_preset(g("lbl_theme_preset"));
    tr.set_lbl_window_backdrop(g("lbl_window_backdrop"));
    tr.set_lbl_splash_style(g("lbl_splash_style"));
    tr.set_sec_shortcuts(g("sec_shortcuts"));
    tr.set_lbl_desktop_icon(g("lbl_desktop_icon"));
    tr.set_lbl_startmenu_icon(g("lbl_startmenu_icon"));
    tr.set_lbl_launch_roblox(g("lbl_launch_roblox"));

    tr.set_hdr_settings_title(g("hdr_settings_title"));
    tr.set_hdr_settings_sub(g("hdr_settings_sub"));
    tr.set_lbl_launch_via(g("lbl_launch_via"));
    tr.set_lbl_channel(g("lbl_channel"));
    tr.set_lbl_live_injection(g("lbl_live_injection"));
    tr.set_lbl_bg_fps(g("lbl_bg_fps"));
    tr.set_lbl_multi_roblox(g("lbl_multi_roblox"));
    tr.set_lbl_tray_icon(g("lbl_tray_icon"));
    tr.set_lbl_min_to_tray(g("lbl_min_to_tray"));
    tr.set_lbl_privacy_mode(g("lbl_privacy_mode"));
    tr.set_lbl_stream_mode(g("lbl_stream_mode"));
    tr.set_lbl_check_updates(g("lbl_check_updates"));
    tr.set_lbl_manage_versions(g("lbl_manage_versions"));

    tr.set_hdr_console_title(g("hdr_console_title"));
    tr.set_hdr_console_sub(g("hdr_console_sub"));
    tr.set_btn_apply_sync(g("btn_apply_sync"));
    tr.set_btn_restore(g("btn_restore"));
    tr.set_btn_health_check(g("btn_health_check"));
    tr.set_btn_crash_analyzer(g("btn_crash_analyzer"));

    tr.set_hdr_fastflag_title(g("hdr_fastflag_title"));
    tr.set_hdr_fastflag_sub(g("hdr_fastflag_sub"));
    tr.set_hdr_editor_title(g("hdr_editor_title"));
    tr.set_hdr_editor_sub(g("hdr_editor_sub"));
    tr.set_btn_add_flag(g("btn_add_flag"));
    tr.set_btn_import_json(g("btn_import_json"));
    tr.set_btn_export_json(g("btn_export_json"));

    tr.set_hdr_home_title(g("hdr_home_title"));
    tr.set_hdr_home_sub(g("hdr_home_sub"));
    tr.set_sec_accounts(g("sec_accounts"));
    tr.set_sec_friends(g("sec_friends"));
    tr.set_sec_join_game(g("sec_join_game"));
    tr.set_sec_games(g("sec_games"));
    tr.set_sec_continue_playing(g("sec_continue_playing"));
    tr.set_btn_launch_studio(g("btn_launch_studio"));

    tr.set_hdr_shop_title(g("hdr_shop_title"));
    tr.set_hdr_shop_sub(g("hdr_shop_sub"));

    tr.set_hdr_presets_title(g("hdr_presets_title"));
    tr.set_hdr_presets_sub(g("hdr_presets_sub"));
    tr.set_sec_my_presets(g("sec_my_presets"));
    tr.set_sec_ffm_presets(g("sec_ffm_presets"));
    tr.set_btn_apply(g("btn_apply"));
    tr.set_btn_import_copy(g("btn_import_copy"));
    tr.set_btn_save_current(g("btn_save_current"));
    tr.set_btn_delete(g("btn_delete"));

    tr.set_hdr_integrations_title(g("hdr_integrations_title"));
    tr.set_hdr_integrations_sub(g("hdr_integrations_sub"));

    tr.set_hdr_global_title(g("hdr_global_title"));
    tr.set_hdr_global_sub(g("hdr_global_sub"));

    tr.set_hdr_mods_title(g("hdr_mods_title"));
    tr.set_hdr_mods_sub(g("hdr_mods_sub"));
    tr.set_sec_custom_font(g("sec_custom_font"));
    tr.set_sec_mod_presets(g("sec_mod_presets"));
    tr.set_sec_advanced_mods(g("sec_advanced_mods"));
    tr.set_btn_open_mods_folder(g("btn_open_mods_folder"));
    tr.set_btn_sync_now(g("btn_sync_now"));
    tr.set_btn_restore_originals(g("btn_restore_originals"));
    tr.set_lbl_classic_death_sound(g("lbl_classic_death_sound"));

    tr.set_hdr_ffs_title(g("hdr_ffs_title"));
    tr.set_hdr_ffs_sub(g("hdr_ffs_sub"));

    tr.set_hdr_macro_title(g("hdr_macro_title"));
    tr.set_hdr_macro_sub(g("hdr_macro_sub"));

    tr.set_hdr_optimizer_title(g("hdr_optimizer_title"));
    tr.set_hdr_optimizer_sub(g("hdr_optimizer_sub"));

    tr.set_hdr_about_title(g("hdr_about_title"));
    tr.set_hdr_about_sub(g("hdr_about_sub"));
    tr.set_sec_credits(g("sec_credits"));
    tr.set_sec_licenses(g("sec_licenses"));

    tr.set_hdr_versions_title(g("hdr_versions_title"));
    tr.set_splash_preparing(g("splash_preparing"));
    tr.set_splash_cancel(g("splash_cancel"));
    tr.set_installer_title(g("installer_title"));
    tr.set_installer_folder(g("installer_folder"));
    tr.set_installer_portable(g("installer_portable"));
    tr.set_installer_install(g("installer_install"));
    tr.set_uninstaller_title(g("uninstaller_title"));
    tr.set_uninstaller_remove(g("uninstaller_remove"));
    tr.set_ffm_companion_title(g("ffm_companion_title"));
    tr.set_btn_export_offsets(g("btn_export_offsets"));
    crate::i18n_pages::apply(&tr, g);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_exact_26_unique_cultures() {
        assert_eq!(CULTURES.len(), 26);
        let mut codes: Vec<&str> = CULTURES.iter().map(|c| c.code).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), 26);
    }

    #[test]
    fn normalizes_legacy_and_unknown_locales() {
        assert_eq!(normalize_locale("ph"), "fil");
        assert_eq!(normalize_locale("PH"), "fil");
        assert_eq!(normalize_locale("zh"), "zh-Hans");
        assert_eq!(normalize_locale("ZH"), "zh-Hans");
        assert_eq!(normalize_locale("zh-CN"), "zh-Hans");
        assert_eq!(normalize_locale("zh-tw"), "zh-TW");
        assert_eq!(normalize_locale("es-es"), "es-ES");
        // region variants Windows reports
        assert_eq!(normalize_locale("es-MX"), "es-ES");
        assert_eq!(normalize_locale("ar-SA"), "ar-AE");
        assert_eq!(normalize_locale("tr-TR"), "tr");
        assert_eq!(normalize_locale("pt-BR"), "pt");
        assert_eq!(normalize_locale("en-GB"), "en");
        assert_eq!(normalize_locale("ar_AE"), "ar-AE");
        assert_eq!(normalize_locale("unknown-xx"), "en");
        assert_eq!(normalize_locale(""), "en");
    }

    #[test]
    fn roundtrips_all_26_cultures_by_code_and_label() {
        for c in CULTURES {
            assert_eq!(normalize_locale(c.code), c.code);
            assert_eq!(label_for_locale(c.code), c.label);
            assert_eq!(locale_for_label(c.label), c.code);
        }
    }

    #[test]
    fn all_26_cultures_load_translations_and_apply_live() {
        let cat = parsed_catalog();
        let en = cat.get("en").expect("en catalog present");
        assert!(en.len() >= 50);
        for c in CULTURES {
            assert!(cat.contains_key(c.code), "missing catalog for {}", c.code);
            for key in en.keys() {
                let val = t(c.code, key);
                assert!(!val.is_empty(), "empty translation for {}.{key}", c.code);
            }
        }
        assert_eq!(t("tr", "nav_settings"), "Ayarlar");
        assert_eq!(t("de", "nav_settings"), "Einstellungen");
        assert_eq!(t("ja", "nav_settings"), "設定");
        assert_eq!(t("ru", "nav_settings"), "Настройки");
        assert!(is_rtl("ar-AE"));
        assert!(is_rtl("he"));
        assert!(!is_rtl("en"));

        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        apply_locale(&app, "tr");
        let tr = app.global::<Tr>();
        assert_eq!(tr.get_nav_settings(), "Ayarlar");
        assert_eq!(tr.get_btn_save_and_launch(), "Kaydet ve Başlat");
        // page labels (src/i18n_pages.rs) follow the locale too
        assert_eq!(tr.get_shop_trending(), t("tr", "shop_trending"));
        assert_ne!(tr.get_shop_trending(), "Trending");
        apply_locale(&app, "ar-AE");
        assert!(tr.get_rtl());
        assert_eq!(tr.get_nav_home(), "الرئيسية");
    }

    #[test]
    fn all_26_locales_cover_all_tr_keys_non_empty() {
        let cat = parsed_catalog();
        let en = cat.get("en").expect("en catalog present");
        let required_new = [
            "hdr_home_title",
            "hdr_mods_title",
            "hdr_optimizer_title",
            "hdr_macro_title",
            "hdr_shop_title",
            "hdr_integrations_title",
            "hdr_presets_title",
            "hdr_global_title",
            "hdr_about_title",
            "hdr_versions_title",
            "splash_cancel",
            "installer_install",
            "installer_portable",
            "ffm_companion_title",
        ];
        for key in required_new {
            assert!(en.contains_key(key), "missing required en key '{key}'");
        }
        for c in CULTURES {
            let map = cat.get(c.code).unwrap_or_else(|| panic!("missing {}", c.code));
            assert_eq!(map.len(), en.len(), "key-count mismatch for {}", c.code);
            for key in en.keys() {
                let v = map.get(key).unwrap_or_else(|| panic!("missing {}.{key}", c.code));
                assert!(!v.trim().is_empty(), "blank translation {}.{key}", c.code);
            }
            if c.code != "en" {
                assert_ne!(
                    map["hdr_mods_title"], en["hdr_mods_title"],
                    "non-English locale {} should translate hdr_mods_title (or check genuine translation)",
                    c.code
                );
            }
        }
    }
}
