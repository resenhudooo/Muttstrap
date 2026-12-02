//! FastFlags — ported from Masterstrap (MIT, see THIRD_PARTY_NOTICES.md).
//! The user's list lives in `%APPDATA%\Muttstrap\fastflags.json`; page presets are an overlay that wins
//! over it; Roblox's ClientAppSettings.json is *replaced* (not merged) and every value is a string.
use crate::settings::{self, Settings};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

/// uppercase name -> (name as written, value). Sorted case-insensitively, last write wins.
pub type Flags = BTreeMap<String, (String, String)>;

/// Settings object holding the FastFlag Settings page state (keys are Masterstrap's control names).
pub const FFS: &str = "fastFlagSettings";
const RS: &str = "renderingSettings";

/// FPS goes through GlobalBasicSettings FramerateCap, never ClientAppSettings.
const FPS_FLAGS: [&str; 6] = [
    "TaskSchedulerTargetFps",
    "DFIntTaskSchedulerTargetFps",
    "TaskSchedulerLimitTargetFpsTo2402",
    "FFlagTaskSchedulerLimitTargetFpsTo2402",
    "FFlagGameBasicSettingsFramerateCap",
    "FFlagGameBasicSettingsFramerateCap5",
];

pub const CPU_TAGS: [&str; 12] = ["Automatic", "1", "2", "3", "4", "6", "8", "10", "12", "16", "32", "64"];
pub const ASYNC_TAGS: [&str; 9] = ["Automatic", "1", "2", "3", "4", "6", "8", "12", "16"];
pub const DYNRES_TAGS: [&str; 8] = ["Default", "240p", "360p", "480p", "720p", "1080p", "2K", "4K"];
const DYNRES_KILOPIXELS: [u32; 8] = [0, 30, 77, 230, 410, 922, 2074, 3686];
pub const NO_TEXTURE_MODES: [&str; 4] = ["Default", "FFlags Only", "NVIDIA", "AMD"];

pub const DEFAULT_DISCONNECT: &str = "Disconnected by Muttstrap";

const T: &str = "True";
const F: &str = "False";

/// FastFlag Settings toggles: (state key, default, flags written when ON). Order = Masterstrap's.
type Toggle = (&'static str, bool, &'static [(&'static str, &'static str)]);

const TOGGLES: &[Toggle] = &[
    ("FFSHyperThreadingToggle", false, &[("FFlagDebugCheckRenderThreading", T), ("FFlagRenderDebugCheckThreading2", T)]),
    ("FFSAvoidSleepToggle", false, &[("DFFlagTaskSchedulerAvoidSleep", T)]),
    ("FFSOptimizeCFrameToggle", false, &[("FFlagOptimizeCFrameUpdates4", T), ("FFlagOptimizeCFrameUpdatesIC4", T)]),
    ("FFSMemoryProbingToggle", false, &[
        ("DFFlagPerformanceControlEnableMemoryProbing3", T),
        ("DFIntMemoryUtilityCurveBaseHundrethsPercent", "0"),
        ("DFIntMemoryUtilityCurveFinalDeltaHundredths", "1"),
        ("DFIntMemoryUtilityCurveInitialDeltaHundredths", "1"),
        ("DFIntMemoryUtilityCurveNumSegments", "3"),
        ("DFIntMemoryUtilityCurvePenaltyBuffer", "2000000000"),
        ("DFIntMemoryUtilityCurveSlopeMultiplierHundreths", "1"),
        ("DFIntMemoryUtilityCurveTotalMemoryReserve", "102400"),
    ]),
    ("FFSFasterSpeedPhysicsToggle", false, &[
        ("FFlagDebugSimForceAdaptiveTimeStepping", T),
        ("FFlagDebugSimAdaptiveEnable60HzHumanoids", T),
        ("DFIntTimestepArbiterBoundingBoxIntersectionThresholdThou1", "900"),
        ("DFIntTimestepArbiterBoundingBoxIntersectionThresholdThou2", "900"),
        ("DFIntSimTimestepMultiplierDebounceCount", "-1"),
    ]),
    ("FFSEnableGraySkyToggle", false, &[("FFlagDebugSkyGray", T)]),
    ("FFSFixDisplayScalingToggle", false, &[("DFFlagDisableDPIScale", T)]),
    ("FFSMinimalRenderingToggle", false, &[("FFlagDebugRenderingSetDeterministic", T)]),
    ("FFSLowPolyMeshesToggle", false, &[
        ("DFIntCSGLevelOfDetailSwitchingDistance", "0"),
        ("DFIntCSGLevelOfDetailSwitchingDistanceL12", "0"),
        ("DFIntCSGLevelOfDetailSwitchingDistanceL23", "0"),
        ("DFIntCSGLevelOfDetailSwitchingDistanceL34", "0"),
    ]),
    ("FFSLessLagToggle", false, &[
        ("DFIntBandwidthManagerApplicationDefaultBps", "796850000"),
        ("DFIntBandwidthManagerDataSenderMaxWorkCatchupMs", "5"),
        ("DFIntBandwidthManagerFeedbackInfluxHundredthsPercentage", "100"),
    ]),
    ("FFSNoPayloadLimitToggle", false, &[
        ("DFIntRccMaxPayloadSnd", "2147483647"),
        ("DFIntCliMaxPayloadRcv", "2147483647"),
        ("DFIntCliMaxPayloadSnd", "2147483647"),
        ("DFIntRccMaxPayloadRcv", "2147483647"),
        ("DFIntCliTcMaxPayloadRcv", "2147483647"),
        ("DFIntRccTcMaxPayloadRcv", "2147483647"),
        ("DFIntCliTcMaxPayloadSnd", "2147483647"),
        ("DFIntRccTcMaxPayloadSnd", "2147483647"),
        ("DFIntMaxDataPayloadSize", "2147483647"),
        ("DFIntMaxUREPayloadSingleLimit", "2147483647"),
        ("DFIntTotalRepPayloadLimit", "2147483647"),
    ]),
    ("FFSLargeReplicatorToggle", false, &[
        ("FFlagLargeReplicatorEnabled7", T),
        ("FFlagLargeReplicatorWrite5", T),
        ("FFlagLargeReplicatorRead5", T),
        ("FFlagLargeReplicatorSerializeRead3", T),
        ("FFlagLargeReplicatorSerializeWrite3", T),
    ]),
    ("FFSBetterPacketToggle", false, &[
        ("DFIntNetworkStopProducingPacketsToProcessThresholdMs", "0"),
        ("DFIntMaxWaitTimeBeforeForcePacketProcessMS", "0"),
        ("DFIntClientPacketMaxDelayMs", "1"),
        ("DFIntClientPacketMinMicroseconds", "1"),
        ("DFIntClientPacketExcessMicroseconds", "1"),
        ("DFIntClientPacketMaxFrameMicroseconds", "1"),
        ("DFIntMaxProcessPacketsJobScaling", "10000"),
        ("DFIntMaxProcessPacketsStepsAccumulated", "0"),
        ("DFIntMaxProcessPacketsStepsPerCyclic", "5000"),
    ]),
    ("FFSDisableTelemetryToggle", false, &[
        ("DFStringTelemetryV2Url", "0.0.0.0"),
        ("FLogRobloxTelemetry", "0"),
        ("FFlagEnableTelemetryProtocol", F),
        ("DFFlagGraphicsQualityUsageTelemetry", F),
        ("DFFlagGpuVsCpuBoundTelemetry", F),
        ("DFFlagSendRenderFidelityTelemetry", F),
        ("DFFlagReportRenderDistanceTelemetry", F),
        ("DFFlagCollectAudioPluginTelemetry", F),
        ("DFFlagEnableFmodErrorsTelemetry", F),
        ("DFFlagRccLoadSoundLengthTelemetryEnabled", F),
        ("DFFlagReportAssetRequestV1Telemetry", F),
        ("DFFlagRobloxTelemetryAddDeviceRAMPointsV2", F),
        ("DFFlagEnableTelemetryV2FRMStats", F),
        ("DFFlagEnableSkipUpdatingGlobalTelemetryInfo2", F),
        ("DFFlagEmitSafetyTelemetryInCallbackEnable", F),
        ("DFFlagRobloxTelemetryV2PointEncoding", F),
        ("DFFlagDSTelemetryV2ReplaceSeparator", F),
        ("FFlagEnableTelemetryService1", F),
        ("FFlagPropertiesEnableTelemetry", F),
        ("FFlagOpenTelemetryEnabled", F),
    ]),
    ("FFSDisableAdsToggle", false, &[
        ("FFlagAdServiceEnabled", F),
        ("FFlagEnableSponsoredAdsGameCarouselTooltip3", F),
        ("FFlagLuaAppSponsoredGridTiles", F),
        ("FFlagEnableSponsoredAdsPerTileTooltipExperienceFooter", F),
        ("FFlagEnableSponsoredAdsSeeAllGamesListTooltip", F),
        ("FFlagEnableSponsoredTooltipForAvatarCatalog2", F),
    ]),
    ("FFSBlockTencentToggle", false, &[
        ("FStringTencentAuthPath", "/tencent/"),
        ("DFFlagPolicyServiceReportIsNotSubjectToChinaPolicies", T),
    ]),
    ("FFSNoGuiBlurToggle", false, &[("FIntRobloxGuiBlurIntensity", "0")]),
    ("FFSUnlimitedZoomToggle", false, &[("FIntCameraMaxZoomDistance", "2147483647")]),
];

/// Default for an FFS toggle (Faster Speed is on until the user turns it off, as in Masterstrap).
pub fn toggle_default(key: &str) -> bool {
    TOGGLES.iter().find(|(k, _, _)| *k == key).is_some_and(|(_, d, _)| *d)
}

pub fn put(f: &mut Flags, name: &str, value: impl Into<String>) {
    f.insert(name.to_ascii_uppercase(), (name.to_owned(), value.into()));
}

/// Valid Roblox FastFlag prefixes (longest first so `SDFFlag` matches before `DFFlag`/`FFlag`).
const VALID_FLAG_PREFIXES: [&str; 14] = [
    "SDFFlag", "SDFInt", "DFFlag", "SFFlag", "DFInt", "SFInt", "DFFloat", "DFString", "DFLog",
    "FFlag", "FInt", "FFloat", "FString", "FLog",
];

/// True for anything that can be a FastFlag name: a type prefix in any casing (`FFlagX`, `fflagx`), or a
/// bare Roblox-style name starting with a capital letter (FFM keeps some without a prefix). Cache and
/// metadata keys that slip in through imports (`installed`, `ts`, `schema_version`, `note`) are not flags.
pub fn looks_like_flag_name(name: &str) -> bool {
    let t = name.trim();
    let lower = t.to_ascii_lowercase();
    VALID_FLAG_PREFIXES.iter().any(|p| lower.starts_with(&p.to_ascii_lowercase())) || t.starts_with(|c: char| c.is_ascii_uppercase())
}

/// True when `name` starts with a recognized Roblox FastFlag type prefix (`FFlag`, `DFInt`, etc.).
pub fn has_valid_prefix(name: &str) -> bool {
    let trimmed = name.trim();
    VALID_FLAG_PREFIXES.iter().any(|p| trimmed.starts_with(p) && trimmed.len() > p.len())
}

/// True when `name` (prefixed or bare) matches any of Roblox's FPS-cap flags.
pub fn is_fps_flag(name: &str) -> bool {
    let trimmed = name.trim();
    let clean = clean_flag_name(trimmed);
    FPS_FLAGS
        .iter()
        .any(|f| f.eq_ignore_ascii_case(trimmed) || clean_flag_name(f).eq_ignore_ascii_case(&clean))
}

/// Strips bogus pasted `DFlag...` prefix while preserving valid Roblox prefixes (`FFlag`, `DFFlag`, etc.).
pub fn normalize_flag_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if VALID_FLAG_PREFIXES.iter().any(|p| trimmed.starts_with(p)) {
        return trimmed.to_owned();
    }
    if let Some(rest) = trimmed.strip_prefix("DFlag") {
        if !rest.is_empty() {
            return format!("DFFlag{rest}");
        }
    }
    trimmed.to_owned()
}

/// Strips a leading valid Roblox FastFlag prefix to get the bare internal name used in memory offsets.
pub fn clean_flag_name(raw: &str) -> String {
    let trimmed = raw.trim();
    for p in VALID_FLAG_PREFIXES {
        if let Some(rest) = trimmed.strip_prefix(p) {
            if !rest.is_empty() {
                return rest.to_owned();
            }
        }
    }
    if let Some(rest) = trimmed.strip_prefix("DFlag") {
        if !rest.is_empty() {
            return rest.to_owned();
        }
    }
    trimmed.to_owned()
}

/// The user's list -> flags: values stringified Bloxstrap-style, blanks dropped, FPS flags removed.
pub fn build_export(text: &str) -> Flags {
    let mut f = Flags::new();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Ok(Value::Object(m)) = serde_json::from_str::<Value>(text) else { return f };
    for (k, v) in m {
        let value = match v {
            Value::String(s) => s,
            Value::Number(n) => n.to_string(),
            Value::Bool(true) => T.into(),
            Value::Bool(false) => F.into(),
            _ => String::new(),
        };
        let name = normalize_flag_name(&k);
        if !name.is_empty() && !value.is_empty() && looks_like_flag_name(&name) {
            put(&mut f, &name, value);
        }
    }
    for n in FPS_FLAGS {
        f.remove(&n.to_ascii_uppercase());
    }
    f
}

/// Combo state: `tag:<Tag>`, `idx:<n>`, or a legacy bare index. Anything else -> 0 (Default/Automatic).
pub fn combo_index(state: Option<&str>, tags: &[&str]) -> usize {
    let Some(s) = state else { return 0 };
    if let Some(t) = s.strip_prefix("tag:") {
        return tags.iter().position(|x| x.eq_ignore_ascii_case(t)).unwrap_or(0);
    }
    s.strip_prefix("idx:").unwrap_or(s).parse::<usize>().ok().filter(|&n| n < tags.len()).unwrap_or(0)
}

/// Flags owned by the FastFlag, FastFlag Settings, and Mods pages.
pub fn base_overlay_with(s: &Settings, mods: Option<&crate::mods::ModsSettings>) -> Flags {
    let mut f = Flags::new();
    let ffs_on = |k: &str| s.get_field(FFS, k).map_or(toggle_default(k), |v| v.eq_ignore_ascii_case("true"));
    let ffs_idx = |k: &str, tags: &[&str]| combo_index(s.get_field(FFS, k).as_deref(), tags);

    let n = ffs_idx("FFSForceLogicalProcessorsCombo", &CPU_TAGS);
    if n > 0 {
        let c: u32 = CPU_TAGS[n].parse().expect("numeric tag");
        let below = c.saturating_sub(1).max(1).to_string();
        put(&mut f, "DFIntRuntimeConcurrency", below.clone());
        put(&mut f, "FIntTaskSchedulerAutoThreadLimit", below);
        for name in [
            "DFIntInterpolationNumParallelTasks",
            "DFIntMegaReplicatorNumParallelTasks",
            "DFIntNetworkClusterPacketCacheNumParallelTasks",
            "DFIntReplicationDataCacheNumParallelTasks",
            "FIntLuaGcParallelMinMultiTasks",
            "FIntSmoothClusterTaskQueueMaxParallelTasks",
            "DFIntPhysicsReceiveNumParallelTasks",
            "FIntSimWorldTaskQueueParallelTasks",
        ] {
            put(&mut f, name, c.to_string());
        }
    }
    let n = ffs_idx("FFSForceAsyncThreadsCombo", &ASYNC_TAGS);
    if n > 0 {
        let c: u32 = ASYNC_TAGS[n].parse().expect("numeric tag");
        put(&mut f, "FIntTaskSchedulerAsyncTasksMinimumThreadCount", c.saturating_sub(1).max(1).to_string());
    }
    let n = ffs_idx("FFSDynamicResCombo", &DYNRES_TAGS);
    if n > 0 {
        put(&mut f, "DFIntDebugDynamicRenderKiloPixels", DYNRES_KILOPIXELS[n].to_string());
        put(&mut f, "FFlagRenderDynamicResolutionScale12", T);
    }
    for (key, _, flags) in TOGGLES {
        if ffs_on(key) {
            for (name, value) in *flags {
                put(&mut f, name, *value);
            }
        }
    }
    if ffs_on("FFSCustomDisconnectToggle") {
        let text = s.get_field(FFS, "FFSCustomDisconnectText").filter(|t| !t.trim().is_empty());
        put(&mut f, "FFlagReconnectDisabled", T);
        put(&mut f, "FStringReconnectDisabledReason", text.unwrap_or_else(|| DEFAULT_DISCONNECT.into()));
    }

    // FastFlag page rendering presets run last, so they win (e.g. Mesh detail over Low Poly).
    let r_on = |k: &str| s.get_field(RS, k).is_some_and(|v| v.eq_ignore_ascii_case("true"));
    if r_on("meshDetailEnabled") {
        for (name, v) in [
            ("DFIntCSGLevelOfDetailSwitchingDistanceStatic", "3"),
            ("DFIntCSGLevelOfDetailSwitchingDistance", "3"),
            ("DFIntCSGLevelOfDetailSwitchingDistanceL12", "2"),
            ("DFIntCSGLevelOfDetailSwitchingDistanceL23", "1"),
            ("DFIntCSGLevelOfDetailSwitchingDistanceL34", "0"),
        ] {
            put(&mut f, name, v);
        }
    }
    match s.get_field(RS, "msaaQuality").as_deref() {
        Some("Off") => put(&mut f, "FIntDebugForceMSAASamples", "1"),
        Some("2x") => put(&mut f, "FIntDebugForceMSAASamples", "2"),
        Some("4x") => put(&mut f, "FIntDebugForceMSAASamples", "4"),
        Some("8x") => put(&mut f, "FIntDebugForceMSAASamples", "8"),
        _ => {}
    }
    if r_on("preserveRenderingQuality") {
        put(&mut f, "DFFlagDisableDPIScale", T);
    }
    if r_on("disablePlayerShadows") {
        put(&mut f, "FFlagDebugForceDisableShadows", T);
    }
    if r_on("disablePostProcessingEffects") {
        put(&mut f, "FFlagDisablePostFx", T);
        put(&mut f, "FFlagDebugDisableRenderingPostEffects", T);
    }
    if r_on("disableTerrainTextures") {
        put(&mut f, "FFlagDebugDisableOTAMaterialTexture", T);
    }
    let lighting = s.get_field(RS, "preferredLightingTechnology").map(|v| v.trim().to_ascii_lowercase());
    let (voxel, future) = match lighting.as_deref() {
        Some("voxel") => (Some(T), Some(F)),
        Some("future") => (Some(F), Some(T)),
        Some("shadowmap") => (Some(F), Some(F)),
        _ => (None, None),
    };
    if let (Some(v), Some(fu)) = (voxel, future) {
        put(&mut f, "DFFlagDebugRenderForceTechnologyVoxel", v);
        put(&mut f, "FFlagDebugForceFutureIsBrightPhase3", fu);
    }

    // forced extras
    if s.get_bool("fpsCounter", false) {
        put(&mut f, "FFlagDebugDisplayFPS", T);
    }
    if s.get_bool("noTextureEnabled", false) {
        // shortcut: only the prefixed names; Masterstrap's unprefixed mip names target its injector
        put(&mut f, "FStringTerrainMaterialTable2022", "");
        put(&mut f, "FStringTerrainMaterialTablePre2022", "");
        put(&mut f, "DFIntDebugTextureManagerSkipMips", "10");
    }
    if let Some(m) = mods {
        crate::mods::merge_flags(m, &mut f);
    }
    f
}

/// Overlay with explicit Mods state (for deterministic unit tests and live UI previews).
#[cfg(test)]
pub fn overlay_with(
    s: &Settings,
    mods: Option<&crate::mods::ModsSettings>,
) -> Flags {
    base_overlay_with(s, mods)
}

/// Flags owned by the FastFlag, FastFlag Settings, and Mods pages. Applied after (and winning over) the user list.
#[cfg(test)]
pub fn overlay(s: &Settings) -> Flags {
    if cfg!(test) {
        overlay_with(s, None)
    } else {
        let md = crate::mods::load_for_overlay();
        overlay_with(s, md.as_ref())
    }
}

pub fn user_flags_path() -> PathBuf {
    settings::app_dir().join("fastflags.json")
}

/// Forced client channel & desktop-app defaults written last so they win over other flags while
/// the "Channel" setting is enabled.
pub const CHANNEL_PIN: [(&str, &str); 11] = [
    ("DFFlagUpdateClientChannelA", T),
    ("DFFlagDebugUpdateClientChannelA", T),
    ("DFFlagUpdateClientChannelB", F),
    ("DFFlagDebugUpdateClientChannelB", F),
    ("FFlagEnableInGameMenuControls", F),
    ("FFlagEnableInGameMenuV3", F),
    ("FFlagEnableDesktopApp", F),
    ("DFFlagEnableSystrayExpEnrollment", F),
    ("DFFlagEnableSystrayFlagRolloutMetadata", F),
    ("FStringSystrayControlBucketSettings", ""),
    ("FStringSystrayExperimentBucketSettings2", ""),
];

pub fn compute_with(
    s: &Settings,
    user_json: &str,
    mods: Option<&crate::mods::ModsSettings>,
) -> Flags {
    compute_with_ffm(s, user_json, mods, &[], crate::ffm_bridge::FlagMergeMode::Off)
}

pub fn compute_with_ffm(
    s: &Settings,
    user_json: &str,
    mods: Option<&crate::mods::ModsSettings>,
    ffm_entries: &[crate::ffm_bridge::FfmFlagEntry],
    ffm_mode: crate::ffm_bridge::FlagMergeMode,
) -> Flags {
    let mut f = Flags::new();
    if s.switch(settings::MANAGE_FAST_FLAGS) {
        f = build_export(user_json);
        // Auto-run Flag Presets (global + current game) sit above the editor list, below page toggles
        if !cfg!(test) {
            for (k, v) in crate::auto_presets::active_flags() {
                put(&mut f, &k, v);
            }
        }
        f.extend(base_overlay_with(s, mods));
        if ffm_mode != crate::ffm_bridge::FlagMergeMode::Off && !ffm_entries.is_empty() {
            let merged = crate::ffm_bridge::merge_with_ffm(&f, ffm_entries, ffm_mode, false);
            f = merged.json_flags;
        }
    }
    if s.switch(settings::FORCE_LIVE_CHANNEL) {
        for (name, value) in CHANNEL_PIN {
            put(&mut f, name, value);
        }
    }
    f
}

/// Final set for Roblox. Order of precedence: user list < page presets < FFM merge < channel pin.
/// With "Allow Muttstrap to manage Fast Flags" off, only the channel pin is left.
pub fn compute(s: &Settings, user_json: &str) -> Flags {
    if cfg!(test) {
        compute_with(s, user_json, None)
    } else {
        let md = crate::mods::load_for_overlay();
        let ffm_mode = if s.switch(settings::FFM_COMPANION) {
            crate::ffm_bridge::merge_mode(s)
        } else {
            crate::ffm_bridge::FlagMergeMode::Off
        };
        let ffm_entries = if ffm_mode != crate::ffm_bridge::FlagMergeMode::Off {
            crate::ffm_bridge::load_enabled_user_flags()
        } else {
            Vec::new()
        };
        compute_with_ffm(s, user_json, md.as_ref(), &ffm_entries, ffm_mode)
    }
}

pub fn to_json(f: &Flags) -> Vec<u8> {
    let m: serde_json::Map<String, Value> = f.values().map(|(n, v)| (n.clone(), Value::from(v.as_str()))).collect();
    serde_json::to_vec_pretty(&Value::Object(m)).expect("object serializes")
}

/// `<version dir>\ClientSettings\ClientAppSettings.json` (when known) plus the global
/// `%LOCALAPPDATA%\Roblox\ClientSettings\ClientAppSettings.json`.
pub fn targets(roblox_exe: Option<&Path>) -> Vec<PathBuf> {
    let mut t = Vec::new();
    if let Some(dir) = roblox_exe.and_then(Path::parent) {
        t.push(dir.join("ClientSettings").join("ClientAppSettings.json"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let g = PathBuf::from(local).join("Roblox").join("ClientSettings").join("ClientAppSettings.json");
        if !t.iter().any(|p| p.to_string_lossy().eq_ignore_ascii_case(&g.to_string_lossy())) {
            t.push(g);
        }
    }
    t
}

/// Replaces each target (skips identical bytes). Ok = number of targets now holding the flags.
pub fn write_targets(targets: &[PathBuf], bytes: &[u8]) -> Result<usize, String> {
    let mut ok = 0;
    let mut errs = Vec::new();
    for p in targets {
        if fs::read(p).is_ok_and(|old| old == bytes) {
            ok += 1;
            continue;
        }
        match settings::write_atomic(p, bytes) {
            Ok(()) => ok += 1,
            Err(e) => errs.push(format!("{}: {e}", p.display())),
        }
    }
    if ok == 0 && !targets.is_empty() {
        return Err(errs.join("; "));
    }
    Ok(ok)
}

/// Writes `ClientAppSettings.json` targets, verifies each file on disk matches `bytes`, and retries once on mismatch.
pub fn write_targets_verified(targets: &[PathBuf], bytes: &[u8]) -> Result<usize, String> {
    let mut ok = 0;
    let mut errs = Vec::new();
    for p in targets {
        let mut matched = fs::read(p).is_ok_and(|old| old == bytes);
        if !matched {
            for _attempt in 0..2 {
                if let Err(e) = settings::write_atomic(p, bytes) {
                    errs.push(format!("{}: {e}", p.display()));
                    continue;
                }
                if fs::read(p).is_ok_and(|rb| rb == bytes) {
                    matched = true;
                    break;
                }
            }
        }
        if matched {
            ok += 1;
        } else if errs.is_empty() {
            errs.push(format!("{}: read-back verification mismatch", p.display()));
        }
    }
    if ok == 0 && !targets.is_empty() {
        return Err(errs.join("; "));
    }
    Ok(ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffm_merge_respects_priority_channel_pin_and_global_opt_out() {
        use crate::ffm_bridge::{FfmFlagEntry, FlagMergeMode};
        let store = Settings::open(std::env::temp_dir().join("muttstrap_ff_merge_nonexistent.json"));
        let ffm = vec![
            FfmFlagEntry { name: "FFlagDebugSkyGray".into(), value: "True".into(), flag_type: "bool".into(), enabled: true },
            FfmFlagEntry { name: "FFlagEnableDesktopApp".into(), value: "True".into(), flag_type: "bool".into(), enabled: true },
            FfmFlagEntry { name: "FFlagFfmOnly".into(), value: "True".into(), flag_type: "bool".into(), enabled: true },
        ];
        let user_json = r#"{"FFlagDebugSkyGray":"False","FIntLocalOnly":"7"}"#;

        let ffm_won = compute_with_ffm(&store, user_json, None, &ffm, FlagMergeMode::FfmWins);
        assert_eq!(ffm_won.get("FFLAGDEBUGSKYGRAY").map(|(_, v)| v.as_str()), Some("True"));
        assert_eq!(ffm_won.get("FFLAGFFMONLY").map(|(_, v)| v.as_str()), Some("True"));
        // CHANNEL_PIN always beats FFM merge
        assert_eq!(ffm_won.get("FFLAGENABLEDESKTOPAPP").map(|(_, v)| v.as_str()), Some("False"));

        let local_won = compute_with_ffm(&store, user_json, None, &ffm, FlagMergeMode::MuttstrapWins);
        assert_eq!(local_won.get("FFLAGDEBUGSKYGRAY").map(|(_, v)| v.as_str()), Some("False"));
        assert_eq!(local_won.get("FFLAGFFMONLY").map(|(_, v)| v.as_str()), Some("True"));

        // Global opt-out suppresses merged FFM flags too
        store.set(settings::MANAGE_FAST_FLAGS.0, Value::Bool(false));
        let off = compute_with_ffm(&store, user_json, None, &ffm, FlagMergeMode::FfmWins);
        assert!(!off.contains_key("FFLAGFFMONLY"));
        assert_eq!(off.get("FFLAGENABLEDESKTOPAPP").map(|(_, v)| v.as_str()), Some("False"));
    }
    use serde_json::json;

    fn settings_with(v: Value) -> (Settings, PathBuf) {
        let p = std::env::temp_dir().join(format!("muttstrap-ff-{}-{:?}.json", std::process::id(), std::thread::current().id()));
        fs::write(&p, v.to_string()).unwrap();
        (Settings::open(p.clone()), p)
    }

    #[test]
    fn build_export_types_blanks_fps_and_bad_input() {
        let f = build_export(
            r#"{"FFlagA":true,"FFlagB":false,"DFIntC":5,"FStringD":"x","Empty":"","Nul":null,"Arr":[1],
                "DFIntTaskSchedulerTargetFps":999,"  Spaced  ":"1","fflaga":"last"}"#,
        );
        let get = |n: &str| f.get(&n.to_ascii_uppercase()).map(|(_, v)| v.as_str());
        assert_eq!(get("FFlagA"), Some("last"), "case-insensitive, last wins");
        assert_eq!(get("FFlagB"), Some("False"));
        assert_eq!(get("DFIntC"), Some("5"));
        assert_eq!(get("FStringD"), Some("x"));
        assert_eq!(get("Spaced"), Some("1"));
        assert_eq!(get("Empty"), None);
        assert_eq!(get("Nul"), None);
        assert_eq!(get("Arr"), None);
        assert_eq!(get("DFIntTaskSchedulerTargetFps"), None, "FPS goes through GBS");
        assert!(build_export("not json").is_empty());
        assert!(build_export("[1,2]").is_empty());
    }

    #[test]
    fn combo_state_forms() {
        assert_eq!(combo_index(Some("tag:720p"), &DYNRES_TAGS), 4);
        assert_eq!(combo_index(Some("idx:2"), &DYNRES_TAGS), 2);
        assert_eq!(combo_index(Some("3"), &DYNRES_TAGS), 3);
        assert_eq!(combo_index(Some("idx:99"), &DYNRES_TAGS), 0);
        assert_eq!(combo_index(Some("tag:nope"), &DYNRES_TAGS), 0);
        assert_eq!(combo_index(None, &DYNRES_TAGS), 0);
    }

    #[test]
    fn defaults_overlay_writes_nothing() {
        let (s, p) = settings_with(json!({}));
        let f = overlay(&s);
        assert!(f.is_empty(), "a fresh install writes no page flags (Faster Speed is off by default)");
        let (s2, p2) = settings_with(json!({FFS: {"FFSFasterSpeedPhysicsToggle": true}}));
        assert!(overlay(&s2).contains_key("FFLAGDEBUGSIMFORCEADAPTIVETIMESTEPPING"));
        fs::remove_file(p).ok();
        fs::remove_file(p2).ok();
    }

    #[test]
    fn rendering_wins_over_low_poly_and_cpu_math() {
        let (s, p) = settings_with(json!({
            FFS: {"FFSLowPolyMeshesToggle": true, "FFSForceLogicalProcessorsCombo": "tag:1", "FFSFasterSpeedPhysicsToggle": false},
            RS: {"meshDetailEnabled": true, "msaaQuality": "4x", "preferredLightingTechnology": "Future"}
        }));
        let f = overlay(&s);
        let get = |n: &str| f.get(&n.to_ascii_uppercase()).map(|(_, v)| v.clone());
        assert_eq!(get("DFIntCSGLevelOfDetailSwitchingDistanceL12").as_deref(), Some("2"));
        assert_eq!(get("FIntDebugForceMSAASamples").as_deref(), Some("4"));
        assert_eq!(get("FFlagDebugForceFutureIsBrightPhase3").as_deref(), Some("True"));
        assert_eq!(get("DFFlagDebugRenderForceTechnologyVoxel").as_deref(), Some("False"));
        assert_eq!(get("DFIntRuntimeConcurrency").as_deref(), Some("1"), "max(N-1,1)");
        assert_eq!(get("DFIntInterpolationNumParallelTasks").as_deref(), Some("1"));
        assert_eq!(get("FFlagDebugSimForceAdaptiveTimeStepping"), None, "turned off");
        fs::remove_file(p).ok();
    }

    #[test]
    fn disconnect_text_falls_back_and_gate_clears_everything() {
        let (s, p) = settings_with(json!({FFS: {"FFSCustomDisconnectToggle": true, "FFSCustomDisconnectText": "  "}}));
        let f = compute(&s, r#"{"FFlagUser":"True"}"#);
        assert_eq!(f["FSTRINGRECONNECTDISABLEDREASON"].1, DEFAULT_DISCONNECT);
        assert_eq!(f["FFLAGUSER"].1, "True");
        s.set("allowManageFastFlags", json!(false));
        let f = compute(&s, r#"{"FFlagUser":"True"}"#);
        assert_eq!(f.len(), CHANNEL_PIN.len(), "gate off leaves only the channel pin");
        s.set("forceLiveClientChannelEnabled", json!(false));
        assert!(compute(&s, r#"{"FFlagUser":"True"}"#).is_empty());
        fs::remove_file(p).ok();
    }

    #[test]
    fn channel_pin_wins_and_follows_its_toggle() {
        let (s, p) = settings_with(json!({}));
        let f = compute(&s, r#"{"FFlagEnableDesktopApp":"True"}"#);
        assert_eq!(f["FFLAGENABLEDESKTOPAPP"].1, "False", "pin beats the user list");
        assert_eq!(f["DFFLAGUPDATECLIENTCHANNELA"].1, "True");
        s.set("forceLiveClientChannelEnabled", json!(false));
        let f = compute(&s, r#"{"FFlagEnableDesktopApp":"True"}"#);
        assert_eq!(f["FFLAGENABLEDESKTOPAPP"].1, "True");
        assert!(!f.contains_key("DFFLAGUPDATECLIENTCHANNELA"));
        fs::remove_file(p).ok();
    }

    #[test]
    fn overlay_beats_user_value_and_writer_replaces() {
        let (s, p) = settings_with(json!({RS: {"disablePlayerShadows": true}}));
        let f = compute(&s, r#"{"FFlagDebugForceDisableShadows":"False","FFlagZeta":"1","fflagalpha":"2","installed":"x"}"#);
        assert_eq!(f["FFLAGDEBUGFORCEDISABLESHADOWS"].1, "True");
        let out = std::env::temp_dir().join(format!("muttstrap-cas-{}", std::process::id())).join("ClientAppSettings.json");
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        fs::write(&out, r#"{"OldStaleFlag":"True"}"#).unwrap();
        assert_eq!(write_targets(std::slice::from_ref(&out), &to_json(&f)).unwrap(), 1);
        let v: Value = serde_json::from_slice(&fs::read(&out).unwrap()).unwrap();
        assert!(v.get("OldStaleFlag").is_none(), "replace, not merge");
        assert!(v.as_object().unwrap().values().all(Value::is_string), "all values are strings");
        let keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        assert!(!keys.iter().any(|k| k == "installed"), "metadata keys are not flags");
        let a = keys.iter().position(|k| k == "fflagalpha").unwrap();
        let z = keys.iter().position(|k| k == "FFlagZeta").unwrap();
        assert!(a < z, "sorted case-insensitively");
        fs::remove_dir_all(out.parent().unwrap()).ok();
        fs::remove_file(p).ok();
    }

    #[test]
    fn mods_flags_hook_respects_precedence() {
        let (s, p) = settings_with(json!({RS: {"disablePostProcessingEffects": true}}));
        let md = crate::mods::ModsSettings {
            fullbright: true,
            motion_blur: true,
            rainbow_ui: true,
            ..Default::default()
        };
        let f = compute_with(&s, r#"{"FFlagEnableDesktopApp":"True","FFlagDebugRenderForceFullbright":"False"}"#, Some(&md));
        assert_eq!(f["FFLAGDEBUGRENDERFORCEFULLBRIGHT"].1, "True");
        assert_eq!(f["FFLAGDISABLEPOSTFX"].1, "True");
        assert_eq!(f["FFLAGDEBUGGRAPHICSDISABLEMOTIONBLUR"].1, "False");
        assert_eq!(f["FFLAGDEBUGDISPLAYUNTHEMEDINSTANCES"].1, "True");
        assert_eq!(f["FFLAGENABLEDESKTOPAPP"].1, "False");
        fs::remove_file(p).ok();
    }

    #[test]
    fn normalizes_dflag_and_cleans_valid_prefixes() {
        assert_eq!(normalize_flag_name("DFlagDisableDPIScale"), "DFFlagDisableDPIScale");
        assert_eq!(normalize_flag_name("DFFlagDisableDPIScale"), "DFFlagDisableDPIScale");
        assert_eq!(normalize_flag_name("FFlagDebugDisplayFPS"), "FFlagDebugDisplayFPS");
        assert_eq!(clean_flag_name("SDFFlagExample"), "Example");
        assert_eq!(clean_flag_name("DFIntMaxClients"), "MaxClients");
        assert_eq!(clean_flag_name("DFlagSomething"), "Something");
        assert_eq!(clean_flag_name("BareFlag"), "BareFlag");
    }

    #[test]
    fn compute_with_ffm_is_pure_without_logging_side_effects() {
        let store = Settings::open(std::env::temp_dir().join("muttstrap_pure_ffm_nonexistent.json"));
        let ffm = vec![crate::ffm_bridge::FfmFlagEntry {
            name: "FFlagDebugSkyGray".into(),
            value: "True".into(),
            flag_type: "bool".into(),
            enabled: true,
        }];
        let before = crate::log::utc_snapshot().len();
        let out = compute_with_ffm(&store, "{}", None, &ffm, crate::ffm_bridge::FlagMergeMode::FfmWins);
        assert_eq!(out["FFLAGDEBUGSKYGRAY"].1, "True");
        assert_eq!(crate::log::utc_snapshot().len(), before, "compute_with_ffm must never emit log lines");
    }
}
