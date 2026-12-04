//! Bootstrapper Splash / Launch Progress Window runner for headless (`roblox://`, `--save-and-launch`)
//! launches on Windows 10 / 11. Applies Win11 DWM Mica/Acrylic (falls back cleanly on Win10) and
//! streams live byte/package progress.
use crate::install::InstallProgress;
use crate::roblox::{self, LaunchOptions};
use crate::settings::Settings;
use crate::win::dwm::{self, Backdrop};
use crate::window_tiler::Rect;
use crate::{appearance, tray, win, SplashWindow};
use slint::ComponentHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Smallest gap between two splash repaints driven by download progress.
const PROGRESS_MIN_GAP: Duration = Duration::from_millis(33);
/// Wait before the DWM corner / backdrop calls (the native splash window appears on the first event-loop turn).
const DWM_DELAY: Duration = Duration::from_millis(60);
/// Default logical dimensions of `AppWindow` (`ui/app.slint`) used when `window.size()` is zero or unsettled pre-layout.
const DEFAULT_APP_LOGICAL_SIZE: (f32, f32) = (1280.0, 800.0);
const DEFAULT_SPLASH_LOGICAL_SIZE: (f32, f32) = (440.0, 220.0);
const RECENTER_SETTLE_DELAY: Duration = Duration::from_millis(25);

/// Resolves physical window dimensions from `window.size()`, falling back to scaled
/// `fallback_logical` when Slint reports zero or unsettled pre-layout dimensions.
pub fn effective_window_physical_size(
    reported_w: u32,
    reported_h: u32,
    scale_factor: f32,
    fallback_logical: (f32, f32),
) -> (i32, i32) {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    if reported_w >= 200 && reported_h >= 120 {
        (reported_w as i32, reported_h as i32)
    } else {
        (
            (fallback_logical.0 * scale).round() as i32,
            (fallback_logical.1 * scale).round() as i32,
        )
    }
}

/// Computes the centered physical top-left `(x, y)` inside `area`, clamped so oversized windows
/// never push their title bar off-screen above/left of the work area.
pub fn center_rect_in_work_area(area: Rect, win_w: i32, win_h: i32) -> (i32, i32) {
    let w = win_w.max(0);
    let h = win_h.max(0);
    let raw_x = area.x + (area.w - w) / 2;
    let raw_y = area.y + (area.h - h) / 2;
    let max_x = area.x + (area.w - w).max(0);
    let max_y = area.y + (area.h - h).max(0);
    (raw_x.clamp(area.x, max_x), raw_y.clamp(area.y, max_y))
}

fn center_on_primary_with_fallback(window: &slint::Window, fallback_logical: (f32, f32)) {
    let area = win::tiler_win::primary_monitor_work_area();
    let size = window.size();
    let (win_w, win_h) = effective_window_physical_size(
        size.width,
        size.height,
        window.scale_factor(),
        fallback_logical,
    );
    let (x, y) = center_rect_in_work_area(area, win_w, win_h);
    window.set_position(slint::PhysicalPosition::new(x, y));
}

/// Puts a just-shown window in the middle of the primary monitor's physical work area (above the taskbar).
pub fn center_on_primary(window: &slint::Window) {
    center_on_primary_with_fallback(window, DEFAULT_APP_LOGICAL_SIZE);
}

/// Centers `AppWindow` immediately and schedules a 25 ms single-shot recenter once HWND + DPI settle.
pub fn schedule_center_on_primary(weak: slint::Weak<crate::AppWindow>) {
    if let Some(app) = weak.upgrade() {
        center_on_primary(app.window());
    }
    slint::Timer::single_shot(RECENTER_SETTLE_DELAY, move || {
        if let Some(app) = weak.upgrade() {
            center_on_primary(app.window());
        }
    });
}

/// Supported splash theme styles exposed on Appearance settings ("Custom" uses the user's colours).
pub const SPLASH_STYLES: [&str; 5] = ["Fluent Dark", "Fluent Light", "Classic", "Minimal", "Custom"];
/// Picture next to the splash title.
pub const ICON_CHOICES: [&str; 4] = ["Muttstrap", "Emblem", "None", "Custom"];

pub const TITLE_KEY: &str = "splashTitle";
pub const ICON_KEY: &str = "splashIcon";
pub const ICON_PATH_KEY: &str = "splashIconPath";
pub const SURFACE_KEY: &str = "splashCustomSurface";
pub const TEXT_KEY: &str = "splashCustomText";
pub const ACCENT_KEY: &str = "splashCustomAccent";
pub const SQUARE_KEY: &str = "splashCustomSquare";
pub const DEFAULT_TITLE: &str = "Muttstrap";
pub const DEFAULT_SURFACE: &str = "#1e1f26";
pub const DEFAULT_TEXT: &str = "#f2f2f5";
pub const DEFAULT_ACCENT: &str = "#ff2d95";
const MAX_TITLE_CHARS: usize = 40;
const MAX_ICON_BYTES: u64 = 4 * 1024 * 1024;

/// Trimmed splash title, at most [`MAX_TITLE_CHARS`] characters; empty means the default.
pub fn normalize_title(raw: &str) -> String {
    let t: String = raw.trim().chars().take(MAX_TITLE_CHARS).collect();
    if t.trim().is_empty() { DEFAULT_TITLE.to_owned() } else { t.trim_end().to_owned() }
}

/// One of [`ICON_CHOICES`], "Muttstrap" for anything else.
pub fn normalize_icon(raw: &str) -> &'static str {
    ICON_CHOICES.iter().find(|c| c.eq_ignore_ascii_case(raw.trim())).copied().unwrap_or(ICON_CHOICES[0])
}

/// `#rrggbb` (or `rrggbb`) as RGB bytes.
pub fn parse_hex_color(raw: &str) -> Option<(u8, u8, u8)> {
    let hex = raw.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some((byte(0)?, byte(2)?, byte(4)?))
}

/// Lowercase `#rrggbb`, or `fallback` when `raw` is not a colour.
pub fn normalize_hex(raw: &str, fallback: &str) -> String {
    parse_hex_color(raw).map_or_else(|| fallback.to_owned(), |(r, g, b)| format!("#{r:02x}{g:02x}{b:02x}"))
}

pub fn slint_color(raw: &str, fallback: &str) -> slint::Color {
    let (r, g, b) = parse_hex_color(raw).or_else(|| parse_hex_color(fallback)).unwrap_or((0, 0, 0));
    slint::Color::from_rgb_u8(r, g, b)
}

/// Where a picked splash icon is kept, so deleting the original does not break the splash.
pub fn icon_store_path(ext: &str) -> std::path::PathBuf {
    crate::settings::app_dir().join(format!("splash-icon.{ext}"))
}

/// Validates a PNG/JPG and copies it next to the settings; returns the stored path.
pub fn import_icon(src: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let ext = src.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).unwrap_or_default();
    let ext = match ext.as_str() {
        "png" => "png",
        "jpg" | "jpeg" => "jpg",
        _ => return Err("The splash icon must be a PNG or JPG image.".into()),
    };
    let size = std::fs::metadata(src).map_err(|e| format!("Cannot read the image: {e}"))?.len();
    if size > MAX_ICON_BYTES {
        return Err("The splash icon must be smaller than 4 MB.".into());
    }
    let bytes = std::fs::read(src).map_err(|e| format!("Cannot read the image: {e}"))?;
    image::load_from_memory(&bytes).map_err(|_| "That file is not a readable PNG or JPG image.".to_owned())?;
    let dest = icon_store_path(ext);
    crate::settings::write_atomic(&dest, &bytes).map_err(|e| format!("Cannot save the splash icon: {e}"))?;
    Ok(dest)
}

/// The custom splash icon, if its stored file still decodes.
pub fn load_icon(path: &str) -> Option<slint::Image> {
    let p = std::path::Path::new(path.trim());
    (!path.trim().is_empty() && p.is_file()).then(|| slint::Image::load_from_path(p).ok()).flatten()
}

/// Applies style, title, icon and custom colours from settings to a splash window.
fn apply_look(splash: &SplashWindow, store: &Settings, style: &'static str) {
    splash.set_style_name(style.into());
    splash.set_heading(normalize_title(&store.get_str(TITLE_KEY, DEFAULT_TITLE)).into());
    let mut icon = normalize_icon(&store.get_str(ICON_KEY, "Muttstrap"));
    if icon == "Custom" {
        match load_icon(&store.get_str(ICON_PATH_KEY, "")) {
            Some(img) => splash.set_custom_icon(img),
            None => icon = "Muttstrap",
        }
    }
    splash.set_icon_choice(icon.into());
    splash.set_custom_surface(slint_color(&store.get_str(SURFACE_KEY, DEFAULT_SURFACE), DEFAULT_SURFACE));
    splash.set_custom_text(slint_color(&store.get_str(TEXT_KEY, DEFAULT_TEXT), DEFAULT_TEXT));
    splash.set_custom_accent(slint_color(&store.get_str(ACCENT_KEY, DEFAULT_ACCENT), DEFAULT_ACCENT));
    splash.set_custom_square(store.get_bool(SQUARE_KEY, false));
}

/// Light surfaces get the light DWM frame; only "Fluent Light" and bright custom themes are light.
fn is_dark(style: &str, surface_hex: &str) -> bool {
    match style {
        "Fluent Light" => false,
        "Custom" => {
            let (r, g, b) = parse_hex_color(surface_hex).unwrap_or((0, 0, 0));
            (u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114) / 1000 < 140
        }
        _ => true,
    }
}

/// Normalizes a splash style string to one of [`SPLASH_STYLES`].
pub fn normalize_style(raw: &str) -> &'static str {
    let trimmed = raw.trim();
    SPLASH_STYLES
        .iter()
        .find(|s| s.eq_ignore_ascii_case(trimmed))
        .copied()
        .unwrap_or(SPLASH_STYLES[0])
}

/// True when `--no-splash` is present in argv.
pub fn wants_no_splash(args: &[String]) -> bool {
    args.iter().any(|a| a.trim().eq_ignore_ascii_case("--no-splash"))
}

/// A launch job run under the splash: gets the Cancel flag and a progress sink, returns the done text.
type SplashJob = Box<dyn FnOnce(&AtomicBool, &dyn Fn(&InstallProgress)) -> Result<&'static str, String> + Send>;

/// Shows the frameless Windows 10 / 11 SplashWindow while running the Roblox launch pipeline on a worker
/// thread, updating progress/status live and supporting cancellation. Returns process exit code.
pub fn run_headless_with_splash(
    store: &Arc<Settings>,
    launch_args: Vec<String>,
    version_profile_override: Option<String>,
    multi_instance_override: bool,
) -> i32 {
    let store_job = store.clone();
    let job: SplashJob = Box::new(move |cancel, on_progress| {
        roblox::launch_with_progress(
            &store_job,
            &launch_args,
            LaunchOptions {
                version_profile_override: version_profile_override.as_deref(),
                multi_instance_override,
            },
            cancel,
            on_progress,
        )
    });
    let loc = crate::i18n::normalize_locale(&store.get_str("locale", "en"));
    run_with_splash(store, crate::i18n::t(loc, "splash_preparing").to_owned(), true, job)
}

/// Dev aid: the launch splash with a fake "Waiting for Roblox to open..." of `secs` seconds.
pub fn run_dev_preview(store: &Arc<Settings>, secs: u64) -> i32 {
    let job: SplashJob = Box::new(move |cancel, on_progress| {
        on_progress(&InstallProgress::indeterminate("Waiting for Roblox to open..."));
        for _ in 0..secs * 10 {
            if cancel.load(Ordering::SeqCst) {
                return Err("Cancelled".into());
            }
            thread::sleep(std::time::Duration::from_millis(100));
        }
        Ok("Preview done")
    });
    run_with_splash(store, "Preparing Roblox...".into(), true, job)
}

/// The same splash for `--launch-studio`. Studio's installer has no cancel point, so Cancel is hidden.
pub fn run_studio_with_splash(store: &Arc<Settings>, studio_args: Vec<String>) -> i32 {
    let store_job = store.clone();
    let job: SplashJob = Box::new(move |_cancel, on_progress| {
        crate::studio::launch(&store_job, &studio_args, &|msg| {
            on_progress(&InstallProgress {
                message: msg.into(),
                detail: String::new(),
                fraction: 0.0,
                indeterminate: true,
            })
        })
    });
    let loc = crate::i18n::normalize_locale(&store.get_str("locale", "en"));
    // every locale's "Preparing Roblox..." names Roblox verbatim, so Studio needs no extra key
    let subtitle = crate::i18n::t(loc, "splash_preparing").replace("Roblox", "Roblox Studio");
    run_with_splash(store, subtitle, false, job)
}

fn run_with_splash(store: &Arc<Settings>, subtitle: String, can_cancel: bool, job: SplashJob) -> i32 {
    tray::ensure_headless_tray(store);

    let Ok(splash) = SplashWindow::new() else {
        // Fallback cleanly to non-UI launch if window creation fails.
        return match job(&AtomicBool::new(false), &|p| eprintln!("{}", p.message)) {
            Ok(_) => 0,
            Err(e) => {
                win::show_error("Muttstrap", &e);
                1
            }
        };
    };

    let style = normalize_style(&store.get_str("splashStyle", "Fluent Dark"));
    apply_look(&splash, store, style);
    splash.set_subtitle(subtitle.into());
    splash.set_can_cancel(can_cancel);
    let loc = crate::i18n::normalize_locale(&store.get_str("locale", "en"));
    splash.set_cancel_label(crate::i18n::t(loc, "splash_cancel").into());
    splash.set_status_text("Checking Roblox...".into());
    splash.set_indeterminate(true);

    // Apply Win11 DWM Mica/Acrylic once the splash window is shown.
    let backdrop = Backdrop::from_name(&store.get_str("windowBackdrop", "Mica"));
    let dark_mode = is_dark(style, &store.get_str(SURFACE_KEY, DEFAULT_SURFACE));
    let theme_name = store.get_str("themePreset", "Default");
    let _ = appearance::palette_by_name(&theme_name);
    let _ = splash.show();
    center_on_primary_with_fallback(splash.window(), DEFAULT_SPLASH_LOGICAL_SIZE);
    let splash_center_weak = splash.as_weak();
    slint::Timer::single_shot(RECENTER_SETTLE_DELAY, move || {
        if let Some(w) = splash_center_weak.upgrade() {
            center_on_primary_with_fallback(w.window(), DEFAULT_SPLASH_LOGICAL_SIZE);
        }
    });
    // the native window only exists once the event loop runs, so the DWM calls wait a moment
    // (made right after show() they found no window: square corners, no backdrop)
    let round = !(style == "Custom" && store.get_bool(SQUARE_KEY, false));
    slint::Timer::single_shot(DWM_DELAY, move || {
        if let Some(hwnd) = dwm::current_process_hwnd() {
            dwm::set_round_corners(hwnd, round);
            let _ = dwm::apply_backdrop_to_hwnd(
                hwnd,
                if matches!(backdrop, Backdrop::Default) { Backdrop::Mica } else { backdrop },
                dark_mode,
            );
        }
    });

    let cancel = Arc::new(AtomicBool::new(false));
    {
        let cancel_c = cancel.clone();
        let weak = splash.as_weak();
        splash.on_cancel_clicked(move || {
            cancel_c.store(true, Ordering::SeqCst);
            if let Some(w) = weak.upgrade() {
                w.set_status_text("Cancelling launch...".into());
            }
        });
    }

    let outcome: Arc<Mutex<Result<&'static str, String>>> = Arc::new(Mutex::new(Ok("Roblox opened")));
    let weak = splash.as_weak();
    let cancel_bg = cancel.clone();
    let outcome_bg = outcome.clone();

    thread::spawn(move || {
        // Downloads report every chunk; repainting for each one flooded the UI thread (the "laggy" splash).
        // Forward at most ~30 updates a second, plus every message change and the final 100%.
        let last_sent: Mutex<(Option<Instant>, String)> = Mutex::new((None, String::new()));
        let on_progress = |p: &InstallProgress| {
            {
                let mut last = last_sent.lock().unwrap_or_else(|e| e.into_inner());
                let due = last.0.is_none_or(|t| t.elapsed() >= PROGRESS_MIN_GAP);
                if !due && last.1 == p.message && p.fraction < 1.0 {
                    return;
                }
                *last = (Some(Instant::now()), p.message.clone());
            }
            let msg = p.message.clone();
            let detail = p.detail.clone();
            let frac = p.fraction;
            let indet = p.indeterminate;
            let _ = weak.upgrade_in_event_loop(move |w| {
                w.set_status_text(msg.into());
                w.set_detail_text(detail.into());
                w.set_progress(frac);
                w.set_indeterminate(indet);
            });
        };
        let res = job(&cancel_bg, &on_progress);
        let err_msg = res.as_ref().err().cloned();
        let done_msg = res.as_ref().map_or("", |d| *d);
        *outcome_bg.lock().unwrap_or_else(|p| p.into_inner()) = res;
        let _ = weak.upgrade_in_event_loop(move |w| {
            if let Some(e) = err_msg {
                w.set_has_error(true);
                w.set_status_text(e.into());
                w.set_indeterminate(false);
                w.set_progress(1.0);
            } else {
                w.set_indeterminate(false);
                w.set_progress(1.0);
                w.set_status_text(done_msg.into());
            }
            let _ = slint::quit_event_loop();
        });
    });

    let _ = splash.run();
    let result = outcome.lock().unwrap_or_else(|p| p.into_inner()).clone();
    match result {
        Ok(done) => {
            eprintln!("{done}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            if !cancel.load(Ordering::SeqCst) {
                win::show_error("Muttstrap", &e);
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_splash_styles_and_cli_flag() {
        assert_eq!(normalize_style("fluent light"), "Fluent Light");
        assert_eq!(normalize_style("Classic"), "Classic");
        assert_eq!(normalize_style("unknown"), "Fluent Dark");
        assert!(wants_no_splash(&["--no-splash".into()]));
        assert!(!wants_no_splash(&["--main".into()]));
        assert_eq!(normalize_style("custom"), "Custom");
    }

    #[test]
    fn splash_customisation_values_are_validated() {
        assert_eq!(normalize_title("   "), "Muttstrap");
        assert_eq!(normalize_title("  My Launcher  "), "My Launcher");
        assert_eq!(normalize_title(&"x".repeat(80)).chars().count(), 40);
        assert_eq!(normalize_icon("emblem"), "Emblem");
        assert_eq!(normalize_icon("whatever"), "Muttstrap");
        assert_eq!(parse_hex_color("#FF2d95"), Some((255, 45, 149)));
        assert_eq!(parse_hex_color("12345"), None);
        assert_eq!(parse_hex_color("#gg0000"), None);
        assert_eq!(normalize_hex("ABCDEF", DEFAULT_TEXT), "#abcdef");
        assert_eq!(normalize_hex("nope", DEFAULT_TEXT), DEFAULT_TEXT);
        assert!(is_dark("Custom", "#101010") && !is_dark("Custom", "#fafafa") && !is_dark("Fluent Light", ""));
        assert!(import_icon(std::path::Path::new("icon.gif")).unwrap_err().contains("PNG or JPG"));
    }

    #[test]
    fn center_rect_math_keeps_window_centered_within_work_area() {
        // 100% DPI (1920x1040 work area): zero pre-layout size falls back to 1280x800
        let (w100, h100) = effective_window_physical_size(0, 0, 1.0, DEFAULT_APP_LOGICAL_SIZE);
        assert_eq!((w100, h100), (1280, 800));
        assert_eq!(
            center_rect_in_work_area(Rect { x: 0, y: 0, w: 1920, h: 1040 }, w100, h100),
            (320, 120)
        );

        // 125% DPI (1920x1040 work area): unsettled (1, 1) pre-layout size falls back to 1600x1000
        let (w125, h125) = effective_window_physical_size(1, 1, 1.25, DEFAULT_APP_LOGICAL_SIZE);
        assert_eq!((w125, h125), (1600, 1000));
        assert_eq!(
            center_rect_in_work_area(Rect { x: 0, y: 0, w: 1920, h: 1040 }, w125, h125),
            (160, 20)
        );

        // 150% DPI: fallback is 1920x1200; centered on 2560x1392, clamped on 1920x1040
        let (w150, h150) = effective_window_physical_size(0, 0, 1.5, DEFAULT_APP_LOGICAL_SIZE);
        assert_eq!((w150, h150), (1920, 1200));
        assert_eq!(
            center_rect_in_work_area(Rect { x: 0, y: 0, w: 2560, h: 1392 }, w150, h150),
            (320, 96)
        );
        assert_eq!(
            center_rect_in_work_area(Rect { x: 0, y: 0, w: 1920, h: 1040 }, w150, h150),
            (0, 0)
        );

        // Settled window sizes (including 440x220 SplashWindow) are preserved verbatim
        assert_eq!(
            effective_window_physical_size(440, 220, 1.0, DEFAULT_APP_LOGICAL_SIZE),
            (440, 220)
        );

        // Negative-origin multi-monitor work area stays centered & strictly inside work bounds
        let neg_area = Rect { x: -1920, y: -120, w: 1920, h: 1040 };
        let (nx, ny) = center_rect_in_work_area(neg_area, w100, h100);
        assert_eq!((nx, ny), (-1600, 0));
        assert!(nx >= neg_area.x && nx + w100 <= neg_area.x + neg_area.w);
        assert!(ny >= neg_area.y && ny + h100 <= neg_area.y + neg_area.h);
    }
}
