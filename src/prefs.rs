//! Bridges the Slint `Prefs` global and settings.json. Values persist on Save, as in Masterstrap.
use crate::appearance;
use crate::fastflags::{self, combo_index, toggle_default, ASYNC_TAGS, CPU_TAGS, DYNRES_TAGS, FFS, NO_TEXTURE_MODES};
use crate::i18n;
use crate::settings::{self, Settings};
use crate::{AppWindow, Prefs};
use serde_json::Value;
use slint::ComponentHandle;

/// FastFlag Settings toggles: (Masterstrap state key, Prefs getter, Prefs setter).
macro_rules! each_ffs_toggle {
    ($m:ident) => {
        $m!("FFSHyperThreadingToggle", get_ffs_hyper_threading, set_ffs_hyper_threading);
        $m!("FFSAvoidSleepToggle", get_ffs_avoid_sleep, set_ffs_avoid_sleep);
        $m!("FFSOptimizeCFrameToggle", get_ffs_optimize_cframe, set_ffs_optimize_cframe);
        $m!("FFSMemoryProbingToggle", get_ffs_memory_probing, set_ffs_memory_probing);
        $m!("FFSFasterSpeedPhysicsToggle", get_ffs_faster_physics, set_ffs_faster_physics);
        $m!("FFSEnableGraySkyToggle", get_ffs_gray_sky, set_ffs_gray_sky);
        $m!("FFSFixDisplayScalingToggle", get_ffs_fix_dpi, set_ffs_fix_dpi);
        $m!("FFSMinimalRenderingToggle", get_ffs_minimal_rendering, set_ffs_minimal_rendering);
        $m!("FFSLowPolyMeshesToggle", get_ffs_low_poly, set_ffs_low_poly);
        $m!("FFSLessLagToggle", get_ffs_less_lag, set_ffs_less_lag);
        $m!("FFSNoPayloadLimitToggle", get_ffs_no_payload, set_ffs_no_payload);
        $m!("FFSLargeReplicatorToggle", get_ffs_large_replicator, set_ffs_large_replicator);
        $m!("FFSBetterPacketToggle", get_ffs_better_packet, set_ffs_better_packet);
        $m!("FFSDisableTelemetryToggle", get_ffs_disable_telemetry, set_ffs_disable_telemetry);
        $m!("FFSDisableAdsToggle", get_ffs_disable_ads, set_ffs_disable_ads);
        $m!("FFSBlockTencentToggle", get_ffs_block_tencent, set_ffs_block_tencent);
        $m!("FFSNoGuiBlurToggle", get_ffs_no_gui_blur, set_ffs_no_gui_blur);
        $m!("FFSUnlimitedZoomToggle", get_ffs_unlimited_zoom, set_ffs_unlimited_zoom);
        $m!("FFSCustomDisconnectToggle", get_ffs_custom_disconnect, set_ffs_custom_disconnect);
    };
}

/// Combo labels shown on the FastFlag Settings page, index-aligned with the tags in fastflags.rs.
const SCREEN_SIZES: [&str; 13] = [
    "Default", "3840x2160 (4K)", "2560x1440 (2K)", "1920x1080", "1536x864", "1440x810", "1280x720", "1152x648",
    "1096x616", "960x540", "852x480", "768x432", "696x392",
];

fn unit_label(tag: &str, one: &str, many: &str) -> String {
    match tag {
        "Automatic" => tag.into(),
        "1" => format!("1 {one}"),
        n => format!("{n} {many}"),
    }
}

/// (state key, tags, label for tag)
type Combo = (&'static str, &'static [&'static str], fn(&str) -> String);

fn ffs_combos() -> [Combo; 4] {
    [
        ("FFSForceLogicalProcessorsCombo", &CPU_TAGS, |t| unit_label(t, "Core", "Cores")),
        ("FFSForceAsyncThreadsCombo", &ASYNC_TAGS, |t| unit_label(t, "Thread", "Threads")),
        ("FFSRobloxResolutionCombo", &SCREEN_SIZES, |t| t.into()),
        ("FFSDynamicResCombo", &DYNRES_TAGS, |t| t.into()),
    ]
}

const RS: &str = "renderingSettings";
const MSAA: [&str; 5] = ["Automatic", "Off", "2x", "4x", "8x"];
/// (stored value, combo label)
// ShadowMap is not offered: no allowlisted flag can force it, so it only wrote default values
const LIGHTING: [(&str, &str); 3] = [("Automatic", "Chosen by game"), ("Voxel", "Voxel"), ("Future", "Future")];

fn r_bool(s: &Settings, f: &str) -> bool {
    s.get_field(RS, f).is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

fn r_str(s: &Settings, f: &str) -> String {
    s.get_field(RS, f).unwrap_or_else(|| "Automatic".into())
}

/// Settings > "After Roblox starts": (settings.json `afterLaunch` value, label). First is the default.
pub const AFTER_LAUNCH: [(&str, &str); 3] =
    [("return", "Hide, then come back"), ("stay", "Stay open"), ("close", "Close Muttstrap")];

pub fn load(app: &AppWindow, s: &Settings) {
    let p = app.global::<Prefs>();
    p.set_allow_manage_fast_flags(s.switch(settings::MANAGE_FAST_FLAGS));
    p.set_vanilla_no_flags(s.switch(settings::VANILLA_NO_FLAGS));
    p.set_compact_flag_names(s.switch(settings::COMPACT_FLAG_NAMES));
    p.set_primary_injector_ffm(s.switch(settings::PRIMARY_INJECTOR_FFM));
    p.set_fps_limit(settings::fps_limit(s).to_string().into());
    p.set_mesh_detail(r_bool(s, "meshDetailEnabled"));
    let msaa = r_str(s, "msaaQuality");
    p.set_msaa(if MSAA.contains(&msaa.as_str()) { msaa.as_str() } else { "Automatic" }.into());
    let light = r_str(s, "preferredLightingTechnology");
    p.set_lighting(LIGHTING.iter().find(|(v, _)| *v == light).map_or(LIGHTING[0].1, |(_, l)| *l).into());
    p.set_preserve_quality(r_bool(s, "preserveRenderingQuality"));
    p.set_disable_shadows(r_bool(s, "disablePlayerShadows"));
    p.set_disable_postfx(r_bool(s, "disablePostProcessingEffects"));
    p.set_disable_terrain(r_bool(s, "disableTerrainTextures"));
    p.set_protocol_interception(s.switch(settings::PROTOCOL_INTERCEPTION));
    p.set_force_live_channel(s.switch(settings::FORCE_LIVE_CHANNEL));
    p.set_live_injection(s.switch(settings::LIVE_FAST_FLAGS));
    p.set_bg_fps_limiter(s.get_bool("backgroundFpsLimiterEnabled", false));
    p.set_multi_instance(s.switch(settings::MULTI_INSTANCE));
    p.set_confirm_launches(s.switch(settings::CONFIRM_LAUNCHES));
    p.set_background_updates(s.switch(settings::BACKGROUND_UPDATES));
    p.set_tray_icon_enabled(s.get_bool("trayIconEnabled", true));
    p.set_minimize_to_tray(s.get_bool("minimizeToTray", false));
    let after = s.get_str("afterLaunch", AFTER_LAUNCH[0].0);
    p.set_after_launch(AFTER_LAUNCH.iter().find(|(k, _)| *k == after).map_or(AFTER_LAUNCH[0].1, |(_, l)| *l).into());
    p.set_proxy_mode(crate::http::ProxyMode::parse(&s.get_str("proxyMode", "System")).as_str().into());
    p.set_proxy_url(s.get_str("proxyUrl", "").into());
    p.set_studio_protocol_interception(s.get_bool("studioProtocolInterceptionEnabled", false));
    p.set_ffm_companion_enabled(s.switch(settings::FFM_COMPANION));
    let ffm_mode_label = match crate::ffm_bridge::merge_mode(s) {
        crate::ffm_bridge::FlagMergeMode::FfmWins => "FFM Wins",
        crate::ffm_bridge::FlagMergeMode::MuttstrapWins => "Muttstrap Wins",
        crate::ffm_bridge::FlagMergeMode::Off => "Off",
    };
    p.set_ffm_merge_mode(ffm_mode_label.into());
    p.set_ffm_force_live(s.switch(settings::FFM_FORCE_LIVE));
    p.set_ffm_sync_presets(s.switch(settings::FFM_SYNC_PRESETS));
    p.set_live_watchdog(s.switch(settings::LIVE_WATCHDOG));
    p.set_live_watchdog_interval(crate::live_flags::watchdog_interval_secs(s).to_string().into());
    p.set_live_reapply_hotkey(s.get_str(settings::LIVE_REAPPLY_HOTKEY_KEY, "").into());
    p.set_launch_on_startup(s.get_bool("launchOnStartup", false));
    crate::http::sync_from_settings(s);
    let raw_locale = s.get_str("locale", "");
    let norm_locale = if raw_locale.is_empty() {
        i18n::locale_for_label(&s.get_str("displayLanguage", "English"))
    } else {
        i18n::normalize_locale(&raw_locale)
    };
    p.set_locale(norm_locale.into());
    p.set_display_language(i18n::label_for_locale(norm_locale).into());
    p.set_theme_preset(appearance::palette_by_name(&s.get_str("themePreset", "Default")).name.into());
    p.set_window_backdrop(appearance::normalize_backdrop(&s.get_str("windowBackdrop", "Default")).into());
    p.set_splash_style(crate::splash::normalize_style(&s.get_str("splashStyle", "Fluent Dark")).into());
    load_splash_look(&p, s);
    p.set_desktop_shortcut(s.get_bool("desktopShortcutEnabled", false));
    p.set_startmenu_shortcut(s.get_bool("startMenuShortcutEnabled", false));
    p.set_launch_roblox_shortcut(s.get_bool("launchRobloxShortcutEnabled", false));

    p.set_display_fps(s.get_bool("fpsCounter", false));
    let ffs_on = |k: &str| s.get_field(FFS, k).map_or(toggle_default(k), |v| v.eq_ignore_ascii_case("true"));
    macro_rules! ld {
        ($k:literal, $g:ident, $set:ident) => {
            p.$set(ffs_on($k));
        };
    }
    each_ffs_toggle!(ld);
    let [cpu, asy, scr, dyn_] = ffs_combos().map(|(k, tags, label)| label(tags[combo_index(s.get_field(FFS, k).as_deref(), tags)]));
    p.set_ffs_cpu(cpu.into());
    p.set_ffs_async(asy.into());
    p.set_ffs_screen_size(scr.into());
    p.set_ffs_dynres(dyn_.into());
    p.set_ffs_disconnect_text(s.get_field(FFS, "FFSCustomDisconnectText").unwrap_or_default().into());
    let mode = s.get_str("noTextureMode", "");
    let on = s.get_bool("noTextureEnabled", false) && NO_TEXTURE_MODES[1..].contains(&mode.as_str());
    p.set_no_texture(if on { mode.as_str() } else { "Default" }.into());
}

/// Splash title, icon and custom colours: settings.json -> Prefs (normalized).
fn load_splash_look(p: &Prefs<'_>, s: &Settings) {
    use crate::splash::{self as sp, normalize_hex};
    p.set_splash_title(sp::normalize_title(&s.get_str(sp::TITLE_KEY, sp::DEFAULT_TITLE)).into());
    p.set_splash_icon(sp::normalize_icon(&s.get_str(sp::ICON_KEY, "Muttstrap")).into());
    p.set_splash_icon_path(s.get_str(sp::ICON_PATH_KEY, "").into());
    p.set_splash_surface(normalize_hex(&s.get_str(sp::SURFACE_KEY, sp::DEFAULT_SURFACE), sp::DEFAULT_SURFACE).into());
    p.set_splash_text(normalize_hex(&s.get_str(sp::TEXT_KEY, sp::DEFAULT_TEXT), sp::DEFAULT_TEXT).into());
    p.set_splash_accent(normalize_hex(&s.get_str(sp::ACCENT_KEY, sp::DEFAULT_ACCENT), sp::DEFAULT_ACCENT).into());
    p.set_splash_square(s.get_bool(sp::SQUARE_KEY, false));
}

/// Prefs -> settings.json for the splash look; invalid colours fall back to the defaults.
fn store_splash_look(p: &Prefs<'_>, s: &Settings) {
    use crate::splash::{self as sp, normalize_hex};
    let put = |k: &str, d: &str, v: String| {
        if s.get_str(k, d) != v {
            s.set(k, Value::from(v));
        }
    };
    put(sp::TITLE_KEY, sp::DEFAULT_TITLE, sp::normalize_title(&p.get_splash_title()));
    put(sp::ICON_KEY, "Muttstrap", sp::normalize_icon(&p.get_splash_icon()).to_owned());
    put(sp::ICON_PATH_KEY, "", p.get_splash_icon_path().trim().to_owned());
    put(sp::SURFACE_KEY, sp::DEFAULT_SURFACE, normalize_hex(&p.get_splash_surface(), sp::DEFAULT_SURFACE));
    put(sp::TEXT_KEY, sp::DEFAULT_TEXT, normalize_hex(&p.get_splash_text(), sp::DEFAULT_TEXT));
    put(sp::ACCENT_KEY, sp::DEFAULT_ACCENT, normalize_hex(&p.get_splash_accent(), sp::DEFAULT_ACCENT));
    if s.get_bool(sp::SQUARE_KEY, false) != p.get_splash_square() {
        s.set(sp::SQUARE_KEY, Value::Bool(p.get_splash_square()));
    }
    load_splash_look(p, s); // show what was actually kept
}

/// Stages changed values; only keys whose value differs are written, so the file keeps only what the user set.
pub fn store(app: &AppWindow, s: &Settings) {
    let p = app.global::<Prefs>();
    let b = |k: &str, d: bool, v: bool| {
        if s.get_bool(k, d) != v {
            s.set(k, Value::Bool(v))
        }
    };
    let sw = |(k, d): settings::Switch, v: bool| b(k, d, v);
    sw(settings::MANAGE_FAST_FLAGS, p.get_allow_manage_fast_flags());
    sw(settings::VANILLA_NO_FLAGS, p.get_vanilla_no_flags());
    sw(settings::COMPACT_FLAG_NAMES, p.get_compact_flag_names());
    sw(settings::PRIMARY_INJECTOR_FFM, p.get_primary_injector_ffm());
    sw(settings::PROTOCOL_INTERCEPTION, p.get_protocol_interception());
    sw(settings::FORCE_LIVE_CHANNEL, p.get_force_live_channel());
    sw(settings::LIVE_FAST_FLAGS, p.get_live_injection());
    b("backgroundFpsLimiterEnabled", false, p.get_bg_fps_limiter());
    sw(settings::MULTI_INSTANCE, p.get_multi_instance());
    sw(settings::CONFIRM_LAUNCHES, p.get_confirm_launches());
    sw(settings::BACKGROUND_UPDATES, p.get_background_updates());
    b("trayIconEnabled", true, p.get_tray_icon_enabled());
    b("minimizeToTray", false, p.get_minimize_to_tray());
    let want_after = AFTER_LAUNCH.iter().find(|(_, l)| *l == p.get_after_launch().as_str()).map_or(AFTER_LAUNCH[0].0, |(k, _)| *k);
    if s.get_str("afterLaunch", AFTER_LAUNCH[0].0) != want_after {
        s.set("afterLaunch", Value::from(want_after));
    }
    sw(settings::FFM_COMPANION, p.get_ffm_companion_enabled());
    sw(settings::FFM_FORCE_LIVE, p.get_ffm_force_live());
    sw(settings::FFM_SYNC_PRESETS, p.get_ffm_sync_presets());
    let want_ffm_mode = match p.get_ffm_merge_mode().as_str() {
        "Muttstrap Wins" => "muttstrap_wins",
        "Off" => "off",
        _ => "ffm_wins",
    };
    if crate::ffm_bridge::merge_mode(s).as_str() != want_ffm_mode {
        s.set(settings::FFM_MERGE_MODE_KEY, Value::from(want_ffm_mode));
    }
    sw(settings::LIVE_WATCHDOG, p.get_live_watchdog());
    let wd_secs = p.get_live_watchdog_interval().trim().parse::<i32>().unwrap_or(5).clamp(2, 30);
    if s.get_i32(settings::LIVE_WATCHDOG_INTERVAL_KEY, 5) != wd_secs {
        s.set(settings::LIVE_WATCHDOG_INTERVAL_KEY, Value::from(wd_secs));
    }
    let hk = p.get_live_reapply_hotkey().trim().to_ascii_uppercase();
    if s.get_str(settings::LIVE_REAPPLY_HOTKEY_KEY, "") != hk {
        s.set(settings::LIVE_REAPPLY_HOTKEY_KEY, Value::from(hk));
    }
    let want_proxy_mode = crate::http::ProxyMode::parse(&p.get_proxy_mode()).as_str();
    if crate::http::ProxyMode::parse(&s.get_str("proxyMode", "System")).as_str() != want_proxy_mode {
        s.set("proxyMode", Value::from(want_proxy_mode));
    }
    let want_proxy_url = p.get_proxy_url().trim().to_owned();
    if s.get_str("proxyUrl", "") != want_proxy_url {
        s.set("proxyUrl", Value::from(want_proxy_url));
    }
    b("studioProtocolInterceptionEnabled", false, p.get_studio_protocol_interception());
    b("launchOnStartup", false, p.get_launch_on_startup());
    crate::http::sync_from_settings(s);
    let cur_raw_locale = s.get_str("locale", "");
    let cur_locale = if cur_raw_locale.is_empty() {
        i18n::locale_for_label(&s.get_str("displayLanguage", "English"))
    } else {
        i18n::normalize_locale(&cur_raw_locale)
    };
    let want_locale = i18n::normalize_locale(&p.get_locale());
    if cur_locale != want_locale {
        s.set("locale", Value::from(want_locale));
        s.set("displayLanguage", Value::from(i18n::label_for_locale(want_locale)));
    }
    let cur_theme = appearance::palette_by_name(&s.get_str("themePreset", "Default")).name;
    let want_theme = appearance::palette_by_name(&p.get_theme_preset()).name;
    if cur_theme != want_theme {
        s.set("themePreset", Value::from(want_theme));
    }
    let cur_backdrop = appearance::normalize_backdrop(&s.get_str("windowBackdrop", "Default"));
    let want_backdrop = appearance::normalize_backdrop(&p.get_window_backdrop());
    if cur_backdrop != want_backdrop {
        s.set("windowBackdrop", Value::from(want_backdrop));
    }
    let cur_splash = crate::splash::normalize_style(&s.get_str("splashStyle", "Fluent Dark"));
    let want_splash = crate::splash::normalize_style(&p.get_splash_style());
    if cur_splash != want_splash {
        s.set("splashStyle", Value::from(want_splash));
    }
    store_splash_look(&p, s);
    b("desktopShortcutEnabled", false, p.get_desktop_shortcut());
    b("startMenuShortcutEnabled", false, p.get_startmenu_shortcut());
    b("launchRobloxShortcutEnabled", false, p.get_launch_roblox_shortcut());

    // unparseable input keeps the previous limit; the field then shows the effective (clamped) value
    if let Ok(n) = p.get_fps_limit().trim().parse::<i32>() {
        if n.clamp(1, 9999) != settings::fps_limit(s) {
            settings::set_fps_limit(s, n);
        }
    }
    p.set_fps_limit(settings::fps_limit(s).to_string().into());

    let rb = |f: &str, v: bool| {
        if r_bool(s, f) != v {
            s.set_field(RS, f, Value::Bool(v))
        }
    };
    rb("meshDetailEnabled", p.get_mesh_detail());
    rb("preserveRenderingQuality", p.get_preserve_quality());
    rb("disablePlayerShadows", p.get_disable_shadows());
    rb("disablePostProcessingEffects", p.get_disable_postfx());
    rb("disableTerrainTextures", p.get_disable_terrain());
    let rs = |f: &str, v: &str| {
        if r_str(s, f) != v {
            s.set_field(RS, f, Value::from(v))
        }
    };
    rs("msaaQuality", &p.get_msaa());
    let label = p.get_lighting();
    rs("preferredLightingTechnology", LIGHTING.iter().find(|(_, l)| *l == label.as_str()).map_or("Automatic", |(v, _)| *v));

    b("fpsCounter", false, p.get_display_fps());
    let ffs_on = |k: &str| s.get_field(FFS, k).map_or(toggle_default(k), |v| v.eq_ignore_ascii_case("true"));
    macro_rules! st {
        ($k:literal, $get:ident, $s:ident) => {
            let v = p.$get();
            if ffs_on($k) != v {
                s.set_field(FFS, $k, Value::Bool(v));
            }
        };
    }
    each_ffs_toggle!(st);
    let chosen = [p.get_ffs_cpu(), p.get_ffs_async(), p.get_ffs_screen_size(), p.get_ffs_dynres()];
    for ((k, tags, label), want) in ffs_combos().into_iter().zip(chosen) {
        let cur = combo_index(s.get_field(FFS, k).as_deref(), tags);
        if let Some(i) = tags.iter().position(|t| label(t) == want.as_str()) {
            if i != cur {
                s.set_field(FFS, k, Value::from(format!("tag:{}", tags[i])));
            }
        }
    }
    let text = p.get_ffs_disconnect_text();
    if s.get_field(FFS, "FFSCustomDisconnectText").unwrap_or_default() != text.as_str() {
        s.set_field(FFS, "FFSCustomDisconnectText", Value::from(text.as_str()));
    }
    let mode = p.get_no_texture();
    b("noTextureEnabled", false, mode != "Default");
    if mode != "Default" && s.get_str("noTextureMode", "") != mode.as_str() {
        s.set("noTextureMode", Value::from(mode.as_str()));
    }
}

/// Writes the computed flag set into Roblox's ClientAppSettings.json targets.
pub fn apply_flags(s: &Settings, roblox_exe: Option<&std::path::Path>) -> Result<usize, String> {
    if !cfg!(test) {
        if s.switch(settings::PRIMARY_INJECTOR_FFM) {
            crate::log::line(
                "Sync",
                "Primary FastFlag Injector is FFM — skipping ClientAppSettings.json write.",
            );
            return Ok(0);
        }
        let ffm_st = crate::ffm_bridge::status(s);
        if !s.switch(settings::VANILLA_NO_FLAGS) && crate::ffm_bridge::should_skip_startup_json(s, &ffm_st) {
            crate::log::line(
                "Sync",
                &format!(
                    "FFM active with scheduled_apply_delay={}s — skipping ClientAppSettings.json write.",
                    ffm_st.settings.scheduled_apply_delay
                ),
            );
            return Ok(0);
        }
    }
    let user = std::fs::read_to_string(fastflags::user_flags_path()).unwrap_or_else(|_| "{}".into());
    let (flags, warnings) = fastflags::compute_checked(s, &user);
    for w in warnings {
        crate::log::line("Flags", &w);
    }
    let bytes = fastflags::to_json(&flags);
    let written = fastflags::write_targets_verified(&fastflags::targets(roblox_exe), &bytes)?;
    if flags.is_empty() {
        fastflags::handle_empty_flags_if_running(s);
    }
    Ok(written)
}

/// Syncs DirectX `UserGpuPreferences`, NVIDIA `.nip`, and AMD `LodAdj` from `gpuPerfMode` / `noTextureMode`.
pub fn apply_gpu(s: &Settings, roblox_exe: Option<&std::path::Path>) -> Result<(), String> {
    crate::gpu::sync_from_settings(s, roblox_exe)
}

/// Syncs `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` `"Muttstrap"` when `launchOnStartup` is toggled.
pub fn sync_windows_startup(s: &Settings) {
    if cfg!(test) || std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_some() {
        return;
    }
    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "Muttstrap";
    if s.get_bool("launchOnStartup", false) {
        if let Ok(exe) = std::env::current_exe() {
            let cmd = format!("\"{}\" --main", exe.display());
            let _ = crate::win::reparse::set_and_verify_hkcu_sz(RUN_KEY, VALUE_NAME, &cmd);
        }
    } else if crate::win::reparse::query_hkcu_sz(RUN_KEY, VALUE_NAME).is_some() {
        let _ = crate::win::reparse::delete_hkcu_value(RUN_KEY, VALUE_NAME);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn ui_settings_roundtrip() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let path = std::env::temp_dir().join(format!("muttstrap-prefs-{}.json", std::process::id()));
        let orig = r#"{"allowManageFastFlags":false,"renderingSettings":{"msaaQuality":"4x","preferredLightingTechnology":"Future"},"keep":1}"#;
        fs::write(&path, orig).unwrap();
        let s = Settings::open(path.clone());
        load(&app, &s);
        let p = app.global::<Prefs>();
        assert!(!p.get_allow_manage_fast_flags());
        assert_eq!(p.get_msaa(), "4x");
        assert_eq!(p.get_lighting(), "Future");
        assert_eq!(p.get_fps_limit(), "3000");

        store(&app, &s); // nothing changed in the UI -> nothing written
        assert!(s.save());
        assert_eq!(fs::read_to_string(&path).unwrap(), orig);

        assert!(!p.get_ffs_faster_physics(), "Faster Speed defaults off (its flags are not on Roblox's allowlist)");
        assert_eq!(p.get_ffs_cpu(), "Automatic");

        p.set_disable_shadows(true);
        p.set_lighting("Chosen by game".into());
        p.set_fps_limit("20000".into());
        p.set_ffs_faster_physics(true);
        p.set_ffs_cpu("4 Cores".into());
        p.set_ffs_dynres("720p".into());
        p.set_no_texture("NVIDIA".into());
        p.set_display_fps(true);
        store(&app, &s);
        assert!(s.save());
        assert_eq!(p.get_fps_limit(), "9999", "field shows the clamped value");
        let v: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["renderingSettings"]["disablePlayerShadows"], true);
        assert_eq!(v["renderingSettings"]["preferredLightingTechnology"], "Automatic");
        assert_eq!(v["renderingSettings"]["msaaQuality"], "4x");
        assert_eq!(v["unlock240GlobalFpsRequested"], 9999);
        assert_eq!(v["unlock240GlobalFpsExplicitlySaved"], true);
        assert_eq!(v["keep"], 1);
        assert_eq!(v[FFS]["FFSFasterSpeedPhysicsToggle"], true);
        assert_eq!(v[FFS]["FFSForceLogicalProcessorsCombo"], "tag:4");
        assert_eq!(v[FFS]["FFSDynamicResCombo"], "tag:720p");
        assert!(v[FFS].get("FFSHyperThreadingToggle").is_none(), "untouched defaults are not written");
        assert_eq!(v["noTextureEnabled"], true);
        assert_eq!(v["noTextureMode"], "NVIDIA");
        assert_eq!(v["fpsCounter"], true);

        // a fresh load reflects everything that was saved
        let s2 = Settings::open(path.clone());
        let app2 = AppWindow::new().unwrap();
        load(&app2, &s2);
        let p2 = app2.global::<Prefs>();
        assert!(p2.get_ffs_faster_physics());
        assert_eq!(p2.get_ffs_cpu(), "4 Cores");
        assert_eq!(p2.get_no_texture(), "NVIDIA");
        assert!(p2.get_display_fps());
        fs::remove_file(&path).ok();
    }
}
