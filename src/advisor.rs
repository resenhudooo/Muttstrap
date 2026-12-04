//! System Advisor — hardware-aware 4-layer recommendation engine (Roblox FastFlags, Muttstrap App
//! Settings, Windows Optimizer Tweaks, and GPU Profile) with atomic snapshots (`advisor-snapshot.json`)
//! and one-click `Fix All` / `Undo Last Apply`.
//!
//! Strict architecture boundaries:
//! - Zero Win32 / DXGI / Registry calls here (all hardware/OS probing lives in `src/win/hw_probe.rs`).
//! - Zero `*SenderRate*` FastFlags and zero Windows Defender / Firewall / Windows Update tweaks.
//! - Every file write uses `settings::write_atomic`.
use crate::fastflags::{self, CPU_TAGS, FFS};
use crate::flag_editor;
use crate::gpu::{self, GpuRegBackend, NvidiaNipOptions, Win32GpuRegBackend};
use crate::log;
use crate::optimizer::{self, OptimizerBackend, Win32OptimizerBackend};
use crate::prefs;
use crate::presets::{self, UserPreset};
use crate::roblox;
use crate::settings::{self, Settings};
use crate::version_profiles;
use crate::win::hw_probe::{self, GpuVendor, HardwareProfile, HardwareTier};
use crate::{AdvisorRecRow, AdvisorState, AppWindow, FlagEditor, OptimizerState};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const LOG_CAT: &str = "Advisor";
const RS: &str = "renderingSettings";
pub const ADVISOR_PRESET_ID: &str = "advisor-recommended";
pub const ADVISOR_PRESET_NAME: &str = "Advisor Recommended";
pub const SNAPSHOT_FILE_NAME: &str = "advisor-snapshot.json";
const GPU_HIGH_PERF_STATE_KEY: &str = "__gpu_high_perf";

// ---- Goals & Configuration ----

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PriorityMode {
    MaxFps,
    #[default]
    Balanced,
    VisualClarity,
    BatteryLaptop,
}

impl PriorityMode {
    pub fn from_label(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "max fps" | "maxfps" => Self::MaxFps,
            "visual clarity" | "visualclarity" | "quality" => Self::VisualClarity,
            "battery / laptop" | "battery" | "batterylaptop" => Self::BatteryLaptop,
            _ => Self::Balanced,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::MaxFps => "Max FPS",
            Self::Balanced => "Balanced",
            Self::VisualClarity => "Visual Clarity",
            Self::BatteryLaptop => "Battery / Laptop",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FpsTarget {
    #[default]
    AutoMatchHz,
    Uncapped,
    Fixed(u32),
}

impl FpsTarget {
    pub fn from_ui(mode: &str, custom_text: &str) -> Self {
        match mode.trim() {
            "Auto (Match Monitor Hz)" => Self::AutoMatchHz,
            "Uncapped (0)" => Self::Uncapped,
            "Custom" => custom_text
                .trim()
                .parse::<u32>()
                .ok()
                .map(|v| if v == 0 { Self::Uncapped } else { Self::Fixed(v.clamp(30, 9999)) })
                .unwrap_or(Self::AutoMatchHz),
            other => other
                .parse::<u32>()
                .ok()
                .map(|v| if v == 0 { Self::Uncapped } else { Self::Fixed(v.clamp(30, 9999)) })
                .unwrap_or(Self::AutoMatchHz),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FlagApplyMode {
    #[default]
    MergeCurrentFlags,
    AutoExecutePreset,
}

impl FlagApplyMode {
    pub fn from_label(s: &str) -> Self {
        let lower = s.trim().to_ascii_lowercase();
        if lower.contains("preset") || lower.contains("auto-execute") {
            Self::AutoExecutePreset
        } else {
            Self::MergeCurrentFlags
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdvisorGoals {
    pub priority: PriorityMode,
    pub disable_telemetry: bool,
    pub low_input_lag: bool,
    pub low_ram_mode: bool,
    pub network_ping: bool,
    pub keep_visual_clarity: bool,
    pub fps_target: FpsTarget,
    pub flag_apply_mode: FlagApplyMode,
}

impl Default for AdvisorGoals {
    fn default() -> Self {
        Self {
            priority: PriorityMode::Balanced,
            disable_telemetry: true,
            low_input_lag: true,
            low_ram_mode: false,
            network_ping: false,
            keep_visual_clarity: false,
            fps_target: FpsTarget::AutoMatchHz,
            flag_apply_mode: FlagApplyMode::MergeCurrentFlags,
        }
    }
}

// ---- Recommendation Model ----

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecommendationCategory {
    FastFlags,
    App,
    Windows,
    Gpu,
}

impl RecommendationCategory {
    pub fn label(self) -> &'static str {
        match self {
            Self::FastFlags => "FastFlags",
            Self::App => "App",
            Self::Windows => "Windows",
            Self::Gpu => "GPU",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecommendationImpact {
    High,
    Medium,
    Low,
}

impl RecommendationImpact {
    pub fn label(self) -> &'static str {
        match self {
            Self::High => "High",
            Self::Medium => "Medium",
            Self::Low => "Low",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecommendationAction {
    SetAppFpsLimit(u32),
    SetAppBool {
        key: &'static str,
        value: bool,
        default: bool,
    },
    SetNestedBool {
        obj: &'static str,
        field: &'static str,
        value: bool,
        default: bool,
    },
    SetNestedStr {
        obj: &'static str,
        field: &'static str,
        value: String,
        default: &'static str,
    },
    SetNestedMultiBool {
        obj: &'static str,
        fields: Vec<(&'static str, bool, bool)>,
    },
    SetFastFlags {
        pairs: Vec<(String, String)>,
        remove_keys: Vec<String>,
    },
    ApplyOptimizerTweak {
        tweak_id: &'static str,
    },
    SetGpuProfile {
        mode: String,
        high_perf: bool,
    },
    InformationalOnly,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdvisorRecommendation {
    pub id: String,
    pub category: RecommendationCategory,
    pub title: String,
    pub current_value: String,
    pub recommended_value: String,
    pub reason: String,
    pub impact: RecommendationImpact,
    pub needs_admin: bool,
    pub is_optimal: bool,
    pub selected: bool,
    pub action: RecommendationAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdvisorReport {
    pub hardware: HardwareProfile,
    pub tier: HardwareTier,
    pub recommendations: Vec<AdvisorRecommendation>,
    pub pending_count: usize,
    pub optimal_count: usize,
}

impl AdvisorReport {
    pub fn visible_items(&self, show_optimal: bool, category_filter: &str) -> Vec<&AdvisorRecommendation> {
        let cat = category_filter.trim();
        self.recommendations
            .iter()
            .filter(|r| show_optimal || !r.is_optimal)
            .filter(|r| cat.is_empty() || cat.eq_ignore_ascii_case("All") || r.category.label().eq_ignore_ascii_case(cat))
            .collect()
    }
}

// ---- Pure Evaluation Engine ----

fn r_bool(store: &Settings, field: &str) -> bool {
    store.get_field(RS, field).is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

fn r_str(store: &Settings, field: &str) -> String {
    store.get_field(RS, field).unwrap_or_else(|| "Automatic".into())
}

fn ffs_bool(store: &Settings, field: &str) -> bool {
    store
        .get_field(FFS, field)
        .map_or(fastflags::toggle_default(field), |v| v.eq_ignore_ascii_case("true"))
}

fn bool_label(v: bool) -> &'static str {
    if v { "On" } else { "Off" }
}

fn find_flag_ci<'a>(flags: &'a [(String, String)], name: &str) -> Option<&'a str> {
    flags
        .iter()
        .rev()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn recommended_fps(hw: &HardwareProfile, goals: &AdvisorGoals) -> (u32, String, String) {
    let hz = hw.primary_hz.max(60);
    match goals.fps_target {
        FpsTarget::Uncapped => (
            9999,
            "Uncapped (9999)".into(),
            "Uncapped framerate target selected — raises Roblox FramerateCap to 9999 in GlobalBasicSettings.".into(),
        ),
        FpsTarget::Fixed(v) => {
            let clamped = v.clamp(30, 9999);
            (
                clamped,
                format!("{clamped} FPS"),
                format!("Matches your custom {clamped} FPS target on your {hz} Hz display."),
            )
        }
        FpsTarget::AutoMatchHz => {
            if goals.priority == PriorityMode::BatteryLaptop
                || (hw.on_battery && goals.priority != PriorityMode::MaxFps)
            {
                let cap = hz.min(60);
                (
                    cap,
                    format!("{cap} FPS"),
                    format!("Running on battery / laptop mode — capping to {cap} FPS lowers GPU heat and extends battery life."),
                )
            } else if goals.priority == PriorityMode::MaxFps {
                let cap = if hw.has_discrete_gpu {
                    if hz >= 120 { hz } else { 120 }
                } else {
                    hz.clamp(60, 120)
                };
                let reason = if hw.has_discrete_gpu && hz < 120 {
                    format!("Discrete GPU in Max FPS mode on a {hz} Hz monitor — 120 FPS lowers input latency without runaway GPU load.")
                } else {
                    format!("Matches your primary {hz} Hz monitor refresh rate for tear-free Max FPS pacing.")
                };
                (cap, format!("{cap} FPS"), reason)
            } else {
                let cap = hz.clamp(60, 240);
                (
                    cap,
                    format!("{cap} FPS"),
                    format!("Matches your {hz} Hz display refresh rate so Roblox renders smooth frames without wasting GPU power."),
                )
            }
        }
    }
}

fn recommended_cpu_tag(hw: &HardwareProfile, goals: &AdvisorGoals) -> &'static str {
    if goals.priority == PriorityMode::BatteryLaptop || hw.on_battery || hw.logical_cpus <= 4 {
        return "Automatic";
    }
    match hw.logical_cpus {
        5..=6 => "4",
        7..=8 => "6",
        9..=12 => "8",
        13..=20 => "12",
        _ => "16",
    }
}

#[allow(clippy::too_many_arguments)]
fn push_rec(
    list: &mut Vec<AdvisorRecommendation>,
    id: impl Into<String>,
    category: RecommendationCategory,
    title: impl Into<String>,
    current_value: impl Into<String>,
    recommended_value: impl Into<String>,
    reason: impl Into<String>,
    impact: RecommendationImpact,
    needs_admin: bool,
    is_optimal: bool,
    action: RecommendationAction,
) {
    list.push(AdvisorRecommendation {
        id: id.into(),
        category,
        title: title.into(),
        current_value: current_value.into(),
        recommended_value: recommended_value.into(),
        reason: reason.into(),
        impact,
        needs_admin,
        is_optimal,
        selected: !is_optimal,
        action,
    });
}

/// Evaluates hardware, goals, Muttstrap settings, current FastFlags, and Windows Optimizer states
/// across all 4 layers (App Settings, FastFlags, Windows Optimizer, GPU Profile).
pub fn evaluate(
    hw: &HardwareProfile,
    goals: &AdvisorGoals,
    store: &Settings,
    current_flags: &[(String, String)],
    optimizer_states: &BTreeMap<String, bool>,
) -> AdvisorReport {
    let tier = hw.tier();
    let vram_mb = hw.primary_vram_mb();
    let primary_gpu_name = hw
        .primary_gpu()
        .map_or("Integrated GPU", |g| g.name.as_str());
    let low_ram = goals.low_ram_mode || hw.ram_total_mb <= 8_192 || hw.ram_avail_mb <= 3_072;
    let low_vram = !hw.has_discrete_gpu || vram_mb <= 4_096;
    let battery_constrained = goals.priority == PriorityMode::BatteryLaptop || hw.on_battery;
    let ffm_primary = store.get_bool("primaryFastFlagInjectorFfm", false);

    let mut recs = Vec::new();

    // =========================================================================
    // LAYER 1: Muttstrap App Settings
    // =========================================================================

    // 1. FPS Limit
    let (rec_fps, rec_fps_label, fps_reason) = recommended_fps(hw, goals);
    let cur_fps = settings::fps_limit_chosen(store);
    let cur_fps_label = match cur_fps {
        Some(v) if v >= 9999 => "Uncapped (9999)".into(),
        Some(v) => format!("{v} FPS"),
        None => "Default (Roblox 60)".into(),
    };
    let fps_ok = cur_fps == Some(rec_fps as i32);
    push_rec(
        &mut recs,
        "app.fps_limit",
        RecommendationCategory::App,
        "Roblox FPS Limit",
        cur_fps_label,
        rec_fps_label,
        fps_reason,
        RecommendationImpact::High,
        false,
        fps_ok,
        RecommendationAction::SetAppFpsLimit(rec_fps),
    );

    // 2. Manage FastFlags + Live Layer 2 Injection (respecting FFM Primary Injector)
    if !ffm_primary {
        let cur_manage = store.switch(settings::MANAGE_FAST_FLAGS);
        push_rec(
            &mut recs,
            "app.manage_fast_flags",
            RecommendationCategory::App,
            "Manage FastFlags",
            bool_label(cur_manage),
            "On",
            "Allows Muttstrap to apply your FastFlag optimizations and Auto-execute presets on launch.",
            RecommendationImpact::High,
            false,
            cur_manage,
            RecommendationAction::SetAppBool {
                key: settings::MANAGE_FAST_FLAGS.0,
                value: true,
                default: settings::MANAGE_FAST_FLAGS.1,
            },
        );

        let cur_live = store.switch(settings::LIVE_FAST_FLAGS);
        push_rec(
            &mut recs,
            "app.live_injection",
            RecommendationCategory::App,
            "Live FastFlag Injection (Layer 2)",
            bool_label(cur_live),
            "On",
            "Applies modern Roblox rendering and performance flags directly in memory when ClientAppSettings ignores them.",
            RecommendationImpact::Medium,
            false,
            cur_live,
            RecommendationAction::SetAppBool {
                key: settings::LIVE_FAST_FLAGS.0,
                value: true,
                default: settings::LIVE_FAST_FLAGS.1,
            },
        );
    }

    // 3. Background FPS Limiter (EcoQoS)
    let want_bg_fps = battery_constrained || hw.has_battery || low_ram || goals.priority == PriorityMode::Balanced;
    let cur_bg_fps = store.get_bool("backgroundFpsLimiterEnabled", false);
    let bg_reason = if want_bg_fps {
        if hw.on_battery || goals.priority == PriorityMode::BatteryLaptop {
            "Running on battery / laptop — reduces CPU/GPU power draw whenever Roblox is minimized or unfocused."
        } else if low_ram {
            "Low memory headroom detected — throttling background Roblox windows preserves RAM and CPU for active apps."
        } else {
            "Reduces background GPU/CPU heat and power draw when alt-tabbed out of Roblox."
        }
    } else {
        "Desktop AC Max FPS mode — keeping background limiter off avoids frame drops when switching monitors."
    };
    push_rec(
        &mut recs,
        "app.bg_fps_limiter",
        RecommendationCategory::App,
        "Background FPS Limiter (EcoQoS)",
        bool_label(cur_bg_fps),
        bool_label(want_bg_fps),
        bg_reason,
        if battery_constrained { RecommendationImpact::High } else { RecommendationImpact::Low },
        false,
        cur_bg_fps == want_bg_fps,
        RecommendationAction::SetAppBool {
            key: "backgroundFpsLimiterEnabled",
            value: want_bg_fps,
            default: false,
        },
    );

    // 4. High-DPI Rendering Quality (ONLY when Windows display scaling > 100%)
    if hw.dpi_percent > 100 {
        let want_dpi_preserve = goals.priority == PriorityMode::VisualClarity
            || goals.keep_visual_clarity
            || (hw.has_discrete_gpu && goals.priority != PriorityMode::MaxFps);
        let cur_dpi_preserve = r_bool(store, "preserveRenderingQuality");
        let reason = if want_dpi_preserve {
            format!(
                "Display scaling is {}% — turning this On stops Roblox from quietly lowering internal resolution.",
                hw.dpi_percent
            )
        } else {
            format!(
                "Display scaling is {}% on {} — leaving DPI scaling active reduces GPU pixel fillrate for higher FPS.",
                hw.dpi_percent, primary_gpu_name
            )
        };
        push_rec(
            &mut recs,
            "app.dpi_scaling",
            RecommendationCategory::App,
            "Preserve Rendering Quality on High DPI",
            bool_label(cur_dpi_preserve),
            bool_label(want_dpi_preserve),
            reason,
            RecommendationImpact::Medium,
            false,
            cur_dpi_preserve == want_dpi_preserve,
            RecommendationAction::SetNestedBool {
                obj: RS,
                field: "preserveRenderingQuality",
                value: want_dpi_preserve,
                default: false,
            },
        );
    }

    // 5. MSAA Anti-Aliasing
    let want_msaa = if goals.priority == PriorityMode::VisualClarity && hw.has_discrete_gpu && vram_mb >= 6_144 {
        "4x"
    } else if (goals.priority == PriorityMode::VisualClarity || goals.keep_visual_clarity)
        && hw.has_discrete_gpu
        && vram_mb >= 4_096
    {
        "2x"
    } else if goals.priority == PriorityMode::MaxFps
        || battery_constrained
        || low_vram
        || low_ram
    {
        "Off"
    } else {
        "Automatic"
    };
    let cur_msaa = r_str(store, "msaaQuality");
    let msaa_reason = match want_msaa {
        "Off" => format!(
            "Disabling MSAA gives a major FPS and VRAM win on {} ({} MB VRAM) in {} mode.",
            primary_gpu_name,
            vram_mb,
            goals.priority.label()
        ),
        "4x" => format!(
            "{} ({} MB VRAM) easily handles 4x MSAA for crisp edges in Visual Clarity mode.",
            primary_gpu_name, vram_mb
        ),
        "2x" => format!(
            "2x MSAA smooths jagged edges while keeping strong framerates on {}.",
            primary_gpu_name
        ),
        _ => format!("Letting games pick MSAA balances image clarity and performance on {}.", primary_gpu_name),
    };
    push_rec(
        &mut recs,
        "app.msaa",
        RecommendationCategory::App,
        "Anti-Aliasing (MSAA)",
        cur_msaa.clone(),
        want_msaa,
        msaa_reason,
        if low_vram || goals.priority == PriorityMode::MaxFps {
            RecommendationImpact::High
        } else {
            RecommendationImpact::Medium
        },
        false,
        cur_msaa.eq_ignore_ascii_case(want_msaa),
        RecommendationAction::SetNestedStr {
            obj: RS,
            field: "msaaQuality",
            value: want_msaa.to_owned(),
            default: "Automatic",
        },
    );

    // 6. Preferred Lighting Technology
    let want_lighting = if goals.priority == PriorityMode::VisualClarity && hw.has_discrete_gpu && vram_mb >= 6_144 {
        "Future"
    } else if (!hw.has_discrete_gpu || goals.priority == PriorityMode::MaxFps || low_ram)
        && !goals.keep_visual_clarity
        && goals.priority != PriorityMode::VisualClarity
    {
        "Voxel"
    } else {
        "Automatic"
    };
    let cur_lighting = r_str(store, "preferredLightingTechnology");
    let lighting_reason = match want_lighting {
        "Voxel" => format!(
            "Voxel lighting eliminates heavy dynamic shadow passes — ideal for {} in {} mode.",
            primary_gpu_name,
            goals.priority.label()
        ),
        "Future" => format!(
            "{} ({} MB VRAM) supports Future lighting for crisp real-time shadows and speculars.",
            primary_gpu_name, vram_mb
        ),
        _ => "Automatic preserves each game's intended lighting while avoiding unnecessary GPU overhead.".into(),
    };
    push_rec(
        &mut recs,
        "app.lighting",
        RecommendationCategory::App,
        "Preferred Lighting Technology",
        cur_lighting.clone(),
        want_lighting,
        lighting_reason,
        if !hw.has_discrete_gpu || goals.priority == PriorityMode::MaxFps {
            RecommendationImpact::High
        } else {
            RecommendationImpact::Medium
        },
        false,
        cur_lighting.eq_ignore_ascii_case(want_lighting),
        RecommendationAction::SetNestedStr {
            obj: RS,
            field: "preferredLightingTechnology",
            value: want_lighting.to_owned(),
            default: "Automatic",
        },
    );

    // 7. Disable Post-Processing & Player Shadows
    let want_no_postfx = !goals.keep_visual_clarity
        && goals.priority != PriorityMode::VisualClarity
        && (goals.priority == PriorityMode::MaxFps || !hw.has_discrete_gpu || low_ram);
    let cur_no_postfx = r_bool(store, "disablePostProcessingEffects");
    push_rec(
        &mut recs,
        "app.disable_postfx",
        RecommendationCategory::App,
        "Disable Post-Processing (Bloom/Blur)",
        bool_label(cur_no_postfx),
        bool_label(want_no_postfx),
        if want_no_postfx {
            format!("Removes heavy bloom, depth-of-field, and screen blur passes on {primary_gpu_name}.")
        } else {
            "Keeps game bloom and color grading intact for Visual Clarity / Balanced fidelity.".into()
        },
        RecommendationImpact::Medium,
        false,
        cur_no_postfx == want_no_postfx,
        RecommendationAction::SetNestedBool {
            obj: RS,
            field: "disablePostProcessingEffects",
            value: want_no_postfx,
            default: false,
        },
    );

    let want_no_shadows = !goals.keep_visual_clarity
        && goals.priority != PriorityMode::VisualClarity
        && (!hw.has_discrete_gpu || low_ram || goals.priority == PriorityMode::MaxFps);
    let cur_no_shadows = r_bool(store, "disablePlayerShadows");
    push_rec(
        &mut recs,
        "app.disable_shadows",
        RecommendationCategory::App,
        "Disable Player Shadows",
        bool_label(cur_no_shadows),
        bool_label(want_no_shadows),
        if want_no_shadows {
            format!("Cutting character shadow draw calls reduces GPU frame time on {primary_gpu_name}.")
        } else {
            "Retains character shadows for spatial depth and visual clarity.".into()
        },
        RecommendationImpact::Medium,
        false,
        cur_no_shadows == want_no_shadows,
        RecommendationAction::SetNestedBool {
            obj: RS,
            field: "disablePlayerShadows",
            value: want_no_shadows,
            default: false,
        },
    );

    // 8. CPU Logical Processor Tag (tailored to actual core count & AC/battery)
    let want_cpu_tag = recommended_cpu_tag(hw, goals);
    let cur_cpu_idx = fastflags::combo_index(store.get_field(FFS, "FFSForceLogicalProcessorsCombo").as_deref(), &CPU_TAGS);
    let cur_cpu_tag = CPU_TAGS[cur_cpu_idx];
    let cpu_reason = if want_cpu_tag == "Automatic" {
        format!(
            "Detected {} ({}C/{}T){}: Automatic avoids thread oversubscription and saves power.",
            hw.cpu_name,
            hw.physical_cores,
            hw.logical_cpus,
            if hw.on_battery { " on battery" } else { "" }
        )
    } else {
        format!(
            "Detected {} ({}C/{}T) on AC power — assigning {} worker threads matches your core topology cleanly.",
            hw.cpu_name, hw.physical_cores, hw.logical_cpus, want_cpu_tag
        )
    };
    push_rec(
        &mut recs,
        "app.cpu_threads",
        RecommendationCategory::App,
        "CPU Parallel Worker Threads",
        if cur_cpu_tag == "Automatic" { "Automatic".into() } else { format!("{cur_cpu_tag} Cores") },
        if want_cpu_tag == "Automatic" { "Automatic".into() } else { format!("{want_cpu_tag} Cores") },
        cpu_reason,
        RecommendationImpact::Medium,
        false,
        cur_cpu_tag.eq_ignore_ascii_case(want_cpu_tag),
        RecommendationAction::SetNestedStr {
            obj: FFS,
            field: "FFSForceLogicalProcessorsCombo",
            value: format!("tag:{want_cpu_tag}"),
            default: "tag:Automatic",
        },
    );

    // 9. Low-RAM Memory Probing
    let cur_mem_probe = ffs_bool(store, "FFSMemoryProbingToggle");
    push_rec(
        &mut recs,
        "app.ffs_memory_probing",
        RecommendationCategory::App,
        "Low-RAM Memory Probing",
        bool_label(cur_mem_probe),
        bool_label(low_ram),
        if low_ram {
            format!(
                "{:.1} GB total RAM ({:.1} GB free) — memory probing trims Roblox asset reserves to prevent stuttering.",
                hw.ram_total_mb as f64 / 1024.0,
                hw.ram_avail_mb as f64 / 1024.0
            )
        } else {
            format!(
                "{:.0} GB total RAM detected — plenty of headroom without aggressive memory probing.",
                hw.ram_total_mb as f64 / 1024.0
            )
        },
        if low_ram { RecommendationImpact::High } else { RecommendationImpact::Low },
        false,
        cur_mem_probe == low_ram,
        RecommendationAction::SetNestedBool {
            obj: FFS,
            field: "FFSMemoryProbingToggle",
            value: low_ram,
            default: false,
        },
    );

    // 10. TaskScheduler Avoid-Sleep & CFrame Optimization
    let want_avoid_sleep = !battery_constrained
        && (goals.low_input_lag || goals.priority == PriorityMode::MaxFps || goals.priority == PriorityMode::Balanced);
    let cur_avoid_sleep = ffs_bool(store, "FFSAvoidSleepToggle");
    push_rec(
        &mut recs,
        "app.ffs_avoid_sleep",
        RecommendationCategory::App,
        "Avoid TaskScheduler Thread Sleep",
        bool_label(cur_avoid_sleep),
        bool_label(want_avoid_sleep),
        if want_avoid_sleep {
            "Keeps Roblox worker threads awake on AC power for tighter frame times and lower input latency."
        } else {
            "Battery / laptop mode — allowing thread sleep prevents constant CPU boost and battery drain."
        },
        RecommendationImpact::Medium,
        false,
        cur_avoid_sleep == want_avoid_sleep,
        RecommendationAction::SetNestedBool {
            obj: FFS,
            field: "FFSAvoidSleepToggle",
            value: want_avoid_sleep,
            default: false,
        },
    );

    let cur_cframe = ffs_bool(store, "FFSOptimizeCFrameToggle");
    push_rec(
        &mut recs,
        "app.ffs_optimize_cframe",
        RecommendationCategory::App,
        "Optimize CFrame Updates",
        bool_label(cur_cframe),
        "On",
        "Enables Roblox's optimized CFrame math paths to lower CPU overhead across all hardware tiers.",
        RecommendationImpact::Low,
        false,
        cur_cframe,
        RecommendationAction::SetNestedBool {
            obj: FFS,
            field: "FFSOptimizeCFrameToggle",
            value: true,
            default: false,
        },
    );

    // 11. Telemetry & Safe Network FastFlag Settings toggles
    if goals.disable_telemetry {
        let cur_tel = ffs_bool(store, "FFSDisableTelemetryToggle");
        push_rec(
            &mut recs,
            "app.ffs_telemetry",
            RecommendationCategory::App,
            "Disable Roblox Telemetry (FastFlag Settings)",
            bool_label(cur_tel),
            "On",
            "Disables Roblox telemetry reporters to reduce background HTTP overhead and improve privacy.",
            RecommendationImpact::Low,
            false,
            cur_tel,
            RecommendationAction::SetNestedBool {
                obj: FFS,
                field: "FFSDisableTelemetryToggle",
                value: true,
                default: false,
            },
        );
    }

    if goals.network_ping {
        let cur_lag = ffs_bool(store, "FFSLessLagToggle");
        let cur_rep = ffs_bool(store, "FFSLargeReplicatorToggle");
        let both_on = cur_lag && cur_rep;
        push_rec(
            &mut recs,
            "app.ffs_network",
            RecommendationCategory::App,
            "Safe Network Bandwidth & Replicator Tuning",
            if both_on { "On" } else { "Partial / Off" },
            "On",
            "Enables safe bandwidth catchup & LargeReplicator flags (zero SenderRate cheats) to smooth network bursts.",
            RecommendationImpact::Medium,
            false,
            both_on,
            RecommendationAction::SetNestedMultiBool {
                obj: FFS,
                fields: vec![
                    ("FFSLessLagToggle", true, false),
                    ("FFSLargeReplicatorToggle", true, false),
                ],
            },
        );
    }

    // =========================================================================
    // LAYER 2: Roblox FastFlags (Merge into Editor/Profile OR Advisor Preset)
    // =========================================================================
    if !ffm_primary {
        // 1. Safe Direct3D 11 Boot Renderer (prevents white-screen OpenGL + DisableD3D11 conflict)
        let has_d3d11 = find_flag_ci(current_flags, "FFlagDebugGraphicsPreferD3D11")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let bad_gl = find_flag_ci(current_flags, "FFlagDebugGraphicsPreferOpenGL")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let bad_no_d3d11 = find_flag_ci(current_flags, "FFlagDebugGraphicsDisableDirect3D11")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let d3d11_ok = has_d3d11 && !bad_gl && !bad_no_d3d11;
        let cur_ren = if bad_gl || bad_no_d3d11 {
            "Conflicting OpenGL / D3D11 Disabled!"
        } else if has_d3d11 {
            "Direct3D 11"
        } else {
            "Automatic (Unpinned)"
        };
        push_rec(
            &mut recs,
            "ff.renderer_d3d11",
            RecommendationCategory::FastFlags,
            "Direct3D 11 Safe Boot Renderer",
            cur_ren,
            "Direct3D 11",
            if bad_gl || bad_no_d3d11 {
                "Conflicting OpenGL/DisableDirect3D11 flags detected — these cause blank white screens on Windows; restoring Direct3D 11."
            } else {
                "Pins Roblox to Direct3D 11 on Windows 10/11 for the most stable frame pacing and lowest driver overhead."
            },
            if bad_gl || bad_no_d3d11 { RecommendationImpact::High } else { RecommendationImpact::Medium },
            false,
            d3d11_ok,
            RecommendationAction::SetFastFlags {
                pairs: vec![("FFlagDebugGraphicsPreferD3D11".into(), "True".into())],
                remove_keys: vec![
                    "FFlagDebugGraphicsPreferOpenGL".into(),
                    "FFlagDebugGraphicsDisableDirect3D11".into(),
                ],
            },
        );

        // 2. Texture Quality Override tailored to VRAM / RAM / Goal
        let (want_tq, tq_label, tq_reason) = if (low_vram || low_ram)
            && !goals.keep_visual_clarity
            && goals.priority != PriorityMode::VisualClarity
        {
            (
                "0",
                "Low (0)",
                format!(
                    "{} ({} MB VRAM, {:.1} GB RAM) — lowering texture mip level prevents VRAM exhaustion and hitching.",
                    primary_gpu_name,
                    vram_mb,
                    hw.ram_total_mb as f64 / 1024.0
                ),
            )
        } else if goals.priority == PriorityMode::MaxFps && !goals.keep_visual_clarity {
            (
                "1",
                "Performance (1)",
                format!("Max FPS mode on {primary_gpu_name} — lighter texture streaming trims frame-time spikes."),
            )
        } else if hw.has_discrete_gpu && vram_mb >= 8_192 && (goals.priority == PriorityMode::VisualClarity || goals.keep_visual_clarity) {
            (
                "3",
                "High (3)",
                format!("{primary_gpu_name} has {vram_mb} MB dedicated VRAM — full-resolution textures stay sharp with zero stutter."),
            )
        } else {
            (
                "2",
                "Balanced (2)",
                format!("Balanced texture quality fits comfortably in {vram_mb} MB VRAM on {primary_gpu_name}."),
            )
        };
        let cur_tq_en = find_flag_ci(current_flags, "DFFlagTextureQualityOverrideEnabled")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let cur_tq_val = find_flag_ci(current_flags, "DFIntTextureQualityOverride");
        let tq_ok = cur_tq_en && cur_tq_val == Some(want_tq);
        let cur_tq_label = if cur_tq_en {
            format!("Override ({})", cur_tq_val.unwrap_or("unset"))
        } else {
            "Default".into()
        };
        push_rec(
            &mut recs,
            "ff.texture_quality",
            RecommendationCategory::FastFlags,
            "Texture Quality Budget (FastFlag)",
            cur_tq_label,
            tq_label,
            tq_reason,
            if low_vram || low_ram { RecommendationImpact::High } else { RecommendationImpact::Medium },
            false,
            tq_ok,
            RecommendationAction::SetFastFlags {
                pairs: vec![
                    ("DFFlagTextureQualityOverrideEnabled".into(), "True".into()),
                    ("DFIntTextureQualityOverride".into(), want_tq.into()),
                ],
                remove_keys: Vec::new(),
            },
        );

        // 3. GUI Blur removal for Max FPS / iGPU / Low Input Lag
        if !goals.keep_visual_clarity
            && goals.priority != PriorityMode::VisualClarity
            && (goals.priority == PriorityMode::MaxFps || !hw.has_discrete_gpu || goals.low_input_lag)
        {
            let cur_blur = find_flag_ci(current_flags, "FIntRobloxGuiBlurIntensity");
            let blur_ok = cur_blur == Some("0");
            push_rec(
                &mut recs,
                "ff.gui_blur",
                RecommendationCategory::FastFlags,
                "Disable Heavy In-Game Menu Blur",
                cur_blur.map_or("Default".into(), |v| format!("Intensity {v}")),
                "0 (Off)",
                "Removes full-screen Gaussian blur shaders behind menus to prevent GPU stalls when opening ESC/inventory.",
                RecommendationImpact::Low,
                false,
                blur_ok,
                RecommendationAction::SetFastFlags {
                    pairs: vec![("FIntRobloxGuiBlurIntensity".into(), "0".into())],
                    remove_keys: Vec::new(),
                },
            );
        }

        // 4. Low-RAM / iGPU Cache Budget FastFlags
        if low_ram || !hw.has_discrete_gpu {
            let cur_jobs = find_flag_ci(current_flags, "DFIntTextureCompositorActiveJobs");
            let cur_slice = find_flag_ci(current_flags, "FIntTerrainArraySliceSize");
            let cache_ok = cur_jobs == Some("1") && cur_slice == Some("4");
            push_rec(
                &mut recs,
                "ff.low_ram_cache",
                RecommendationCategory::FastFlags,
                "Low-Memory Texture & Terrain Budget",
                if cache_ok { "Compact (1 / 4)" } else { "Default" },
                "Compact (1 / 4)",
                format!(
                    "Limits texture compositor jobs and terrain slice size for {:.1} GB RAM / {} to prevent out-of-memory stutters.",
                    hw.ram_total_mb as f64 / 1024.0,
                    primary_gpu_name
                ),
                RecommendationImpact::High,
                false,
                cache_ok,
                RecommendationAction::SetFastFlags {
                    pairs: vec![
                        ("DFIntTextureCompositorActiveJobs".into(), "1".into()),
                        ("FIntTerrainArraySliceSize".into(), "4".into()),
                    ],
                    remove_keys: Vec::new(),
                },
            );
        }

        // 5. Telemetry FastFlags
        if goals.disable_telemetry {
            let t1 = find_flag_ci(current_flags, "FFlagEnableTelemetryProtocol")
                .is_some_and(|v| v.eq_ignore_ascii_case("false"));
            let t2 = find_flag_ci(current_flags, "FLogRobloxTelemetry") == Some("0");
            let t3 = find_flag_ci(current_flags, "FFlagOpenTelemetryEnabled")
                .is_some_and(|v| v.eq_ignore_ascii_case("false"));
            let tel_ok = t1 && t2 && t3;
            push_rec(
                &mut recs,
                "ff.telemetry_flags",
                RecommendationCategory::FastFlags,
                "Block Roblox Telemetry Endpoints (FastFlags)",
                if tel_ok { "Blocked" } else { "Enabled / Partial" },
                "Blocked",
                "Sets FFlagEnableTelemetryProtocol=False, FLogRobloxTelemetry=0, and FFlagOpenTelemetryEnabled=False.",
                RecommendationImpact::Low,
                false,
                tel_ok,
                RecommendationAction::SetFastFlags {
                    pairs: vec![
                        ("FFlagEnableTelemetryProtocol".into(), "False".into()),
                        ("FLogRobloxTelemetry".into(), "0".into()),
                        ("FFlagOpenTelemetryEnabled".into(), "False".into()),
                    ],
                    remove_keys: Vec::new(),
                },
            );
        }
    }

    // =========================================================================
    // LAYER 3: Windows Optimizer Tweaks (from `optimizer::TWEAKS`)
    // =========================================================================
    let opt_on = |id: &str| optimizer_states.get(id).copied().unwrap_or(false);

    // 1. Windows Game Mode (HKCU, no admin)
    let gm_on = hw.game_mode_enabled || opt_on("GameMode");
    push_rec(
        &mut recs,
        "win.GameMode",
        RecommendationCategory::Windows,
        "Windows Game Mode",
        if gm_on { "Enabled" } else { "Disabled" },
        "Enabled",
        format!("Lets {} prioritize Roblox threads and suppress background update notifications while playing.", hw.os_label()),
        RecommendationImpact::Medium,
        false,
        gm_on,
        RecommendationAction::ApplyOptimizerTweak { tweak_id: "GameMode" },
    );

    // 2. Disable Background Recording / Game DVR (HKLM, Admin)
    if goals.priority != PriorityMode::VisualClarity || goals.low_input_lag || low_ram || !hw.has_discrete_gpu {
        let dvr_off = opt_on("BackgroundRecording");
        push_rec(
            &mut recs,
            "win.BackgroundRecording",
            RecommendationCategory::Windows,
            "Disable Background Recording (Game DVR)",
            if dvr_off { "Disabled (Clean)" } else { "Enabled / Default" },
            "Disabled (Clean)",
            "Stops Xbox Game DVR from encoding video in the background, freeing GPU encoder cycles and RAM.",
            if !hw.has_discrete_gpu || low_ram { RecommendationImpact::High } else { RecommendationImpact::Medium },
            true,
            dvr_off,
            RecommendationAction::ApplyOptimizerTweak { tweak_id: "BackgroundRecording" },
        );
    }

    // 3. Fullscreen Optimizations (HKCU, no admin)
    if goals.low_input_lag || goals.priority == PriorityMode::MaxFps || !hw.is_win11 {
        let fse_on = opt_on("FullscreenOptimizations");
        push_rec(
            &mut recs,
            "win.FullscreenOptimizations",
            RecommendationCategory::Windows,
            "Optimize Fullscreen Presentation",
            if fse_on { "Optimized" } else { "Default" },
            "Optimized",
            if !hw.is_win11 {
                "On Windows 10, disabling DWM Fullscreen Optimizations reduces compositor frame queuing latency."
            } else {
                "Reduces DWM flip-model overhead for lower click-to-photon latency in fullscreen Roblox."
            },
            RecommendationImpact::Medium,
            false,
            fse_on,
            RecommendationAction::ApplyOptimizerTweak { tweak_id: "FullscreenOptimizations" },
        );
    }

    // 4. HAGS — ONLY for modern discrete GPUs (>= 4 GB VRAM, Win10 2004+ / Win11, AC power)
    if hw.has_discrete_gpu && vram_mb >= 4_096 && hw.win_build >= 19_041 && !battery_constrained {
        let hags_on = hw.hags_enabled || opt_on("HardwareAcceleratedGpuScheduling");
        push_rec(
            &mut recs,
            "win.HardwareAcceleratedGpuScheduling",
            RecommendationCategory::Windows,
            "Hardware-Accelerated GPU Scheduling (HAGS)",
            if hags_on { "Enabled" } else { "Disabled" },
            "Enabled (Restart required)",
            format!(
                "{} ({} MB VRAM) on {} supports HAGS to offload frame scheduling from CPU to GPU.",
                primary_gpu_name,
                vram_mb,
                hw.os_label()
            ),
            RecommendationImpact::Medium,
            true,
            hags_on,
            RecommendationAction::ApplyOptimizerTweak {
                tweak_id: "HardwareAcceleratedGpuScheduling",
            },
        );
    }

    // 5. Power Plan (AC Desktop vs Battery Laptop!)
    if !battery_constrained
        && (goals.priority == PriorityMode::MaxFps || goals.priority == PriorityMode::Balanced || goals.low_input_lag)
    {
        let perf_plan = hw.is_power_plan_performance() || opt_on("PerformancePowerPlan");
        push_rec(
            &mut recs,
            "win.PerformancePowerPlan",
            RecommendationCategory::Windows,
            "Performance Power Plan",
            hw.power_plan_name.clone(),
            "High / Ultimate Performance",
            "Plugged into AC power — prevents aggressive CPU core parking and frequency drops mid-match.",
            RecommendationImpact::High,
            true,
            perf_plan,
            RecommendationAction::ApplyOptimizerTweak { tweak_id: "PerformancePowerPlan" },
        );
    } else if battery_constrained {
        let battery_safe = !hw.is_power_plan_performance();
        push_rec(
            &mut recs,
            "win.PowerPlanBatteryCheck",
            RecommendationCategory::Windows,
            "Battery-Safe Power Plan",
            hw.power_plan_name.clone(),
            "Balanced / Power Saver",
            "On battery / laptop mode, keeping Balanced avoids thermal throttling and rapid battery drain.",
            RecommendationImpact::Low,
            false,
            battery_safe,
            RecommendationAction::InformationalOnly,
        );
    }

    // 6. Multimedia Scheduler (MMCSS) — AC non-battery latency/FPS boost
    if !battery_constrained && (goals.priority == PriorityMode::MaxFps || goals.low_input_lag || goals.network_ping) {
        let mmcss_on = opt_on("OptimizeMultimediaScheduler");
        push_rec(
            &mut recs,
            "win.OptimizeMultimediaScheduler",
            RecommendationCategory::Windows,
            "Multimedia Scheduler (MMCSS Games Profile)",
            if mmcss_on { "Optimized" } else { "Default" },
            "Optimized",
            "Removes MMCSS network throttling and sets High GPU/CPU scheduling priority for the Games task.",
            RecommendationImpact::Medium,
            true,
            mmcss_on,
            RecommendationAction::ApplyOptimizerTweak { tweak_id: "OptimizeMultimediaScheduler" },
        );
    }

    // 7. Disable Background Apps (HKCU, no admin)
    if low_ram || goals.priority == PriorityMode::MaxFps || battery_constrained {
        let bg_off = opt_on("DisableBackgroundApps");
        push_rec(
            &mut recs,
            "win.DisableBackgroundApps",
            RecommendationCategory::Windows,
            "Disable Background Windows Apps",
            if bg_off { "Disabled" } else { "Allowed" },
            "Disabled",
            "Stops background Store apps from waking the CPU and consuming memory while Roblox runs.",
            if low_ram || battery_constrained { RecommendationImpact::High } else { RecommendationImpact::Low },
            false,
            bg_off,
            RecommendationAction::ApplyOptimizerTweak { tweak_id: "DisableBackgroundApps" },
        );
    }

    // 8. Disable Shell Visual Effects (ONLY for low-end / iGPU / Low-RAM machines — never pushed on 32GB RTX!)
    if (!hw.has_discrete_gpu || low_ram)
        && !goals.keep_visual_clarity
        && goals.priority != PriorityMode::VisualClarity
    {
        let fx_off = opt_on("DisableVisualEffects");
        push_rec(
            &mut recs,
            "win.DisableVisualEffects",
            RecommendationCategory::Windows,
            "Disable Desktop Visual Effects",
            if fx_off { "Disabled" } else { "Enabled" },
            "Disabled",
            format!(
                "Turning off taskbar animations and shell transparency frees desktop GPU memory on {}.",
                primary_gpu_name
            ),
            RecommendationImpact::Medium,
            false,
            fx_off,
            RecommendationAction::ApplyOptimizerTweak { tweak_id: "DisableVisualEffects" },
        );
    }

    // 9. Windows Telemetry & Advertising (ONLY when Telemetry goal checked)
    if goals.disable_telemetry {
        let ads_off = opt_on("DisableAdvertisingAndSuggestions");
        push_rec(
            &mut recs,
            "win.DisableAdvertisingAndSuggestions",
            RecommendationCategory::Windows,
            "Disable Windows Advertising & Suggested Apps",
            if ads_off { "Disabled" } else { "Default" },
            "Disabled",
            "Turns off Windows Advertising ID and silent suggested app installs (HKCU, zero Defender/Update changes).",
            RecommendationImpact::Low,
            false,
            ads_off,
            RecommendationAction::ApplyOptimizerTweak {
                tweak_id: "DisableAdvertisingAndSuggestions",
            },
        );

        let tel_off = opt_on("DisableTelemetry");
        push_rec(
            &mut recs,
            "win.DisableTelemetry",
            RecommendationCategory::Windows,
            "Disable Windows Telemetry (DiagTrack)",
            if tel_off { "Disabled" } else { "Enabled" },
            "Disabled",
            "Sets AllowTelemetry=0 and disables DiagTrack & CEIP tasks to stop background disk/network spikes.",
            RecommendationImpact::Medium,
            true,
            tel_off,
            RecommendationAction::ApplyOptimizerTweak { tweak_id: "DisableTelemetry" },
        );
    }

    // 10. Ping Shield TCP (ONLY when Network / Ping goal checked)
    if goals.network_ping {
        let tcp_on = opt_on("PingTcp");
        push_rec(
            &mut recs,
            "win.PingTcp",
            RecommendationCategory::Windows,
            "TCP Low-Latency (Disable Nagle)",
            if tcp_on { "Enabled" } else { "Default" },
            "Enabled",
            "Sets TcpAckFrequency=1 and TCPNoDelay=1 on the active default-route adapter for snappier packets.",
            RecommendationImpact::Medium,
            true,
            tcp_on,
            RecommendationAction::ApplyOptimizerTweak { tweak_id: "PingTcp" },
        );
    }

    // =========================================================================
    // LAYER 4: GPU Profile (`UserGpuPreferences` + NVIDIA `.nip`)
    // =========================================================================
    let cur_gpu_mode = store.get_str("gpuPerfMode", "Default");
    let reg_gpu_active = optimizer_states.get(GPU_HIGH_PERF_STATE_KEY).copied();

    let (want_gpu_mode, want_high_perf, gpu_impact, gpu_reason) = if hw.has_discrete_gpu
        && goals.priority != PriorityMode::BatteryLaptop
        && (!hw.on_battery || hw.is_hybrid_gpu)
    {
        let is_nvidia = hw.primary_gpu().is_some_and(|g| g.vendor == GpuVendor::Nvidia);
        let mode = if is_nvidia { "NVIDIA" } else { "High Performance" };
        let reason = if hw.is_hybrid_gpu {
            let igpu_name = hw
                .gpus
                .iter()
                .find(|g| g.is_integrated && !g.is_software)
                .map_or("Integrated GPU", |g| g.name.as_str());
            format!(
                "Dual-GPU laptop detected ({igpu_name} + {primary_gpu_name}) — pins RobloxPlayerBeta.exe to {primary_gpu_name} via Windows DirectX UserGpuPreferences."
            )
        } else if is_nvidia {
            format!(
                "NVIDIA discrete GPU detected ({primary_gpu_name}) — sets High Performance GPU preference and exports an optimized NVIDIA .nip profile."
            )
        } else {
            format!(
                "Discrete GPU detected ({primary_gpu_name}) — pins RobloxPlayerBeta.exe to High Performance in Windows DirectX UserGpuPreferences."
            )
        };
        (
            mode,
            true,
            if hw.is_hybrid_gpu { RecommendationImpact::High } else { RecommendationImpact::Medium },
            reason,
        )
    } else {
        let reason = if !hw.has_discrete_gpu {
            format!("Integrated-only graphics ({primary_gpu_name}) — Default GPU preference avoids unnecessary power draw.")
        } else {
            "Battery / Laptop mode — Default GPU preference lets Windows conserve battery when unplugged.".into()
        };
        ("Default", false, RecommendationImpact::Low, reason)
    };

    let gpu_ok = if !want_high_perf {
        cur_gpu_mode.is_empty() || cur_gpu_mode.eq_ignore_ascii_case("Default")
    } else {
        cur_gpu_mode.eq_ignore_ascii_case(want_gpu_mode) && reg_gpu_active.unwrap_or(true)
    };
    push_rec(
        &mut recs,
        "gpu.high_perf_pref",
        RecommendationCategory::Gpu,
        "Windows High-Performance GPU Profile",
        if cur_gpu_mode.is_empty() { "Default".into() } else { cur_gpu_mode },
        want_gpu_mode,
        gpu_reason,
        gpu_impact,
        false,
        gpu_ok,
        RecommendationAction::SetGpuProfile {
            mode: want_gpu_mode.to_owned(),
            high_perf: want_high_perf,
        },
    );

    let pending_count = recs.iter().filter(|r| !r.is_optimal).count();
    let optimal_count = recs.len() - pending_count;

    AdvisorReport {
        hardware: hw.clone(),
        tier,
        recommendations: recs,
        pending_count,
        optimal_count,
    }
}

// ---- Atomic Snapshot, Apply & Undo Engine ----

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdvisorSnapshot {
    pub version: u32,
    pub created_at: u64,
    #[serde(default)]
    pub prev_settings: BTreeMap<String, Value>,
    #[serde(default)]
    pub prev_nested: BTreeMap<String, BTreeMap<String, Value>>,
    #[serde(default)]
    pub fastflags_touched: bool,
    #[serde(default)]
    pub prev_fastflags_json: Option<String>,
    #[serde(default)]
    pub prev_profile_flags: Option<(String, Option<String>)>,
    #[serde(default)]
    pub user_presets_touched: bool,
    #[serde(default)]
    pub prev_user_presets_json: Option<String>,
    #[serde(default)]
    pub applied_optimizer_tweaks: Vec<String>,
    #[serde(default)]
    pub gpu_touched: bool,
    #[serde(default)]
    pub prev_gpu_high_perf: bool,
    #[serde(default)]
    pub applied_item_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplySummary {
    pub applied_count: usize,
    pub skipped_admin_count: usize,
    pub warnings: Vec<String>,
    pub snapshot_saved: bool,
}

impl ApplySummary {
    pub fn format_message(&self) -> String {
        let mut msg = format!("Applied {} recommendation(s).", self.applied_count);
        if self.skipped_admin_count > 0 {
            msg.push_str(&format!(" Skipped {} admin item(s).", self.skipped_admin_count));
        }
        if !self.warnings.is_empty() {
            msg.push_str(&format!(" Notes: {}", self.warnings.join(" | ")));
        }
        msg
    }
}

/// Environment paths and backends so `apply_selected` & `undo_last_snapshot` are 100% unit-testable offline.
pub struct AdvisorApplyContext<'a> {
    pub app_dir: PathBuf,
    pub settings_path: PathBuf,
    pub snapshot_path: PathBuf,
    pub fastflags_path: PathBuf,
    pub user_presets_path: PathBuf,
    pub optimizer_state_path: PathBuf,
    pub roblox_exe: Option<PathBuf>,
    pub optimizer_backend: Option<&'a dyn OptimizerBackend>,
    pub gpu_backend: &'a dyn GpuRegBackend,
    pub allow_uac_elevation: bool,
    pub export_nvidia_nip: bool,
}

impl AdvisorApplyContext<'static> {
    pub fn live() -> Self {
        let app_dir = settings::app_dir();
        Self {
            snapshot_path: app_dir.join(SNAPSHOT_FILE_NAME),
            fastflags_path: fastflags::user_flags_path(),
            user_presets_path: presets::user_presets_path(),
            optimizer_state_path: optimizer::state_path(),
            settings_path: Settings::default_path(),
            app_dir,
            roblox_exe: roblox::find_player(),
            optimizer_backend: None,
            gpu_backend: &Win32GpuRegBackend,
            allow_uac_elevation: true,
            export_nvidia_nip: true,
        }
    }
}

pub fn snapshot_path() -> PathBuf {
    settings::app_dir().join(SNAPSHOT_FILE_NAME)
}

pub fn has_snapshot(path: &Path) -> bool {
    path.is_file()
}

pub fn load_snapshot(path: &Path) -> Result<Option<AdvisorSnapshot>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(path).map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let snap: AdvisorSnapshot = serde_json::from_slice(body)
        .map_err(|e| format!("Could not parse advisor-snapshot.json: {e}"))?;
    if snap.version == 0 {
        return Err("advisor-snapshot.json has invalid version 0".into());
    }
    Ok(Some(snap))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read_opt_text(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

/// Applies the selected `items` atomically after persisting a full rollback snapshot to `ctx.snapshot_path`.
pub fn apply_selected(
    items: &[&AdvisorRecommendation],
    flag_apply_mode: FlagApplyMode,
    store: &Settings,
    ctx: &AdvisorApplyContext<'_>,
) -> Result<ApplySummary, String> {
    let actionable: Vec<&AdvisorRecommendation> = items
        .iter()
        .copied()
        .filter(|r| !r.is_optimal && !matches!(r.action, RecommendationAction::InformationalOnly))
        .collect();
    if actionable.is_empty() {
        return Ok(ApplySummary::default());
    }

    // 1. Capture complete pre-apply baseline snapshot BEFORE any mutation.
    let mut snap = AdvisorSnapshot {
        version: 1,
        created_at: unix_now(),
        prev_settings: BTreeMap::new(),
        prev_nested: BTreeMap::new(),
        fastflags_touched: false,
        prev_fastflags_json: None,
        prev_profile_flags: None,
        user_presets_touched: false,
        prev_user_presets_json: None,
        applied_optimizer_tweaks: Vec::new(),
        gpu_touched: false,
        prev_gpu_high_perf: false,
        applied_item_ids: Vec::new(),
    };

    let active_profile_id =
        version_profiles::ProfilesState::load(&version_profiles::state_path(&ctx.app_dir)).active_profile_id;
    let existing_opt_state = optimizer::load_state(&ctx.optimizer_state_path).unwrap_or_default();

    let mut has_fastflag_actions = false;
    for item in &actionable {
        match &item.action {
            RecommendationAction::SetAppFpsLimit(_) => {
                snap.prev_settings
                    .entry("unlock240GlobalFpsRequested".into())
                    .or_insert_with(|| Value::from(store.get_i32("unlock240GlobalFpsRequested", 3000)));
                snap.prev_settings
                    .entry("unlock240GlobalFpsExplicitlySaved".into())
                    .or_insert_with(|| Value::Bool(store.get_bool("unlock240GlobalFpsExplicitlySaved", false)));
            }
            RecommendationAction::SetAppBool { key, default, .. } => {
                snap.prev_settings
                    .entry((*key).to_owned())
                    .or_insert_with(|| Value::Bool(store.get_bool(key, *default)));
            }
            RecommendationAction::SetNestedBool { obj, field, default, .. } => {
                let cur = store
                    .get_field(obj, field)
                    .map_or(*default, |v| v.eq_ignore_ascii_case("true"));
                snap.prev_nested
                    .entry((*obj).to_owned())
                    .or_default()
                    .entry((*field).to_owned())
                    .or_insert_with(|| Value::Bool(cur));
            }
            RecommendationAction::SetNestedStr { obj, field, default, .. } => {
                let cur = store.get_field(obj, field).unwrap_or_else(|| (*default).to_owned());
                snap.prev_nested
                    .entry((*obj).to_owned())
                    .or_default()
                    .entry((*field).to_owned())
                    .or_insert_with(|| Value::String(cur));
            }
            RecommendationAction::SetNestedMultiBool { obj, fields } => {
                let map = snap.prev_nested.entry((*obj).to_owned()).or_default();
                for (field, _, default) in fields {
                    let cur = store
                        .get_field(obj, field)
                        .map_or(*default, |v| v.eq_ignore_ascii_case("true"));
                    map.entry((*field).to_owned()).or_insert_with(|| Value::Bool(cur));
                }
            }
            RecommendationAction::SetFastFlags { .. } => {
                has_fastflag_actions = true;
            }
            RecommendationAction::SetGpuProfile { .. } => {
                if !snap.gpu_touched {
                    snap.gpu_touched = true;
                    let cur_mode = store.get_str("gpuPerfMode", "Default");
                    snap.prev_gpu_high_perf =
                        !cur_mode.is_empty() && !cur_mode.eq_ignore_ascii_case("Default");
                    snap.prev_settings
                        .entry("gpuPerfMode".into())
                        .or_insert_with(|| Value::String(cur_mode));
                }
            }
            RecommendationAction::ApplyOptimizerTweak { .. } | RecommendationAction::InformationalOnly => {}
        }
    }

    if has_fastflag_actions {
        match flag_apply_mode {
            FlagApplyMode::MergeCurrentFlags => {
                snap.fastflags_touched = true;
                snap.prev_fastflags_json = read_opt_text(&ctx.fastflags_path);
                if let Some(pp) = version_profiles::profile_flags_path(&ctx.app_dir, &active_profile_id) {
                    snap.prev_profile_flags = Some((active_profile_id.clone(), read_opt_text(&pp)));
                }
            }
            FlagApplyMode::AutoExecutePreset => {
                snap.user_presets_touched = true;
                snap.prev_user_presets_json = read_opt_text(&ctx.user_presets_path);
            }
        }
    }

    // Write pre-mutation snapshot atomically BEFORE applying anything.
    let snap_bytes = serde_json::to_vec_pretty(&snap).map_err(|e| e.to_string())?;
    settings::write_atomic(&ctx.snapshot_path, &snap_bytes)
        .map_err(|e| format!("Could not write advisor snapshot {}: {e}", ctx.snapshot_path.display()))?;

    // 2. Apply all selected actions.
    let mut summary = ApplySummary { snapshot_saved: true, ..Default::default() };
    let mut ff_pairs: Vec<(String, String)> = Vec::new();
    let mut ff_removes: Vec<String> = Vec::new();
    let mut ff_item_ids: Vec<String> = Vec::new();
    let mut settings_changed = false;

    for item in &actionable {
        match &item.action {
            RecommendationAction::SetAppFpsLimit(fps) => {
                settings::set_fps_limit(store, *fps as i32);
                settings_changed = true;
                summary.applied_count += 1;
                snap.applied_item_ids.push(item.id.clone());
            }
            RecommendationAction::SetAppBool { key, value, .. } => {
                store.set(key, Value::Bool(*value));
                settings_changed = true;
                summary.applied_count += 1;
                snap.applied_item_ids.push(item.id.clone());
            }
            RecommendationAction::SetNestedBool { obj, field, value, .. } => {
                store.set_field(obj, field, Value::Bool(*value));
                settings_changed = true;
                summary.applied_count += 1;
                snap.applied_item_ids.push(item.id.clone());
            }
            RecommendationAction::SetNestedStr { obj, field, value, .. } => {
                store.set_field(obj, field, Value::String(value.clone()));
                settings_changed = true;
                summary.applied_count += 1;
                snap.applied_item_ids.push(item.id.clone());
            }
            RecommendationAction::SetNestedMultiBool { obj, fields } => {
                for (field, value, _) in fields {
                    store.set_field(obj, field, Value::Bool(*value));
                }
                settings_changed = true;
                summary.applied_count += 1;
                snap.applied_item_ids.push(item.id.clone());
            }
            RecommendationAction::SetFastFlags { pairs, remove_keys } => {
                for (k, v) in pairs {
                    if !presets::is_stripped_flag(k) {
                        flag_editor::upsert(&mut ff_pairs, k, v);
                    }
                }
                for rk in remove_keys {
                    ff_removes.push(rk.clone());
                }
                ff_item_ids.push(item.id.clone());
            }
            RecommendationAction::ApplyOptimizerTweak { tweak_id } => {
                let already_snapped = existing_opt_state.features.contains_key(*tweak_id);
                let res = if let Some(backend) = ctx.optimizer_backend {
                    optimizer::apply_tweak_with(&ctx.optimizer_state_path, backend, tweak_id, false)
                } else if ctx.allow_uac_elevation {
                    optimizer::set_tweak(tweak_id, true, false)
                } else {
                    let needs_admin = optimizer::find_tweak(tweak_id).is_some_and(|t| t.admin);
                    if needs_admin && !hw_probe::is_admin() {
                        summary.skipped_admin_count += 1;
                        continue;
                    }
                    optimizer::apply_tweak_with(&ctx.optimizer_state_path, &Win32OptimizerBackend, tweak_id, false)
                };
                match res {
                    Ok(()) => {
                        if !already_snapped && !snap.applied_optimizer_tweaks.iter().any(|x| x == tweak_id) {
                            snap.applied_optimizer_tweaks.push((*tweak_id).to_owned());
                        }
                        summary.applied_count += 1;
                        snap.applied_item_ids.push(item.id.clone());
                    }
                    Err(e) => {
                        summary.warnings.push(format!("{}: {e}", item.title));
                    }
                }
            }
            RecommendationAction::SetGpuProfile { mode, high_perf } => {
                store.set("gpuPerfMode", Value::String(mode.clone()));
                settings_changed = true;
                let pref_res = gpu::set_user_gpu_preference_with(
                    ctx.gpu_backend,
                    store,
                    &ctx.settings_path,
                    ctx.roblox_exe.as_deref(),
                    *high_perf,
                );
                if let Err(e) = pref_res {
                    summary.warnings.push(format!("GPU preference: {e}"));
                } else {
                    if ctx.export_nvidia_nip && mode.eq_ignore_ascii_case("NVIDIA") {
                        let opts = NvidiaNipOptions {
                            max_performance: true,
                            no_texture: store.get_bool("noTextureEnabled", false)
                                && store.get_str("noTextureMode", "").eq_ignore_ascii_case("NVIDIA"),
                            ansel_freestyle: false,
                        };
                        if let Err(e) = gpu::export_and_maybe_import_nvidia_nip(opts) {
                            summary.warnings.push(format!("NVIDIA .nip export: {e}"));
                        }
                    }
                    summary.applied_count += 1;
                    snap.applied_item_ids.push(item.id.clone());
                }
            }
            RecommendationAction::InformationalOnly => {}
        }
    }

    if settings_changed && !store.save() {
        summary.warnings.push("settings.json could not be saved".into());
    }

    // Apply collected FastFlag changes according to selected FlagApplyMode.
    if !ff_item_ids.is_empty() {
        match flag_apply_mode {
            FlagApplyMode::MergeCurrentFlags => {
                let mut list = read_opt_text(&ctx.fastflags_path)
                    .and_then(|s| flag_editor::parse_import(&s).ok())
                    .unwrap_or_default();
                for rk in &ff_removes {
                    flag_editor::delete(&mut list, rk);
                }
                for (k, v) in &ff_pairs {
                    flag_editor::upsert(&mut list, k, v);
                }
                let json = flag_editor::to_json(&list);
                settings::write_atomic(&ctx.fastflags_path, json.as_bytes())
                    .map_err(|e| format!("Could not write {}: {e}", ctx.fastflags_path.display()))?;
                if let Err(e) = version_profiles::save_profile_flags(&ctx.app_dir, &active_profile_id, &json) {
                    summary.warnings.push(format!("Profile fastflags sync: {e}"));
                }
            }
            FlagApplyMode::AutoExecutePreset => {
                let existing = presets::load_user_presets(&ctx.user_presets_path)
                    .into_iter()
                    .find(|p| p.id.eq_ignore_ascii_case(ADVISOR_PRESET_ID));
                let mut list = existing.map(|p| p.flags).unwrap_or_default();
                for rk in &ff_removes {
                    flag_editor::delete(&mut list, rk);
                }
                for (k, v) in &ff_pairs {
                    flag_editor::upsert(&mut list, k, v);
                }
                let preset = UserPreset {
                    id: ADVISOR_PRESET_ID.to_owned(),
                    name: ADVISOR_PRESET_NAME.to_owned(),
                    color: "#335fff".to_owned(),
                    source: "advisor".to_owned(),
                    created_at: unix_now(),
                    flags: list,
                    scope: crate::auto_presets::SCOPE_GLOBAL.to_owned(),
                    place_ids: String::new(),
                    auto_run: true,
                    disabled: Vec::new(),
                    ..Default::default()
                };
                presets::save_user_preset(&ctx.user_presets_path, preset)?;
            }
        }
        summary.applied_count += ff_item_ids.len();
        snap.applied_item_ids.extend(ff_item_ids);
    }

    // Persist updated snapshot containing exact list of applied optimizer tweaks & item IDs.
    let final_snap_bytes = serde_json::to_vec_pretty(&snap).map_err(|e| e.to_string())?;
    settings::write_atomic(&ctx.snapshot_path, &final_snap_bytes)
        .map_err(|e| format!("Could not update advisor snapshot: {e}"))?;

    log::line(
        LOG_CAT,
        &format!(
            "Applied {} fix(es) (mode={:?}, skipped_admin={})",
            summary.applied_count, flag_apply_mode, summary.skipped_admin_count
        ),
    );
    Ok(summary)
}

/// Restores everything captured in `ctx.snapshot_path` (`settings.json`, `fastflags.json` / active
/// profile / `user-presets.json`, GPU preference, and any newly applied Optimizer tweaks).
/// Removes `advisor-snapshot.json` only when every restore step succeeds.
pub fn undo_last_snapshot(store: &Settings, ctx: &AdvisorApplyContext<'_>) -> Result<usize, String> {
    let Some(snap) = load_snapshot(&ctx.snapshot_path)? else {
        return Err("No System Advisor snapshot available to undo.".into());
    };

    let mut errors = Vec::new();

    // 1. Restore top-level & nested settings.json keys
    let mut restored_settings = false;
    for (k, v) in &snap.prev_settings {
        store.set(k, v.clone());
        restored_settings = true;
    }
    for (obj, fields) in &snap.prev_nested {
        for (field, v) in fields {
            store.set_field(obj, field, v.clone());
            restored_settings = true;
        }
    }
    if restored_settings && !store.save() {
        errors.push("Could not save restored settings.json".into());
    }

    // 2. Restore fastflags.json + active profile flags if touched
    if snap.fastflags_touched {
        match &snap.prev_fastflags_json {
            Some(prev) => {
                if let Err(e) = settings::write_atomic(&ctx.fastflags_path, prev.as_bytes()) {
                    errors.push(format!("fastflags.json restore failed: {e}"));
                }
            }
            None => {
                if ctx.fastflags_path.exists() {
                    if let Err(e) = fs::remove_file(&ctx.fastflags_path) {
                        errors.push(format!("fastflags.json cleanup failed: {e}"));
                    }
                }
            }
        }
        if let Some((profile_id, prev_prof)) = &snap.prev_profile_flags {
            if let Some(pp) = version_profiles::profile_flags_path(&ctx.app_dir, profile_id) {
                match prev_prof {
                    Some(prev) => {
                        if let Err(e) = settings::write_atomic(&pp, prev.as_bytes()) {
                            errors.push(format!("Profile flags restore failed: {e}"));
                        }
                    }
                    None => {
                        if pp.exists() {
                            if let Err(e) = fs::remove_file(&pp) {
                                errors.push(format!("Profile flags cleanup failed: {e}"));
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. Restore user-presets.json if touched
    if snap.user_presets_touched {
        match &snap.prev_user_presets_json {
            Some(prev) => {
                if let Err(e) = settings::write_atomic(&ctx.user_presets_path, prev.as_bytes()) {
                    errors.push(format!("user-presets.json restore failed: {e}"));
                }
            }
            None => {
                if ctx.user_presets_path.exists() {
                    if let Err(e) = fs::remove_file(&ctx.user_presets_path) {
                        errors.push(format!("user-presets.json cleanup failed: {e}"));
                    }
                }
            }
        }
    }

    // 4. Restore GPU preference if touched
    if snap.gpu_touched {
        if let Err(e) = gpu::set_user_gpu_preference_with(
            ctx.gpu_backend,
            store,
            &ctx.settings_path,
            ctx.roblox_exe.as_deref(),
            snap.prev_gpu_high_perf,
        ) {
            errors.push(format!("GPU preference restore failed: {e}"));
        }
    }

    // 5. Restore only the Windows Optimizer tweaks newly applied by this Advisor batch
    for tweak_id in &snap.applied_optimizer_tweaks {
        let res = if let Some(backend) = ctx.optimizer_backend {
            optimizer::remove_tweak_with(&ctx.optimizer_state_path, backend, tweak_id)
        } else if ctx.allow_uac_elevation {
            optimizer::set_tweak(tweak_id, false, false)
        } else {
            optimizer::remove_tweak_with(&ctx.optimizer_state_path, &Win32OptimizerBackend, tweak_id)
        };
        if let Err(e) = res {
            errors.push(format!("Optimizer tweak {tweak_id} restore failed: {e}"));
        }
    }

    if errors.is_empty() {
        let _ = fs::remove_file(&ctx.snapshot_path);
        let count = snap.applied_item_ids.len().max(1);
        log::line(LOG_CAT, &format!("Undo complete: restored {count} advisor change(s)."));
        Ok(count)
    } else {
        Err(errors.join("; "))
    }
}

// ---- Slint UI Bridge ----

#[derive(Default)]
struct AdvisorRuntime {
    hw: Option<HardwareProfile>,
    optimizer_states: BTreeMap<String, bool>,
    report: Option<AdvisorReport>,
    /// Explicit per-item selection overrides so toggling goals/filters preserves user checkboxes.
    selected_overrides: BTreeMap<String, bool>,
}

fn goals_from_ui(ui: &AdvisorState<'_>) -> AdvisorGoals {
    AdvisorGoals {
        priority: PriorityMode::from_label(&ui.get_priority_mode()),
        disable_telemetry: ui.get_goal_telemetry(),
        low_input_lag: ui.get_goal_input_lag(),
        low_ram_mode: ui.get_goal_low_ram(),
        network_ping: ui.get_goal_network(),
        keep_visual_clarity: ui.get_goal_clarity(),
        fps_target: FpsTarget::from_ui(&ui.get_fps_target_mode(), &ui.get_fps_custom_value()),
        flag_apply_mode: FlagApplyMode::from_label(&ui.get_flag_apply_mode()),
    }
}

fn collect_current_flags(mode: FlagApplyMode) -> Vec<(String, String)> {
    let mut flags = read_opt_text(&fastflags::user_flags_path())
        .and_then(|s| flag_editor::parse_import(&s).ok())
        .unwrap_or_default();
    if mode == FlagApplyMode::AutoExecutePreset {
        if let Some(p) = presets::load_user_presets(&presets::user_presets_path())
            .into_iter()
            .find(|p| p.id.eq_ignore_ascii_case(ADVISOR_PRESET_ID) && p.auto_run)
        {
            for (k, v) in p.active_flags() {
                flag_editor::upsert(&mut flags, &k, &v);
            }
        }
    }
    flags
}

fn short_gpu_label(hw: &HardwareProfile) -> String {
    match hw.primary_gpu() {
        Some(g) if g.vram_mb >= 1024 => {
            format!("{} ({} GB) • {} Hz", g.name, (g.vram_mb + 512) / 1024, hw.primary_hz)
        }
        Some(g) => format!("{} • {} Hz", g.name, hw.primary_hz),
        None => format!("Unknown GPU • {} Hz", hw.primary_hz),
    }
}

fn short_cpu_ram_label(hw: &HardwareProfile) -> String {
    let ram_gb = (hw.ram_total_mb + 512) / 1024;
    format!("{}C/{}T • {} GB RAM", hw.physical_cores, hw.logical_cpus, ram_gb)
}

fn detail_line(hw: &HardwareProfile) -> String {
    let power_src = if hw.on_battery { "Battery" } else { "AC Power" };
    let hags = if hw.hags_enabled { "HAGS On" } else { "HAGS Off" };
    let gm = if hw.game_mode_enabled { "Game Mode On" } else { "Game Mode Off" };
    let disk_gb = hw.free_disk_mb / 1024;
    let hybrid = if hw.is_hybrid_gpu { " • Hybrid Dual-GPU" } else { "" };
    format!(
        "{} • {} • {}x{} @ {}Hz ({}% DPI) • {} • {} • {} • {} • {} GB free{}",
        hw.cpu_name,
        hw.os_label(),
        hw.primary_res.0,
        hw.primary_res.1,
        hw.primary_hz,
        hw.dpi_percent,
        power_src,
        hw.power_plan_name,
        hags,
        gm,
        disk_gb,
        hybrid
    )
}

fn recompute_and_render(app: &AppWindow, store: &Settings, rt: &mut AdvisorRuntime) {
    let ui = app.global::<AdvisorState>();
    ui.set_has_snapshot(has_snapshot(&snapshot_path()));

    let Some(hw) = rt.hw.clone() else {
        return;
    };
    let goals = goals_from_ui(&ui);
    let current_flags = collect_current_flags(goals.flag_apply_mode);
    let mut report = evaluate(&hw, &goals, store, &current_flags, &rt.optimizer_states);

    for rec in &mut report.recommendations {
        if rec.is_optimal {
            rec.selected = false;
        } else if let Some(&ov) = rt.selected_overrides.get(&rec.id) {
            rec.selected = ov;
        }
    }

    let power_tag = if hw.on_battery { "Battery" } else { "AC" };
    let os_short = if hw.is_win11 { "Win11" } else { "Win10" };
    ui.set_tier_label(format!("{} • {} ({})", report.tier.label(), os_short, power_tag).into());
    ui.set_cpu_ram_label(short_cpu_ram_label(&hw).into());
    ui.set_gpu_monitor_label(short_gpu_label(&hw).into());
    ui.set_pending_label(
        if report.pending_count == 0 {
            format!("All Optimal ({})", report.optimal_count)
        } else {
            format!("{} Pending ({} Optimal)", report.pending_count, report.optimal_count)
        }
        .into(),
    );
    ui.set_hw_detail_line(detail_line(&hw).into());
    ui.set_pending_count(report.pending_count as i32);
    ui.set_optimal_count(report.optimal_count as i32);

    let selected_count = report
        .recommendations
        .iter()
        .filter(|r| !r.is_optimal && r.selected && !matches!(r.action, RecommendationAction::InformationalOnly))
        .count();
    let selected_admin_count = report
        .recommendations
        .iter()
        .filter(|r| {
            !r.is_optimal
                && r.selected
                && r.needs_admin
                && !matches!(r.action, RecommendationAction::InformationalOnly)
        })
        .count();
    ui.set_selected_count(selected_count as i32);
    ui.set_selected_admin_count(selected_admin_count as i32);

    let show_opt = ui.get_show_optimal();
    let cat_filter = ui.get_category_filter().to_string();
    let rows: Vec<AdvisorRecRow> = report
        .visible_items(show_opt, &cat_filter)
        .into_iter()
        .map(|r| AdvisorRecRow {
            id: r.id.as_str().into(),
            category: r.category.label().into(),
            title: r.title.as_str().into(),
            current_value: r.current_value.as_str().into(),
            recommended_value: r.recommended_value.as_str().into(),
            reason: r.reason.as_str().into(),
            impact: r.impact.label().into(),
            needs_admin: r.needs_admin,
            is_optimal: r.is_optimal,
            selected: r.selected,
        })
        .collect();
    ui.set_recommendations(ModelRc::from(Rc::new(VecModel::from(rows))));
    ui.set_has_scanned(true);
    rt.report = Some(report);
}

fn refresh_other_pages(app: &AppWindow, store: &Settings) {
    prefs::load(app, store);
    // Refresh FlagEditor rows + count from disk so merged/reverted flags appear immediately.
    let e = app.global::<FlagEditor>();
    if e.get_target_mode() != "studio" {
        let list = read_opt_text(&fastflags::user_flags_path())
            .and_then(|s| flag_editor::parse_import(&s).ok())
            .unwrap_or_default();
        let known = crate::known_flags::snapshot();
        let mods = crate::mods::load_for_overlay();
        flag_editor::show_inspected(&e, &list, store, mods.as_ref(), known.as_ref());
        e.set_dirty(false);
    }
    flag_editor::refresh_count(app, store);
    presets::refresh_my_presets(app);
    // Sync GlobalBasicSettings FramerateCap and Optimizer UI
    let _ = crate::global_settings::save(app, store);
    let opt = app.global::<OptimizerState>();
    let cur_tab = opt.get_tab();
    opt.invoke_select_tab(cur_tab);
    let gpu_mode = store.get_str("gpuPerfMode", "Default");
    let gpu_label = match gpu_mode.as_str() {
        "High Performance" | "NVIDIA" => gpu_mode.as_str(),
        _ => "Default",
    };
    opt.set_gpu_perf_mode(gpu_label.into());
}

fn spawn_scan(weak: slint::Weak<AppWindow>, store: Arc<Settings>, rt: Arc<Mutex<AdvisorRuntime>>) {
    if let Some(a) = weak.upgrade() {
        let ui = a.global::<AdvisorState>();
        if ui.get_busy() {
            return;
        }
        ui.set_busy(true);
        ui.set_status_message("Scanning CPU, GPU (DXGI), RAM, display, power plan, and Windows settings...".into());
        ui.set_status_error(false);
    }
    std::thread::spawn(move || {
        let hw = hw_probe::probe_hardware();
        let mut opt_states = hw_probe::probe_optimizer_states(&hw);
        let player = roblox::find_player();
        if player.is_some() {
            opt_states.insert(
                GPU_HIGH_PERF_STATE_KEY.to_owned(),
                hw_probe::probe_gpu_high_perf_active(player.as_deref()),
            );
        }
        let _ = weak.upgrade_in_event_loop(move |a| {
            let mut guard = rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.hw = Some(hw);
            guard.optimizer_states = opt_states;
            recompute_and_render(&a, &store, &mut guard);
            let ui = a.global::<AdvisorState>();
            ui.set_busy(false);
            let msg = if ui.get_pending_count() == 0 {
                "Scan complete — your system matches every recommendation for this goal profile.".to_owned()
            } else {
                format!(
                    "Scan complete — found {} recommended improvement(s) across your system.",
                    ui.get_pending_count()
                )
            };
            ui.set_status_message(msg.into());
            ui.set_status_error(false);
        });
    });
}

fn spawn_apply_items(
    weak: slint::Weak<AppWindow>,
    store: Arc<Settings>,
    rt: Arc<Mutex<AdvisorRuntime>>,
    items: Vec<AdvisorRecommendation>,
    flag_mode: FlagApplyMode,
    include_admin: bool,
) {
    if items.is_empty() {
        return;
    }
    if let Some(a) = weak.upgrade() {
        let ui = a.global::<AdvisorState>();
        if ui.get_busy() {
            return;
        }
        ui.set_busy(true);
        ui.set_uac_confirm_open(false);
        ui.set_status_message(format!("Saving snapshot & applying {} fix(es)...", items.len()).into());
        ui.set_status_error(false);
    }

    std::thread::spawn(move || {
        let filtered: Vec<&AdvisorRecommendation> = items
            .iter()
            .filter(|r| include_admin || !r.needs_admin)
            .collect();
        let mut ctx = AdvisorApplyContext::live();
        ctx.allow_uac_elevation = include_admin;

        let res = apply_selected(&filtered, flag_mode, &store, &ctx);
        // Sync ClientAppSettings.json cleanly after FastFlag/Settings changes
        if res.is_ok() {
            let player = roblox::find_player();
            let app_dir = settings::app_dir();
            let active_id =
                version_profiles::ProfilesState::load(&version_profiles::state_path(&app_dir)).active_profile_id;
            let _ = roblox::apply_profile_flags(&store, &app_dir, &active_id, player.as_deref());
        }

        // Re-probe live Windows/GPU state so cards immediately reflect applied items
        let hw = hw_probe::probe_hardware();
        let mut opt_states = hw_probe::probe_optimizer_states(&hw);
        let player = roblox::find_player();
        if player.is_some() {
            opt_states.insert(
                GPU_HIGH_PERF_STATE_KEY.to_owned(),
                hw_probe::probe_gpu_high_perf_active(player.as_deref()),
            );
        }

        let _ = weak.upgrade_in_event_loop(move |a| {
            refresh_other_pages(&a, &store);
            let mut guard = rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.hw = Some(hw);
            guard.optimizer_states = opt_states;
            guard.selected_overrides.clear();
            recompute_and_render(&a, &store, &mut guard);
            let ui = a.global::<AdvisorState>();
            ui.set_busy(false);
            match res {
                Ok(summary) => {
                    ui.set_status_error(!summary.warnings.is_empty() && summary.applied_count == 0);
                    ui.set_status_message(summary.format_message().into());
                }
                Err(e) => {
                    ui.set_status_error(true);
                    ui.set_status_message(e.into());
                }
            }
        });
    });
}

/// Wires `AdvisorState` Slint global to background hardware scanning, goal updates, single-item
/// apply, `Fix All` (with UAC gate when needed), and `Undo Last Apply`.
pub fn wire(app: &AppWindow, store: &Arc<Settings>) {
    let rt = Arc::new(Mutex::new(AdvisorRuntime::default()));
    let ui = app.global::<AdvisorState>();
    ui.set_has_snapshot(has_snapshot(&snapshot_path()));

    // Scan System
    {
        let weak = app.as_weak();
        let store = store.clone();
        let rt = rt.clone();
        ui.on_scan_system(move || {
            spawn_scan(weak.clone(), store.clone(), rt.clone());
        });
    }

    // Goals changed -> re-evaluate immediately against cached HardwareProfile
    {
        let weak = app.as_weak();
        let store = store.clone();
        let rt = rt.clone();
        ui.on_goals_changed(move || {
            let Some(a) = weak.upgrade() else { return };
            let mut guard = rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.selected_overrides.clear();
            recompute_and_render(&a, &store, &mut guard);
        });
    }

    // Filter changed -> re-filter displayed rows
    {
        let weak = app.as_weak();
        let store = store.clone();
        let rt = rt.clone();
        ui.on_filter_changed(move || {
            let Some(a) = weak.upgrade() else { return };
            let mut guard = rt.lock().unwrap_or_else(|p| p.into_inner());
            recompute_and_render(&a, &store, &mut guard);
        });
    }

    // Toggle individual item checkbox
    {
        let weak = app.as_weak();
        let store = store.clone();
        let rt = rt.clone();
        ui.on_toggle_item(move |id, checked| {
            let Some(a) = weak.upgrade() else { return };
            let mut guard = rt.lock().unwrap_or_else(|p| p.into_inner());
            guard.selected_overrides.insert(id.to_string(), checked);
            recompute_and_render(&a, &store, &mut guard);
        });
    }

    // Select All / Deselect All visible pending items
    {
        let weak = app.as_weak();
        let store = store.clone();
        let rt = rt.clone();
        ui.on_select_all(move |select_on| {
            let Some(a) = weak.upgrade() else { return };
            let ui = a.global::<AdvisorState>();
            let cat = ui.get_category_filter().to_string();
            let mut guard = rt.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(rep) = guard.report.clone() {
                for r in rep.visible_items(false, &cat) {
                    guard.selected_overrides.insert(r.id.clone(), select_on);
                }
            }
            recompute_and_render(&a, &store, &mut guard);
        });
    }

    // Apply single item
    {
        let weak = app.as_weak();
        let store = store.clone();
        let rt = rt.clone();
        ui.on_apply_one(move |id| {
            let Some(a) = weak.upgrade() else { return };
            let ui = a.global::<AdvisorState>();
            if ui.get_busy() {
                return;
            }
            let flag_mode = FlagApplyMode::from_label(&ui.get_flag_apply_mode());
            let item = {
                let guard = rt.lock().unwrap_or_else(|p| p.into_inner());
                guard
                    .report
                    .as_ref()
                    .and_then(|r| r.recommendations.iter().find(|x| x.id == id.as_str()).cloned())
            };
            if let Some(rec) = item {
                spawn_apply_items(weak.clone(), store.clone(), rt.clone(), vec![rec], flag_mode, true);
            }
        });
    }

    // Fix All (checks if UAC confirmation banner should be shown first)
    {
        let weak = app.as_weak();
        let store = store.clone();
        let rt = rt.clone();
        ui.on_fix_all(move || {
            let Some(a) = weak.upgrade() else { return };
            let ui = a.global::<AdvisorState>();
            if ui.get_busy() {
                return;
            }
            let flag_mode = FlagApplyMode::from_label(&ui.get_flag_apply_mode());
            let selected: Vec<AdvisorRecommendation> = {
                let guard = rt.lock().unwrap_or_else(|p| p.into_inner());
                guard
                    .report
                    .as_ref()
                    .map(|r| {
                        r.recommendations
                            .iter()
                            .filter(|x| {
                                !x.is_optimal
                                    && x.selected
                                    && !matches!(x.action, RecommendationAction::InformationalOnly)
                            })
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default()
            };
            if selected.is_empty() {
                return;
            }
            let admin_cnt = selected.iter().filter(|r| r.needs_admin).count();
            if admin_cnt > 0 && !hw_probe::is_admin() {
                ui.set_uac_confirm_text(
                    format!(
                        "{admin_cnt} selected recommendation(s) modify Windows system settings and require Administrator approval (UAC). A full undo snapshot is saved before anything changes."
                    )
                    .into(),
                );
                ui.set_uac_confirm_open(true);
                return;
            }
            spawn_apply_items(weak.clone(), store.clone(), rt.clone(), selected, flag_mode, true);
        });
    }

    // UAC confirmation actions
    {
        let weak = app.as_weak();
        let store = store.clone();
        let rt = rt.clone();
        ui.on_confirm_uac_apply(move |include_admin| {
            let Some(a) = weak.upgrade() else { return };
            let ui = a.global::<AdvisorState>();
            ui.set_uac_confirm_open(false);
            let flag_mode = FlagApplyMode::from_label(&ui.get_flag_apply_mode());
            let selected: Vec<AdvisorRecommendation> = {
                let guard = rt.lock().unwrap_or_else(|p| p.into_inner());
                guard
                    .report
                    .as_ref()
                    .map(|r| {
                        r.recommendations
                            .iter()
                            .filter(|x| {
                                !x.is_optimal
                                    && x.selected
                                    && !matches!(x.action, RecommendationAction::InformationalOnly)
                            })
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default()
            };
            spawn_apply_items(weak.clone(), store.clone(), rt.clone(), selected, flag_mode, include_admin);
        });
    }

    {
        let weak = app.as_weak();
        ui.on_cancel_uac_confirm(move || {
            if let Some(a) = weak.upgrade() {
                a.global::<AdvisorState>().set_uac_confirm_open(false);
            }
        });
    }

    // Undo Last Apply
    {
        let weak = app.as_weak();
        let store = store.clone();
        let rt = rt.clone();
        ui.on_undo_last_apply(move || {
            let Some(a) = weak.upgrade() else { return };
            let ui = a.global::<AdvisorState>();
            if ui.get_busy() || !ui.get_has_snapshot() {
                return;
            }
            ui.set_busy(true);
            ui.set_status_message("Restoring settings, FastFlags, GPU profile, and Optimizer tweaks from snapshot...".into());
            ui.set_status_error(false);

            let w = weak.clone();
            let s = store.clone();
            let rt_bg = rt.clone();
            std::thread::spawn(move || {
                let ctx = AdvisorApplyContext::live();
                let res = undo_last_snapshot(&s, &ctx);
                if res.is_ok() {
                    let player = roblox::find_player();
                    let app_dir = settings::app_dir();
                    let active_id =
                        version_profiles::ProfilesState::load(&version_profiles::state_path(&app_dir)).active_profile_id;
                    let _ = roblox::apply_profile_flags(&s, &app_dir, &active_id, player.as_deref());
                }

                let hw = hw_probe::probe_hardware();
                let mut opt_states = hw_probe::probe_optimizer_states(&hw);
                let player = roblox::find_player();
                if player.is_some() {
                    opt_states.insert(
                        GPU_HIGH_PERF_STATE_KEY.to_owned(),
                        hw_probe::probe_gpu_high_perf_active(player.as_deref()),
                    );
                }

                let _ = w.upgrade_in_event_loop(move |a| {
                    refresh_other_pages(&a, &s);
                    let mut guard = rt_bg.lock().unwrap_or_else(|p| p.into_inner());
                    guard.hw = Some(hw);
                    guard.optimizer_states = opt_states;
                    guard.selected_overrides.clear();
                    recompute_and_render(&a, &s, &mut guard);
                    let ui = a.global::<AdvisorState>();
                    ui.set_busy(false);
                    match res {
                        Ok(n) => {
                            ui.set_status_error(false);
                            ui.set_status_message(format!("Undid last System Advisor apply ({n} change(s) restored).").into());
                        }
                        Err(e) => {
                            ui.set_status_error(true);
                            ui.set_status_message(e.into());
                        }
                    }
                });
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::optimizer::{TaskState, UsbDeviceSnapshot};
    use crate::win::elevation::{self, RegKind, RegSnapshotValue, RegWriteValue};
    use crate::win::hw_probe::GpuInfo;

    fn low_ram_win10_laptop() -> HardwareProfile {
        HardwareProfile {
            cpu_name: "Intel(R) Core(TM) i5-8250U CPU @ 1.60GHz".into(),
            physical_cores: 4,
            logical_cpus: 8,
            ram_total_mb: 8_192,
            ram_avail_mb: 2_200,
            gpus: vec![GpuInfo {
                name: "Intel(R) UHD Graphics 620".into(),
                vendor: GpuVendor::Intel,
                vendor_id: 0x8086,
                vram_mb: 128,
                is_integrated: true,
                is_software: false,
            }],
            has_discrete_gpu: false,
            is_hybrid_gpu: false,
            primary_hz: 60,
            primary_res: (1920, 1080),
            dpi_percent: 125,
            on_battery: true,
            has_battery: true,
            win_major: 10,
            win_build: 19045,
            is_win11: false,
            hags_enabled: false,
            game_mode_enabled: false,
            power_plan_guid: "381b4222-f694-41f0-9685-ff5bb260df2e".into(),
            power_plan_name: "Balanced".into(),
            free_disk_mb: 32_000,
        }
    }

    fn high_end_win11_desktop() -> HardwareProfile {
        HardwareProfile {
            cpu_name: "AMD Ryzen 7 7800X3D 8-Core Processor".into(),
            physical_cores: 8,
            logical_cpus: 16,
            ram_total_mb: 32_768,
            ram_avail_mb: 24_000,
            gpus: vec![GpuInfo {
                name: "NVIDIA GeForce RTX 4080".into(),
                vendor: GpuVendor::Nvidia,
                vendor_id: 0x10DE,
                vram_mb: 16_384,
                is_integrated: false,
                is_software: false,
            }],
            has_discrete_gpu: true,
            is_hybrid_gpu: false,
            primary_hz: 240,
            primary_res: (2560, 1440),
            dpi_percent: 100,
            on_battery: false,
            has_battery: false,
            win_major: 10,
            win_build: 26100,
            is_win11: true,
            hags_enabled: false,
            game_mode_enabled: false,
            power_plan_guid: "381b4222-f694-41f0-9685-ff5bb260df2e".into(),
            power_plan_name: "Balanced".into(),
            free_disk_mb: 800_000,
        }
    }

    #[derive(Default)]
    struct MockAdvisorBackends {
        reg: Mutex<BTreeMap<(String, String), RegSnapshotValue>>,
        services: Mutex<BTreeMap<String, Option<u32>>>,
        tasks: Mutex<BTreeMap<String, TaskState>>,
        power_plan: Mutex<String>,
        gpu_prefs: Mutex<BTreeMap<(String, String), RegSnapshotValue>>,
    }

    impl MockAdvisorBackends {
        fn new() -> Self {
            Self {
                power_plan: Mutex::new("381b4222-f694-41f0-9685-ff5bb260df2e".into()),
                ..Default::default()
            }
        }
    }

    impl OptimizerBackend for MockAdvisorBackends {
        fn read_reg(&self, path: &str, name: &str) -> Result<RegSnapshotValue, String> {
            elevation::parse_reg_path(path)?;
            Ok(self
                .reg
                .lock()
                .unwrap()
                .get(&(path.to_ascii_lowercase(), name.to_ascii_lowercase()))
                .cloned()
                .unwrap_or_else(|| RegSnapshotValue::missing(path, name)))
        }

        fn write_reg(&self, path: &str, name: &str, val: &RegWriteValue) -> Result<(), String> {
            elevation::parse_reg_path(path)?;
            let mut snap = RegSnapshotValue {
                path: path.into(),
                name: name.into(),
                existed: true,
                kind: Some(val.kind()),
                dword: None,
                text: None,
                bytes: None,
            };
            match val {
                RegWriteValue::Dword(d) => snap.dword = Some(*d),
                RegWriteValue::Sz(s) | RegWriteValue::ExpandSz(s) => snap.text = Some(s.clone()),
                RegWriteValue::Binary(b) | RegWriteValue::MultiSz(b) => snap.bytes = Some(b.clone()),
                RegWriteValue::Qword(q) => snap.bytes = Some(q.to_le_bytes().to_vec()),
            }
            self.reg
                .lock()
                .unwrap()
                .insert((path.to_ascii_lowercase(), name.to_ascii_lowercase()), snap);
            Ok(())
        }

        fn restore_reg(&self, snap: &RegSnapshotValue) -> Result<(), String> {
            if !snap.existed {
                self.reg
                    .lock()
                    .unwrap()
                    .remove(&(snap.path.to_ascii_lowercase(), snap.name.to_ascii_lowercase()));
                Ok(())
            } else {
                self.write_reg(&snap.path, &snap.name, &snap.to_write_value()?)
            }
        }

        fn read_service_start(&self, service: &str) -> Result<Option<u32>, String> {
            Ok(self.services.lock().unwrap().get(service).copied().unwrap_or(Some(2)))
        }

        fn set_service_start(&self, service: &str, start_mode: &str) -> Result<(), String> {
            let v = match start_mode {
                "auto" => 2,
                "demand" => 3,
                "disabled" => 4,
                _ => 3,
            };
            self.services.lock().unwrap().insert(service.to_owned(), Some(v));
            Ok(())
        }

        fn query_task(&self, task_path: &str) -> Result<TaskState, String> {
            Ok(self
                .tasks
                .lock()
                .unwrap()
                .get(task_path)
                .copied()
                .unwrap_or(TaskState::Enabled))
        }

        fn set_task_enabled(&self, task_path: &str, enabled: bool) -> Result<(), String> {
            self.tasks.lock().unwrap().insert(
                task_path.to_owned(),
                if enabled { TaskState::Enabled } else { TaskState::Disabled },
            );
            Ok(())
        }

        fn create_restore_point(&self) -> Result<(), String> {
            Ok(())
        }

        fn get_active_power_plan(&self) -> Result<String, String> {
            Ok(self.power_plan.lock().unwrap().clone())
        }

        fn activate_performance_plan(&self) -> Result<Option<String>, String> {
            let new_guid = "e9a42b02-d5df-448d-aa00-03f14749eb61".to_owned();
            *self.power_plan.lock().unwrap() = new_guid.clone();
            Ok(Some(new_guid))
        }

        fn restore_power_plan(&self, prev_plan: &str, _new_plan: Option<&str>) -> Result<(), String> {
            *self.power_plan.lock().unwrap() = prev_plan.to_owned();
            Ok(())
        }

        fn snapshot_usb_power(&self) -> Result<Vec<UsbDeviceSnapshot>, String> {
            Ok(Vec::new())
        }

        fn disable_usb_power(&self) -> Result<(), String> {
            Ok(())
        }

        fn restore_usb_power(&self, _devices: &[UsbDeviceSnapshot]) -> Result<(), String> {
            Ok(())
        }

        fn set_hibernate(&self, _enabled: bool) -> Result<(), String> {
            Ok(())
        }

        fn default_adapter_guid(&self) -> Result<String, String> {
            Ok("{11111111-2222-3333-4444-555555555555}".into())
        }

        fn set_qos_policy(&self, _on: bool) -> Result<(), String> {
            Ok(())
        }
    }

    impl GpuRegBackend for MockAdvisorBackends {
        fn read_value(&self, path: &str, name: &str) -> Result<RegSnapshotValue, String> {
            elevation::parse_reg_path(path)?;
            Ok(self
                .gpu_prefs
                .lock()
                .unwrap()
                .get(&(path.to_ascii_lowercase(), name.to_ascii_lowercase()))
                .cloned()
                .unwrap_or_else(|| RegSnapshotValue::missing(path, name)))
        }

        fn write_and_verify(&self, path: &str, name: &str, val: &RegWriteValue) -> Result<(), String> {
            elevation::parse_reg_path(path)?;
            let text = match val {
                RegWriteValue::Sz(s) => Some(s.clone()),
                _ => None,
            };
            self.gpu_prefs.lock().unwrap().insert(
                (path.to_ascii_lowercase(), name.to_ascii_lowercase()),
                RegSnapshotValue {
                    path: path.into(),
                    name: name.into(),
                    existed: true,
                    kind: Some(RegKind::Sz),
                    dword: None,
                    text,
                    bytes: None,
                },
            );
            Ok(())
        }

        fn restore_value(&self, snap: &RegSnapshotValue) -> Result<(), String> {
            if !snap.existed {
                self.delete_value(&snap.path, &snap.name)
            } else {
                self.write_and_verify(&snap.path, &snap.name, &snap.to_write_value()?)
            }
        }

        fn delete_value(&self, path: &str, name: &str) -> Result<(), String> {
            elevation::parse_reg_path(path)?;
            self.gpu_prefs
                .lock()
                .unwrap()
                .remove(&(path.to_ascii_lowercase(), name.to_ascii_lowercase()));
            Ok(())
        }

        fn enum_subkeys(&self, _path: &str) -> Result<Vec<String>, String> {
            Ok(Vec::new())
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("muttstrap-advisor-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn low_ram_win10_laptop_vs_high_end_win11_desktop_produce_distinct_recommendations() {
        let dir = temp_dir("distinct");
        let store = Settings::open(dir.join("settings.json"));
        let empty_flags: Vec<(String, String)> = Vec::new();
        let empty_opt: BTreeMap<String, bool> = BTreeMap::new();

        // 1. Low-RAM Win10 Intel iGPU 60Hz laptop on battery
        let laptop_hw = low_ram_win10_laptop();
        let laptop_goals = AdvisorGoals {
            priority: PriorityMode::BatteryLaptop,
            disable_telemetry: true,
            low_input_lag: false,
            low_ram_mode: true,
            network_ping: false,
            keep_visual_clarity: false,
            fps_target: FpsTarget::AutoMatchHz,
            flag_apply_mode: FlagApplyMode::MergeCurrentFlags,
        };
        let laptop_rep = evaluate(&laptop_hw, &laptop_goals, &store, &empty_flags, &empty_opt);
        assert_eq!(laptop_rep.tier, HardwareTier::Low);

        fn find<'a>(rep: &'a AdvisorReport, id: &str) -> Option<&'a AdvisorRecommendation> {
            rep.recommendations.iter().find(|r| r.id == id)
        }

        assert_eq!(find(&laptop_rep, "app.fps_limit").unwrap().recommended_value, "60 FPS");
        assert_eq!(find(&laptop_rep, "app.bg_fps_limiter").unwrap().recommended_value, "On");
        assert_eq!(find(&laptop_rep, "app.msaa").unwrap().recommended_value, "Off");
        assert_eq!(find(&laptop_rep, "app.lighting").unwrap().recommended_value, "Voxel");
        assert_eq!(find(&laptop_rep, "app.ffs_memory_probing").unwrap().recommended_value, "On");
        assert_eq!(find(&laptop_rep, "app.ffs_avoid_sleep").unwrap().recommended_value, "Off");
        assert_eq!(find(&laptop_rep, "app.cpu_threads").unwrap().recommended_value, "Automatic");
        assert_eq!(find(&laptop_rep, "ff.texture_quality").unwrap().recommended_value, "Low (0)");
        assert!(find(&laptop_rep, "ff.low_ram_cache").is_some());
        assert!(find(&laptop_rep, "win.DisableVisualEffects").is_some());
        assert!(
            find(&laptop_rep, "win.PerformancePowerPlan").is_none(),
            "Must NOT push High Performance power plan on battery laptop"
        );
        assert!(
            find(&laptop_rep, "win.HardwareAcceleratedGpuScheduling").is_none(),
            "Must NOT push HAGS on Intel UHD iGPU"
        );
        assert_eq!(find(&laptop_rep, "gpu.high_perf_pref").unwrap().recommended_value, "Default");

        // 2. High-end Win11 32GB RTX 4080 240Hz desktop on AC
        let desktop_hw = high_end_win11_desktop();
        let desktop_goals = AdvisorGoals {
            priority: PriorityMode::MaxFps,
            disable_telemetry: true,
            low_input_lag: true,
            low_ram_mode: false,
            network_ping: true,
            keep_visual_clarity: false,
            fps_target: FpsTarget::AutoMatchHz,
            flag_apply_mode: FlagApplyMode::MergeCurrentFlags,
        };
        let desktop_rep = evaluate(&desktop_hw, &desktop_goals, &store, &empty_flags, &empty_opt);
        assert_eq!(desktop_rep.tier, HardwareTier::Enthusiast);

        assert_eq!(find(&desktop_rep, "app.fps_limit").unwrap().recommended_value, "240 FPS");
        assert_eq!(find(&desktop_rep, "app.bg_fps_limiter").unwrap().recommended_value, "Off");
        assert_eq!(find(&desktop_rep, "app.ffs_memory_probing").unwrap().recommended_value, "Off");
        assert_eq!(find(&desktop_rep, "app.ffs_avoid_sleep").unwrap().recommended_value, "On");
        assert_eq!(find(&desktop_rep, "app.cpu_threads").unwrap().recommended_value, "12 Cores");
        assert!(find(&desktop_rep, "ff.low_ram_cache").is_none());
        assert!(find(&desktop_rep, "win.DisableVisualEffects").is_none());
        assert!(find(&desktop_rep, "win.PerformancePowerPlan").is_some());
        assert!(find(&desktop_rep, "win.HardwareAcceleratedGpuScheduling").is_some());
        assert!(find(&desktop_rep, "win.PingTcp").is_some());
        assert_eq!(find(&desktop_rep, "gpu.high_perf_pref").unwrap().recommended_value, "NVIDIA");

        // Ensure zero SenderRate flags or Defender/Firewall/Update tweaks ever appear
        for rep in [&laptop_rep, &desktop_rep] {
            for r in &rep.recommendations {
                assert!(!r.id.to_ascii_lowercase().contains("defender"));
                assert!(!r.id.to_ascii_lowercase().contains("firewall"));
                assert!(!r.id.to_ascii_lowercase().contains("update"));
                if let RecommendationAction::SetFastFlags { pairs, .. } = &r.action {
                    for (k, _) in pairs {
                        assert!(!presets::is_stripped_flag(k), "disallowed flag emitted: {k}");
                    }
                }
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_selected_produces_zero_false_positives_and_undo_restores_exact_baseline() {
        let dir = temp_dir("roundtrip");
        let settings_path = dir.join("settings.json");
        let snapshot_path = dir.join(SNAPSHOT_FILE_NAME);
        let fastflags_path = dir.join("fastflags.json");
        let user_presets_path = dir.join("user-presets.json");
        let opt_state_path = dir.join("optimizer-state.json");
        let fake_roblox = dir.join("RobloxPlayerBeta.exe");

        // Seed pre-existing user state with a conflicting OpenGL flag & custom flag
        let orig_flags = r#"{"FFlagDebugGraphicsPreferOpenGL": "True", "FFlagUserCustomKeep": "True"}"#;
        fs::write(&fastflags_path, orig_flags).unwrap();

        let store = Settings::open(settings_path.clone());
        store.set("gpuPerfMode", Value::String("Default".into()));
        assert!(store.save());

        let mock = MockAdvisorBackends::new();
        let ctx = AdvisorApplyContext {
            app_dir: dir.clone(),
            settings_path: settings_path.clone(),
            snapshot_path: snapshot_path.clone(),
            fastflags_path: fastflags_path.clone(),
            user_presets_path: user_presets_path.clone(),
            optimizer_state_path: opt_state_path.clone(),
            roblox_exe: Some(fake_roblox.clone()),
            optimizer_backend: Some(&mock),
            gpu_backend: &mock,
            allow_uac_elevation: false,
            export_nvidia_nip: false,
        };

        let hw = high_end_win11_desktop();
        let goals = AdvisorGoals {
            priority: PriorityMode::MaxFps,
            disable_telemetry: true,
            low_input_lag: true,
            low_ram_mode: false,
            network_ping: true,
            keep_visual_clarity: false,
            fps_target: FpsTarget::AutoMatchHz,
            flag_apply_mode: FlagApplyMode::MergeCurrentFlags,
        };

        let cur_flags = flag_editor::parse_import(orig_flags).unwrap();
        let mut opt_states = BTreeMap::new();
        opt_states.insert(GPU_HIGH_PERF_STATE_KEY.into(), false);

        let initial = evaluate(&hw, &goals, &store, &cur_flags, &opt_states);
        assert!(initial.pending_count >= 10, "expected pending fixes on unoptimized desktop, got {}", initial.pending_count);
        assert!(
            initial.visible_items(false, "All").iter().all(|r| !r.is_optimal),
            "default filter must show ONLY Current != Recommended"
        );
        assert_eq!(initial.visible_items(true, "All").len(), initial.recommendations.len());

        // Apply every pending recommendation
        let pending_refs: Vec<&AdvisorRecommendation> = initial.recommendations.iter().filter(|r| !r.is_optimal).collect();
        let summary = apply_selected(&pending_refs, goals.flag_apply_mode, &store, &ctx).unwrap();
        assert!(summary.snapshot_saved);
        assert!(snapshot_path.is_file(), "advisor-snapshot.json must exist after Fix All");
        assert!(summary.applied_count >= 10);
        assert!(summary.warnings.is_empty(), "unexpected warnings: {:?}", summary.warnings);

        // Verify mutations took effect
        assert_eq!(settings::fps_limit_chosen(&store), Some(240));
        assert_eq!(store.get_str("gpuPerfMode", ""), "NVIDIA");
        let after_flags = flag_editor::parse_import(&fs::read_to_string(&fastflags_path).unwrap()).unwrap();
        assert_eq!(find_flag_ci(&after_flags, "FFlagDebugGraphicsPreferD3D11"), Some("True"));
        assert!(find_flag_ci(&after_flags, "FFlagDebugGraphicsPreferOpenGL").is_none());
        assert_eq!(find_flag_ci(&after_flags, "FFlagUserCustomKeep"), Some("True"));
        assert_eq!(
            mock.read_value(gpu::USER_GPU_PREFS_KEY, &fake_roblox.to_string_lossy()).unwrap().text.as_deref(),
            Some(gpu::GPU_PREF_HIGH_PERF)
        );
        assert_eq!(*mock.power_plan.lock().unwrap(), "e9a42b02-d5df-448d-aa00-03f14749eb61");

        // Re-evaluate against updated live state -> ZERO false positives!
        let mut hw_after = hw.clone();
        hw_after.hags_enabled = true;
        hw_after.game_mode_enabled = true;
        hw_after.power_plan_guid = "e9a42b02-d5df-448d-aa00-03f14749eb61".into();
        hw_after.power_plan_name = "Ultimate Performance".into();
        let opt_state_file = optimizer::load_state(&opt_state_path).unwrap();
        let mut opt_after: BTreeMap<String, bool> = opt_state_file
            .features
            .keys()
            .map(|k| (k.clone(), true))
            .collect();
        opt_after.insert(GPU_HIGH_PERF_STATE_KEY.into(), true);

        let recheck = evaluate(&hw_after, &goals, &store, &after_flags, &opt_after);
        assert_eq!(
            recheck.pending_count,
            0,
            "expected zero false positives after Fix All, still pending: {:?}",
            recheck
                .recommendations
                .iter()
                .filter(|r| !r.is_optimal)
                .map(|r| (&r.id, &r.current_value, &r.recommended_value))
                .collect::<Vec<_>>()
        );
        assert!(recheck.visible_items(false, "All").is_empty());

        // Full Undo Last Apply -> exact baseline restored!
        let undone = undo_last_snapshot(&store, &ctx).unwrap();
        assert!(undone >= 10);
        assert!(!snapshot_path.exists(), "snapshot file must be cleaned up after successful undo");
        assert_eq!(settings::fps_limit_chosen(&store), None);
        assert_eq!(store.get_str("gpuPerfMode", ""), "Default");
        assert_eq!(fs::read_to_string(&fastflags_path).unwrap(), orig_flags);
        assert!(
            !mock.read_value(gpu::USER_GPU_PREFS_KEY, &fake_roblox.to_string_lossy()).unwrap().existed,
            "GPU preference registry entry must be removed on undo"
        );
        assert_eq!(
            *mock.power_plan.lock().unwrap(),
            "381b4222-f694-41f0-9685-ff5bb260df2e",
            "Power plan must revert to Balanced on undo"
        );
        assert!(
            optimizer::load_state(&opt_state_path).unwrap().features.is_empty(),
            "All newly applied optimizer tweaks must be reverted cleanly"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_execute_preset_mode_creates_and_undoes_advisor_preset() {
        let dir = temp_dir("preset-mode");
        let settings_path = dir.join("settings.json");
        let snapshot_path = dir.join(SNAPSHOT_FILE_NAME);
        let fastflags_path = dir.join("fastflags.json");
        let user_presets_path = dir.join("user-presets.json");
        let opt_state_path = dir.join("optimizer-state.json");

        let store = Settings::open(settings_path.clone());
        let mock = MockAdvisorBackends::new();
        let ctx = AdvisorApplyContext {
            app_dir: dir.clone(),
            settings_path,
            snapshot_path: snapshot_path.clone(),
            fastflags_path: fastflags_path.clone(),
            user_presets_path: user_presets_path.clone(),
            optimizer_state_path: opt_state_path,
            roblox_exe: None,
            optimizer_backend: Some(&mock),
            gpu_backend: &mock,
            allow_uac_elevation: false,
            export_nvidia_nip: false,
        };

        let hw = low_ram_win10_laptop();
        let goals = AdvisorGoals {
            flag_apply_mode: FlagApplyMode::AutoExecutePreset,
            ..Default::default()
        };
        let rep = evaluate(&hw, &goals, &store, &[], &BTreeMap::new());
        let ff_only: Vec<&AdvisorRecommendation> = rep
            .recommendations
            .iter()
            .filter(|r| r.category == RecommendationCategory::FastFlags && !r.is_optimal)
            .collect();
        assert!(!ff_only.is_empty());

        apply_selected(&ff_only, FlagApplyMode::AutoExecutePreset, &store, &ctx).unwrap();
        assert!(!fastflags_path.exists(), "Auto-execute preset mode must not touch fastflags.json");
        let saved_presets = presets::load_user_presets(&user_presets_path);
        let adv = saved_presets
            .iter()
            .find(|p| p.id == ADVISOR_PRESET_ID)
            .expect("Advisor Recommended preset must be created");
        assert!(adv.auto_run);
        assert_eq!(adv.scope, crate::auto_presets::SCOPE_GLOBAL);
        assert!(!adv.flags.is_empty());

        // Undo removes newly created user-presets.json cleanly
        undo_last_snapshot(&store, &ctx).unwrap();
        assert!(!user_presets_path.exists());
        assert!(!snapshot_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hybrid_gpu_laptop_recommends_discrete_gpu_override() {
        let dir = temp_dir("hybrid");
        let store = Settings::open(dir.join("settings.json"));
        let hw = HardwareProfile {
            cpu_name: "Intel(R) Core(TM) i7-13700H".into(),
            physical_cores: 14,
            logical_cpus: 20,
            ram_total_mb: 16_384,
            ram_avail_mb: 10_000,
            gpus: vec![
                GpuInfo {
                    name: "NVIDIA GeForce RTX 4060 Laptop GPU".into(),
                    vendor: GpuVendor::Nvidia,
                    vendor_id: 0x10DE,
                    vram_mb: 8_192,
                    is_integrated: false,
                    is_software: false,
                },
                GpuInfo {
                    name: "Intel(R) Iris(R) Xe Graphics".into(),
                    vendor: GpuVendor::Intel,
                    vendor_id: 0x8086,
                    vram_mb: 128,
                    is_integrated: true,
                    is_software: false,
                },
            ],
            has_discrete_gpu: true,
            is_hybrid_gpu: true,
            primary_hz: 165,
            primary_res: (1920, 1080),
            dpi_percent: 125,
            on_battery: false,
            has_battery: true,
            win_major: 10,
            win_build: 22631,
            is_win11: true,
            hags_enabled: true,
            game_mode_enabled: true,
            power_plan_guid: "381b4222-f694-41f0-9685-ff5bb260df2e".into(),
            power_plan_name: "Balanced".into(),
            free_disk_mb: 250_000,
        };
        let goals = AdvisorGoals::default();
        let rep = evaluate(&hw, &goals, &store, &[], &BTreeMap::new());
        let gpu_rec = rep.recommendations.iter().find(|r| r.id == "gpu.high_perf_pref").unwrap();
        assert_eq!(gpu_rec.recommended_value, "NVIDIA");
        assert_eq!(gpu_rec.impact, RecommendationImpact::High);
        assert!(gpu_rec.reason.contains("Dual-GPU laptop detected"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn advisor_ui_wiring_filters_goals_and_toggles_cleanly() {
        use slint::Model;
        i_slint_backend_testing::init_no_event_loop();
        let dir = temp_dir("ui-wire");
        let store = Arc::new(Settings::open(dir.join("settings.json")));
        let app = AppWindow::new().unwrap();
        wire(&app, &store);

        let mut rt = AdvisorRuntime {
            hw: Some(high_end_win11_desktop()),
            optimizer_states: BTreeMap::new(),
            report: None,
            selected_overrides: BTreeMap::new(),
        };
        recompute_and_render(&app, &store, &mut rt);

        let ui = app.global::<AdvisorState>();
        assert!(ui.get_has_scanned());
        assert!(ui.get_tier_label().contains("Enthusiast"));
        assert!(ui.get_gpu_monitor_label().contains("240 Hz"));
        let all_pending = ui.get_recommendations().row_count();
        assert!(all_pending > 0);
        assert_eq!(ui.get_pending_count() as usize, all_pending);

        // Filtering by category narrows displayed rows cleanly
        ui.set_category_filter("GPU".into());
        recompute_and_render(&app, &store, &mut rt);
        assert_eq!(ui.get_recommendations().row_count(), 1);
        assert_eq!(ui.get_recommendations().row_data(0).unwrap().category, "GPU");

        // Showing optimal rows reveals full recommendation list
        ui.set_category_filter("All".into());
        ui.set_show_optimal(true);
        recompute_and_render(&app, &store, &mut rt);
        assert_eq!(
            ui.get_recommendations().row_count(),
            (ui.get_pending_count() + ui.get_optimal_count()) as usize
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
