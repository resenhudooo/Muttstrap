//! Visual themes (8 palettes), Windows 11 DWM Mica/Acrylic/Solid backdrop, and Appearance wiring.
use crate::i18n;
use crate::settings::Settings;
use crate::win::dwm::{self, Backdrop};
use crate::{AppWindow, AppearanceState, Prefs, Theme};
use slint::{Color, ComponentHandle, ModelRc, SharedString, VecModel};
use std::rc::Rc;
use std::sync::Arc;

/// All supported theme preset names, in UI combobox order.
pub const THEME_PRESETS: [&str; 8] = [
    "Default",
    "Purple Haze",
    "Blood Red",
    "Ocean",
    "Emerald",
    "Sunset",
    "Mono",
    "Light",
];

/// All supported window backdrop names, in UI combobox order.
pub const BACKDROP_MODES: [&str; 4] = ["Default", "Mica", "Acrylic", "Solid"];

/// Full color token palette corresponding to `ui/theme.slint`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThemePalette {
    pub name: &'static str,
    pub is_light: bool,
    pub bg_base: &'static str,
    pub card: &'static str,
    pub card_border: &'static str,
    pub card_inner: &'static str,
    pub row_inner: &'static str,
    pub divider: &'static str,
    pub pill: &'static str,
    pub nav_hover: &'static str,
    pub text: &'static str,
    pub text_soft: &'static str,
    pub text_muted: &'static str,
    pub text_dim: &'static str,
    pub search_bg: &'static str,
    pub search_border: &'static str,
    pub input_bg: &'static str,
    pub btn_dark: &'static str,
    pub btn_dark_hover: &'static str,
    pub dropdown: &'static str,
    pub combo_popup: &'static str,
    pub social_border: &'static str,
    pub play: &'static str,
    pub play_hover: &'static str,
    pub play_press: &'static str,
    pub light_btn: &'static str,
    pub light_btn_hover: &'static str,
    pub light_btn_press: &'static str,
    pub light_btn_text: &'static str,
    pub dark_btn: &'static str,
    pub dark_btn_hover: &'static str,
    pub dark_btn_border: &'static str,
    pub chrome_hover: &'static str,
    pub chrome_press: &'static str,
}

/// Exact reference Default palette (matches `ui/theme.slint` 1:1).
pub const DEFAULT_PALETTE: ThemePalette = ThemePalette {
    name: "Default",
    is_light: false,
    bg_base: "#141416",
    card: "#2a2a2af0",
    card_border: "#353535",
    card_inner: "#2c2c2c",
    row_inner: "#383838",
    divider: "#38383b",
    pill: "#2b2b30",
    nav_hover: "#ffffff17",
    text: "#ffffff",
    text_soft: "#e6e6e6",
    text_muted: "#a0a0a0",
    text_dim: "#8a8a8a",
    search_bg: "#262626",
    search_border: "#4a4a4a",
    input_bg: "#333333",
    btn_dark: "#3e3e3e",
    btn_dark_hover: "#4a4a4a",
    dropdown: "#454545",
    combo_popup: "#484848",
    social_border: "#3b3b3b",
    play: "#335fff",
    play_hover: "#4a72ff",
    play_press: "#2a52e0",
    light_btn: "#e2e7eb",
    light_btn_hover: "#edf1f4",
    light_btn_press: "#d2d7db",
    light_btn_text: "#141416",
    dark_btn: "#252528",
    dark_btn_hover: "#3c3c3c",
    dark_btn_border: "#3a3a3a",
    chrome_hover: "#404040",
    chrome_press: "#505050",
};

const PALETTES: [ThemePalette; 8] = [
    DEFAULT_PALETTE,
    ThemePalette {
        name: "Purple Haze",
        bg_base: "#16111e",
        card: "#271f36f0",
        card_border: "#3e3154",
        card_inner: "#2e2440",
        row_inner: "#392d4f",
        divider: "#3c3052",
        pill: "#34284a",
        search_bg: "#221b30",
        search_border: "#534273",
        input_bg: "#302642",
        btn_dark: "#3d3054",
        btn_dark_hover: "#4c3d69",
        dropdown: "#42345c",
        combo_popup: "#493966",
        social_border: "#413359",
        play: "#8b5cf6",
        play_hover: "#a78bfa",
        play_press: "#7c3aed",
        dark_btn: "#241d33",
        dark_btn_hover: "#3a2e52",
        dark_btn_border: "#3e3154",
        chrome_hover: "#3c3052",
        chrome_press: "#4d3e69",
        ..DEFAULT_PALETTE
    },
    ThemePalette {
        name: "Blood Red",
        bg_base: "#171012",
        card: "#2b1d20f0",
        card_border: "#472c31",
        card_inner: "#322226",
        row_inner: "#3f2a2f",
        divider: "#422b30",
        pill: "#3a2429",
        search_bg: "#24181b",
        search_border: "#5c3940",
        input_bg: "#342226",
        btn_dark: "#422b30",
        btn_dark_hover: "#54373d",
        dropdown: "#472e34",
        combo_popup: "#50343a",
        social_border: "#452c31",
        play: "#dc2626",
        play_hover: "#ef4444",
        play_press: "#b91c1c",
        dark_btn: "#26191c",
        dark_btn_hover: "#3f2a2f",
        dark_btn_border: "#472c31",
        chrome_hover: "#422b30",
        chrome_press: "#54373d",
        ..DEFAULT_PALETTE
    },
    ThemePalette {
        name: "Ocean",
        bg_base: "#0e151d",
        card: "#1a2736f0",
        card_border: "#2a3e54",
        card_inner: "#1f2f40",
        row_inner: "#273b50",
        divider: "#283c52",
        pill: "#203347",
        search_bg: "#16222e",
        search_border: "#36506b",
        input_bg: "#213245",
        btn_dark: "#293e54",
        btn_dark_hover: "#344e69",
        dropdown: "#2d445c",
        combo_popup: "#334d68",
        social_border: "#2b4057",
        play: "#0ea5e9",
        play_hover: "#38bdf8",
        play_press: "#0284c7",
        dark_btn: "#172330",
        dark_btn_hover: "#263a4f",
        dark_btn_border: "#2a3e54",
        chrome_hover: "#283c52",
        chrome_press: "#344e69",
        ..DEFAULT_PALETTE
    },
    ThemePalette {
        name: "Emerald",
        bg_base: "#0e1714",
        card: "#1a2b25f0",
        card_border: "#2a453b",
        card_inner: "#1f332c",
        row_inner: "#274037",
        divider: "#284238",
        pill: "#203830",
        search_bg: "#16241f",
        search_border: "#36594c",
        input_bg: "#21362e",
        btn_dark: "#294239",
        btn_dark_hover: "#345448",
        dropdown: "#2d4a3f",
        combo_popup: "#335448",
        social_border: "#2b453b",
        play: "#10b981",
        play_hover: "#34d399",
        play_press: "#059669",
        dark_btn: "#172620",
        dark_btn_hover: "#263d34",
        dark_btn_border: "#2a453b",
        chrome_hover: "#284238",
        chrome_press: "#345448",
        ..DEFAULT_PALETTE
    },
    ThemePalette {
        name: "Sunset",
        bg_base: "#1a1310",
        card: "#2e211bf0",
        card_border: "#4a352b",
        card_inner: "#362720",
        row_inner: "#453229",
        divider: "#47332a",
        pill: "#3d2b23",
        search_bg: "#261b16",
        search_border: "#614538",
        input_bg: "#382820",
        btn_dark: "#47332a",
        btn_dark_hover: "#594035",
        dropdown: "#4d382e",
        combo_popup: "#573f34",
        social_border: "#4a352b",
        play: "#f97316",
        play_hover: "#fb923c",
        play_press: "#ea580c",
        dark_btn: "#291d17",
        dark_btn_hover: "#423027",
        dark_btn_border: "#4a352b",
        chrome_hover: "#47332a",
        chrome_press: "#594035",
        ..DEFAULT_PALETTE
    },
    ThemePalette {
        name: "Mono",
        bg_base: "#101010",
        card: "#202020f0",
        card_border: "#343434",
        card_inner: "#262626",
        row_inner: "#303030",
        divider: "#343434",
        pill: "#2c2c2c",
        search_bg: "#1c1c1c",
        search_border: "#4a4a4a",
        input_bg: "#292929",
        btn_dark: "#363636",
        btn_dark_hover: "#454545",
        dropdown: "#3d3d3d",
        combo_popup: "#444444",
        social_border: "#383838",
        play: "#737373",
        play_hover: "#8a8a8a",
        play_press: "#595959",
        dark_btn: "#1f1f1f",
        dark_btn_hover: "#333333",
        dark_btn_border: "#383838",
        chrome_hover: "#383838",
        chrome_press: "#4a4a4a",
        ..DEFAULT_PALETTE
    },
    ThemePalette {
        name: "Light",
        is_light: true,
        bg_base: "#f3f4f6",
        card: "#ffffffeb",
        card_border: "#d1d5db",
        card_inner: "#f9fafb",
        row_inner: "#eef0f3",
        divider: "#d1d5db",
        pill: "#e5e7eb",
        nav_hover: "#00000012",
        text: "#111827",
        text_soft: "#1f2937",
        text_muted: "#4b5563",
        text_dim: "#6b7280",
        search_bg: "#ffffff",
        search_border: "#cbd5e1",
        input_bg: "#ffffff",
        btn_dark: "#e5e7eb",
        btn_dark_hover: "#d1d5db",
        dropdown: "#e5e7eb",
        combo_popup: "#ffffff",
        social_border: "#cbd5e1",
        play: "#2563eb",
        play_hover: "#3b82f6",
        play_press: "#1d4ed8",
        light_btn: "#1f2937",
        light_btn_hover: "#374151",
        light_btn_press: "#111827",
        light_btn_text: "#ffffff",
        dark_btn: "#e5e7eb",
        dark_btn_hover: "#d1d5db",
        dark_btn_border: "#cbd5e1",
        chrome_hover: "#e5e7eb",
        chrome_press: "#d1d5db",
    },
];

/// Parses `#RRGGBB` or `#RRGGBBAA` into a `slint::Color`.
pub fn parse_hex_color(hex: &str) -> Option<Color> {
    let h = hex.trim().strip_prefix('#')?;
    match h.len() {
        6 => {
            let r = u8::from_str_radix(&h[0..2], 16).ok()?;
            let g = u8::from_str_radix(&h[2..4], 16).ok()?;
            let b = u8::from_str_radix(&h[4..6], 16).ok()?;
            Some(Color::from_rgb_u8(r, g, b))
        }
        8 => {
            let r = u8::from_str_radix(&h[0..2], 16).ok()?;
            let g = u8::from_str_radix(&h[2..4], 16).ok()?;
            let b = u8::from_str_radix(&h[4..6], 16).ok()?;
            let a = u8::from_str_radix(&h[6..8], 16).ok()?;
            Some(Color::from_argb_u8(a, r, g, b))
        }
        _ => None,
    }
}

/// Looks up a palette by preset name, falling back to `"Default"`.
pub fn palette_by_name(name: &str) -> &'static ThemePalette {
    let trimmed = name.trim();
    PALETTES.iter().find(|p| p.name.eq_ignore_ascii_case(trimmed)).unwrap_or(&PALETTES[0])
}

/// Normalizes a backdrop name to one of `"Default" | "Mica" | "Acrylic" | "Solid"`.
pub fn normalize_backdrop(name: &str) -> &'static str {
    Backdrop::from_name(name).as_str()
}

fn color(hex: &str) -> Color {
    parse_hex_color(hex).expect("built-in theme palette hex must be valid")
}

/// Applies the selected theme palette to the Slint `Theme` global live.
pub fn apply_theme(app: &AppWindow, preset_name: &str) {
    let pal = palette_by_name(preset_name);
    let t = app.global::<Theme>();
    t.set_bg_base(color(pal.bg_base));
    t.set_card(color(pal.card));
    t.set_card_border(color(pal.card_border));
    t.set_card_inner(color(pal.card_inner));
    t.set_row_inner(color(pal.row_inner));
    t.set_divider(color(pal.divider));
    t.set_pill(color(pal.pill));
    t.set_nav_hover(color(pal.nav_hover));
    t.set_text(color(pal.text));
    t.set_text_soft(color(pal.text_soft));
    t.set_text_muted(color(pal.text_muted));
    t.set_text_dim(color(pal.text_dim));
    t.set_search_bg(color(pal.search_bg));
    t.set_search_border(color(pal.search_border));
    t.set_input_bg(color(pal.input_bg));
    t.set_btn_dark(color(pal.btn_dark));
    t.set_btn_dark_hover(color(pal.btn_dark_hover));
    t.set_dropdown(color(pal.dropdown));
    t.set_combo_popup(color(pal.combo_popup));
    t.set_social_border(color(pal.social_border));
    t.set_play(color(pal.play));
    t.set_play_hover(color(pal.play_hover));
    t.set_play_press(color(pal.play_press));
    t.set_light_btn(color(pal.light_btn));
    t.set_light_btn_hover(color(pal.light_btn_hover));
    t.set_light_btn_press(color(pal.light_btn_press));
    t.set_light_btn_text(color(pal.light_btn_text));
    t.set_dark_btn(color(pal.dark_btn));
    t.set_dark_btn_hover(color(pal.dark_btn_hover));
    t.set_dark_btn_border(color(pal.dark_btn_border));
    t.set_chrome_hover(color(pal.chrome_hover));
    t.set_chrome_press(color(pal.chrome_press));
}

/// Applies the DWM backdrop attribute and updates `show_bg_image` on `AppWindow`.
/// For `Mica` / `Acrylic`, hides `bg.png` only when `DwmSetWindowAttribute` succeeds (`0`);
/// on Windows 10 (where it fails), falls back cleanly with `bg.png` visible.
pub fn apply_backdrop(app: &AppWindow, backdrop_name: &str, preset_name: &str) {
    let pal = palette_by_name(preset_name);
    let mode = Backdrop::from_name(backdrop_name);
    let dark_mode = !pal.is_light;
    let dwm_ok = dwm::apply_backdrop(mode, dark_mode);

    let show_bg = match mode {
        Backdrop::Default => !pal.is_light,
        Backdrop::Solid => false,
        Backdrop::Mica | Backdrop::Acrylic => !dwm_ok && !pal.is_light,
    };
    app.set_show_bg_image(show_bg);
}

/// Populates combobox option models and hooks live Appearance selectors.
pub fn wire(app: &AppWindow, _store: &Arc<Settings>) {
    let state = app.global::<AppearanceState>();

    let langs: Vec<SharedString> = i18n::all_labels().into_iter().map(SharedString::from).collect();
    state.set_languages(ModelRc::from(Rc::new(VecModel::from(langs))));

    let themes: Vec<SharedString> = THEME_PRESETS.iter().copied().map(SharedString::from).collect();
    state.set_themes(ModelRc::from(Rc::new(VecModel::from(themes))));

    let backdrops: Vec<SharedString> = BACKDROP_MODES.iter().copied().map(SharedString::from).collect();
    state.set_backdrops(ModelRc::from(Rc::new(VecModel::from(backdrops))));

    let splash_styles: Vec<SharedString> =
        crate::splash::SPLASH_STYLES.iter().copied().map(SharedString::from).collect();
    state.set_splash_styles(ModelRc::from(Rc::new(VecModel::from(splash_styles))));

    // Apply initial locale + theme + backdrop loaded into Prefs
    let p = app.global::<Prefs>();
    let initial_locale = p.get_locale().to_string();
    i18n::apply_locale(app, &initial_locale);
    let initial_theme = p.get_theme_preset().to_string();
    let initial_backdrop = p.get_window_backdrop().to_string();
    apply_theme(app, &initial_theme);
    apply_backdrop(app, &initial_backdrop, &initial_theme);

    // Re-apply DWM backdrop briefly after the window is shown so its HWND is guaranteed to exist.
    if std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none() {
        let weak = app.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(120), move || {
            let Some(a) = weak.upgrade() else { return };
            let p = a.global::<Prefs>();
            apply_backdrop(&a, &p.get_window_backdrop(), &p.get_theme_preset());
        });
    }

    let weak = app.as_weak();
    state.on_theme_selected(move |preset| {
        let Some(a) = weak.upgrade() else { return };
        let p = a.global::<Prefs>();
        p.set_theme_preset(preset.clone());
        apply_theme(&a, &preset);
        apply_backdrop(&a, &p.get_window_backdrop(), &preset);
    });

    let weak = app.as_weak();
    state.on_backdrop_selected(move |backdrop| {
        let Some(a) = weak.upgrade() else { return };
        let p = a.global::<Prefs>();
        p.set_window_backdrop(backdrop.clone());
        apply_backdrop(&a, &backdrop, &p.get_theme_preset());
    });

    let weak = app.as_weak();
    state.on_language_selected(move |label| {
        let Some(a) = weak.upgrade() else { return };
        let p = a.global::<Prefs>();
        let code = i18n::locale_for_label(&label);
        p.set_locale(code.into());
        p.set_display_language(i18n::label_for_locale(code).into());
        i18n::apply_locale(&a, code);
    });

    let weak = app.as_weak();
    state.on_splash_style_selected(move |style| {
        let Some(a) = weak.upgrade() else { return };
        let p = a.global::<Prefs>();
        p.set_splash_style(crate::splash::normalize_style(&style).into());
    });

    wire_splash_designer(app);
}

/// Splash icon picker, colour parsing and the preview's custom icon.
fn wire_splash_designer(app: &AppWindow) {
    use crate::splash;
    let state = app.global::<AppearanceState>();
    let icons: Vec<SharedString> = splash::ICON_CHOICES.iter().copied().map(SharedString::from).collect();
    state.set_splash_icons(ModelRc::from(Rc::new(VecModel::from(icons))));
    if let Some(img) = splash::load_icon(&app.global::<Prefs>().get_splash_icon_path()) {
        state.set_splash_custom_icon(img);
    }

    state.on_parse_color(|hex, fallback| {
        splash::parse_hex_color(&hex).map_or(fallback, |(r, g, b)| slint::Color::from_rgb_u8(r, g, b))
    });

    let weak = app.as_weak();
    state.on_browse_splash_icon(move || {
        let Some(a) = weak.upgrade() else { return };
        let (p, st) = (a.global::<Prefs>(), a.global::<AppearanceState>());
        let picked = crate::win::file_dialog::pick_file("Choose a splash icon", "Images (*.png;*.jpg;*.jpeg)\0*.png;*.jpg;*.jpeg\0");
        let Some(picked) = picked else {
            // cancelled with no icon on file: fall back so "Custom" never points at nothing
            if p.get_splash_icon_path().is_empty() {
                p.set_splash_icon("Muttstrap".into());
            }
            return;
        };
        match splash::import_icon(std::path::Path::new(&picked)) {
            Ok(stored) => {
                let path = stored.to_string_lossy().into_owned();
                if let Some(img) = splash::load_icon(&path) {
                    st.set_splash_custom_icon(img);
                }
                p.set_splash_icon_path(path.into());
                p.set_splash_icon("Custom".into());
                st.set_splash_icon_error("".into());
            }
            Err(e) => st.set_splash_icon_error(e.into()),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_parser_handles_rgb_rgba_and_invalid() {
        let c = parse_hex_color("#141416").unwrap();
        assert_eq!((c.red(), c.green(), c.blue(), c.alpha()), (0x14, 0x14, 0x16, 0xff));

        let glass = parse_hex_color("#2a2a2af0").unwrap();
        assert_eq!((glass.red(), glass.green(), glass.blue(), glass.alpha()), (0x2a, 0x2a, 0x2a, 0xf0));

        let accent = parse_hex_color("#335fff").unwrap();
        assert_eq!((accent.red(), accent.green(), accent.blue(), accent.alpha()), (0x33, 0x5f, 0xff, 0xff));

        assert_eq!(parse_hex_color("141416"), None);
        assert_eq!(parse_hex_color("#12345"), None);
        assert_eq!(parse_hex_color("#zzzzzz"), None);
    }

    #[test]
    fn default_palette_matches_exact_reference_pixel_tokens() {
        let p = palette_by_name("Default");
        assert_eq!(p.bg_base, "#141416");
        assert_eq!(p.card, "#2a2a2af0");
        assert_eq!(p.card_border, "#353535");
        assert_eq!(p.play, "#335fff");
        assert_eq!(p.text, "#ffffff");
        assert_eq!(p.text_muted, "#a0a0a0");
        assert_eq!(p.dropdown, "#454545");
        assert!(!p.is_light);
    }

    #[test]
    fn all_8_presets_parse_cleanly() {
        assert_eq!(THEME_PRESETS.len(), 8);
        for name in THEME_PRESETS {
            let p = palette_by_name(name);
            assert_eq!(p.name, name);
            for hex in [
                p.bg_base,
                p.card,
                p.card_border,
                p.card_inner,
                p.row_inner,
                p.divider,
                p.pill,
                p.nav_hover,
                p.text,
                p.text_soft,
                p.text_muted,
                p.text_dim,
                p.search_bg,
                p.search_border,
                p.input_bg,
                p.btn_dark,
                p.btn_dark_hover,
                p.dropdown,
                p.combo_popup,
                p.social_border,
                p.play,
                p.play_hover,
                p.play_press,
                p.light_btn,
                p.light_btn_hover,
                p.light_btn_press,
                p.light_btn_text,
                p.dark_btn,
                p.dark_btn_hover,
                p.dark_btn_border,
                p.chrome_hover,
                p.chrome_press,
            ] {
                assert!(parse_hex_color(hex).is_some(), "{name} invalid hex {hex}");
            }
        }
        assert_eq!(palette_by_name("nonexistent").name, "Default");
    }

    #[test]
    fn backdrop_normalization() {
        assert_eq!(normalize_backdrop("Mica"), "Mica");
        assert_eq!(normalize_backdrop("Acrylic"), "Acrylic");
        assert_eq!(normalize_backdrop("Solid"), "Solid");
        assert_eq!(normalize_backdrop("Default"), "Default");
        assert_eq!(normalize_backdrop("Unknown"), "Default");
    }
}
