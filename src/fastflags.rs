//! FastFlags — ported from Masterstrap (MIT, see THIRD_PARTY_NOTICES.md).
//! The user's list lives in `%APPDATA%\Muttstrap\fastflags.json`; page presets are an overlay that wins
//! over it; Roblox's ClientAppSettings.json is *replaced* (not merged) and every value is a string.
use crate::settings::{self, Settings};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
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

/// All 15 valid Roblox FastFlag prefixes (longest first so `SDFFlag` matches before `DFFlag`/`FFlag`,
/// and `DFString`/`SFString` match before `FString`).
pub const VALID_FLAG_PREFIXES: [&str; 15] = [
    "DFString", "SFString", "SDFFlag", "DFFloat", "SDFInt",
    "DFFlag", "SFFlag", "FString", "DFInt", "SFInt",
    "DFLog", "FFloat", "FFlag", "FInt", "FLog",
];

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// How [`canonicalize_flag_name`] transformed a raw input name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrefixChange {
    Unchanged,
    /// Fixed prefix casing or `DFlag` -> `DFFlag` typo (e.g. `fflagdebugskygray` -> `FFlagDebugSkyGray`).
    NormalizedPrefix { from: String, to: String },
    /// Prefix was already canonical, but full casing matched a known catalog flag.
    NormalizedCase { from: String, to: String },
    /// Bare name without prefix matched a known catalog flag by suffix (e.g. `DebugSkyGray` -> `FFlagDebugSkyGray`).
    ResolvedFromCatalog { from: String, to: String },
    /// Bare name not in any catalog had its prefix inferred from the flag value.
    InferredFromValue { from: String, to: String, prefix: &'static str },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanonicalName {
    pub name: String,
    pub change: PrefixChange,
}

impl CanonicalName {
    #[allow(dead_code)]
    pub fn was_changed(&self) -> bool {
        !matches!(self.change, PrefixChange::Unchanged)
    }
}

/// Infers a canonical Roblox FastFlag prefix from a value string when the flag name has no prefix.
pub fn infer_prefix_from_value(value: &str) -> &'static str {
    let v = value.trim();
    if v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("false") {
        "FFlag"
    } else if v.parse::<i64>().is_ok() {
        "FInt"
    } else if v.parse::<f64>().ok().is_some_and(f64::is_finite) {
        "FFloat"
    } else {
        "FString"
    }
}

/// Fast O(1) lookup index for canonical flag names (exact full name & bare clean suffix).
#[derive(Clone, Debug, Default)]
pub struct CatalogLookup {
    exact: HashMap<String, String>,
    by_clean: HashMap<String, String>,
    use_live_known: bool,
}

impl CatalogLookup {
    fn insert_name(&mut self, name: &str) {
        let trimmed = name.trim();
        if !has_valid_prefix(trimmed) {
            return;
        }
        self.exact
            .entry(trimmed.to_ascii_uppercase())
            .or_insert_with(|| trimmed.to_owned());
        let clean = clean_flag_name(trimmed).to_ascii_uppercase();
        if !clean.is_empty() {
            self.by_clean.entry(clean).or_insert_with(|| trimmed.to_owned());
        }
    }

    fn static_base() -> &'static CatalogLookup {
        static BASE: OnceLock<CatalogLookup> = OnceLock::new();
        BASE.get_or_init(|| {
            let mut idx = CatalogLookup::default();
            // 1. Bundled allowlist takes highest precedence (includes FFlagDebugSkyGray, graphics flags, etc.).
            let (bundled, _) = crate::known_flags::bundled_baseline().search("", usize::MAX);
            for name in bundled {
                idx.insert_name(&name);
            }
            // 2. Built-in Muttstrap toggle & channel pin flags.
            for (_, _, flags) in TOGGLES {
                for (name, _) in *flags {
                    idx.insert_name(name);
                }
            }
            for (name, _) in CHANNEL_PIN {
                idx.insert_name(name);
            }
            for name in [
                "DFIntCSGLevelOfDetailSwitchingDistanceStatic",
                "FIntDebugForceMSAASamples",
                "FFlagDebugForceDisableShadows",
                "FFlagDisablePostFx",
                "FFlagDebugDisableRenderingPostEffects",
                "FFlagDebugDisableOTAMaterialTexture",
                "DFFlagDebugRenderForceTechnologyVoxel",
                "FFlagDebugForceFutureIsBrightPhase3",
                "FFlagDebugDisplayFPS",
                "FStringTerrainMaterialTable2022",
                "FStringTerrainMaterialTablePre2022",
                "DFIntDebugTextureManagerSkipMips",
                "DFIntRuntimeConcurrency",
                "FIntTaskSchedulerAutoThreadLimit",
                "DFIntInterpolationNumParallelTasks",
                "DFIntMegaReplicatorNumParallelTasks",
                "DFIntNetworkClusterPacketCacheNumParallelTasks",
                "DFIntReplicationDataCacheNumParallelTasks",
                "FIntLuaGcParallelMinMultiTasks",
                "FIntSmoothClusterTaskQueueMaxParallelTasks",
                "DFIntPhysicsReceiveNumParallelTasks",
                "FIntSimWorldTaskQueueParallelTasks",
                "FIntTaskSchedulerAsyncTasksMinimumThreadCount",
                "DFIntDebugDynamicRenderKiloPixels",
                "FFlagRenderDynamicResolutionScale12",
                "FFlagReconnectDisabled",
                "FStringReconnectDisabledReason",
            ] {
                idx.insert_name(name);
            }
            idx
        })
    }

    /// Zero-clone handle combining bundled baseline + built-in flags + live `known_flags` / offsets.
    pub fn current() -> Self {
        Self {
            exact: HashMap::new(),
            by_clean: HashMap::new(),
            use_live_known: true,
        }
    }

    /// Looks up a canonical name:
    /// - If `query` already has a valid prefix (any casing), ONLY matches the exact prefixed full name
    ///   (never swaps e.g. `DFFlagFoo` to `FFlagFoo`).
    /// - If `query` is bare (no prefix), matches by bare suffix (e.g. `DebugSkyGray` -> `FFlagDebugSkyGray`).
    pub fn lookup(&self, query: &str) -> Option<String> {
        if self.use_live_known {
            return default_catalog_lookup(query);
        }
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return None;
        }
        let upper = trimmed.to_ascii_uppercase();
        if is_prefixed_flag_name(trimmed) {
            self.exact.get(&upper).cloned()
        } else {
            self.by_clean.get(&upper).cloned()
        }
    }
}

/// Default catalog lookup against bundled allowlist, built-in toggles, and loaded `known_flags`/offsets.
/// Uses O(1) lookups with zero `KnownSet` cloning and zero linear scans.
pub fn default_catalog_lookup(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    CatalogLookup::static_base()
        .lookup(trimmed)
        .or_else(|| crate::known_flags::lookup_canonical(trimmed))
}

/// True when `name` starts with any valid FastFlag prefix (case-insensitive) or `DFlag`.
pub fn is_prefixed_flag_name(name: &str) -> bool {
    let trimmed = name.trim();
    has_valid_prefix_ci(trimmed) || strip_prefix_ci(trimmed, "DFlag").is_some_and(|r| !r.is_empty())
}

/// True for anything that can be a FastFlag name: a type prefix in any casing (`FFlagX`, `fflagx`),
/// `DFlagX`, or a bare Roblox-style name starting with a capital letter (FFM keeps some without a prefix).
/// Cache and metadata keys that slip in through imports (`installed`, `ts`, `schema_version`, `note`) are not flags.
pub fn looks_like_flag_name(name: &str) -> bool {
    let t = name.trim();
    has_valid_prefix_ci(t)
        || strip_prefix_ci(t, "DFlag").is_some_and(|r| !r.is_empty())
        || t.starts_with(|c: char| c.is_ascii_uppercase())
}

/// True when `name` starts with an exact canonical Roblox FastFlag type prefix (`FFlag`, `DFInt`, `SFString`, ...).
pub fn has_valid_prefix(name: &str) -> bool {
    let trimmed = name.trim();
    VALID_FLAG_PREFIXES.iter().any(|p| trimmed.starts_with(p) && trimmed.len() > p.len())
}

/// True when `name` starts with any of the 15 valid Roblox FastFlag prefixes in any casing.
pub fn has_valid_prefix_ci(name: &str) -> bool {
    let trimmed = name.trim();
    VALID_FLAG_PREFIXES
        .iter()
        .any(|p| strip_prefix_ci(trimmed, p).is_some_and(|rest| !rest.is_empty()))
}

/// True when `name` (prefixed or bare) matches any of Roblox's FPS-cap flags.
pub fn is_fps_flag(name: &str) -> bool {
    let trimmed = name.trim();
    let clean = clean_flag_name(trimmed);
    FPS_FLAGS
        .iter()
        .any(|f| f.eq_ignore_ascii_case(trimmed) || clean_flag_name(f).eq_ignore_ascii_case(&clean))
}

/// Optional catalog lookup function returning canonical flag casing when known.
pub type FlagLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Canonicalizes a FastFlag name:
/// 1. Case-insensitive prefix normalization across all 15 valid prefixes + `DFlag` -> `DFFlag` typo repair.
/// 2. Full-name canonical casing lookup when prefixed (e.g. `fflagdebugskygray` -> `FFlagDebugSkyGray`).
/// 3. Suffix lookup in `lookup` when unprefixed (e.g. `DebugSkyGray` -> `FFlagDebugSkyGray`).
/// 4. Value-type prefix inference (`True`/`False` -> `FFlag`, int -> `FInt`, float -> `FFloat`, else `FString`)
///    when still unprefixed and `value` is provided.
pub fn canonicalize_flag_name(
    raw: &str,
    value: Option<&str>,
    lookup: Option<FlagLookup<'_>>,
) -> CanonicalName {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return CanonicalName { name: String::new(), change: PrefixChange::Unchanged };
    }
    for p in VALID_FLAG_PREFIXES {
        if let Some(rest) = strip_prefix_ci(trimmed, p) {
            if !rest.is_empty() {
                let mut candidate = format!("{p}{rest}");
                if let Some(lkp) = lookup {
                    if let Some(canon) = lkp(&candidate) {
                        if canon.eq_ignore_ascii_case(&candidate) {
                            candidate = canon;
                        }
                    }
                }
                let change = if candidate == trimmed {
                    PrefixChange::Unchanged
                } else if trimmed.starts_with(p) {
                    PrefixChange::NormalizedCase { from: trimmed.to_owned(), to: candidate.clone() }
                } else {
                    PrefixChange::NormalizedPrefix { from: trimmed.to_owned(), to: candidate.clone() }
                };
                return CanonicalName { name: candidate, change };
            }
        }
    }
    if let Some(rest) = strip_prefix_ci(trimmed, "DFlag") {
        if !rest.is_empty() {
            let mut candidate = format!("DFFlag{rest}");
            if let Some(lkp) = lookup {
                if let Some(canon) = lkp(&candidate) {
                    if canon.eq_ignore_ascii_case(&candidate) {
                        candidate = canon;
                    }
                }
            }
            return CanonicalName {
                name: candidate.clone(),
                change: PrefixChange::NormalizedPrefix { from: trimmed.to_owned(), to: candidate },
            };
        }
    }
    if let Some(lkp) = lookup {
        if let Some(canon) = lkp(trimmed) {
            if has_valid_prefix(&canon) && clean_flag_name(&canon).eq_ignore_ascii_case(trimmed) {
                return CanonicalName {
                    name: canon.clone(),
                    change: PrefixChange::ResolvedFromCatalog { from: trimmed.to_owned(), to: canon },
                };
            }
        }
    }
    if let Some(val) = value {
        let prefix = infer_prefix_from_value(val);
        let candidate = format!("{prefix}{trimmed}");
        return CanonicalName {
            name: candidate.clone(),
            change: PrefixChange::InferredFromValue {
                from: trimmed.to_owned(),
                to: candidate,
                prefix,
            },
        };
    }
    CanonicalName { name: trimmed.to_owned(), change: PrefixChange::Unchanged }
}

/// Normalizes prefix casing across all 15 valid Roblox prefixes, fixes `DFlag...` -> `DFFlag...`,
/// and resolves known bare names (e.g. `DebugSkyGray` -> `FFlagDebugSkyGray`).
pub fn normalize_flag_name(raw: &str) -> String {
    canonicalize_flag_name(raw, None, Some(&default_catalog_lookup)).name
}

/// Strips a leading valid Roblox FastFlag prefix (any casing) to get the bare internal name used in memory offsets.
pub fn clean_flag_name(raw: &str) -> String {
    let trimmed = raw.trim();
    for p in VALID_FLAG_PREFIXES {
        if let Some(rest) = strip_prefix_ci(trimmed, p) {
            if !rest.is_empty() {
                return rest.to_owned();
            }
        }
    }
    if let Some(rest) = strip_prefix_ci(trimmed, "DFlag") {
        if !rest.is_empty() {
            return rest.to_owned();
        }
    }
    trimmed.to_owned()
}

// ---- Blank White Screen / Boot Renderer Guard ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RendererRiskKind {
    /// `FFlagDebugGraphicsPreferOpenGL=True` paired with `FFlagDebugGraphicsDisableDirect3D11=True`.
    OpenGlWithD3D11Disabled,
    /// All major renderers explicitly disabled (`PreferD3D11=False`, `PreferVulkan=False`, `PreferOpenGL=False`).
    AllRenderersDisabled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RendererConflict {
    pub kind: RendererRiskKind,
    pub flags: Vec<String>,
    pub message: String,
    pub auto_fix: String,
}

fn parse_bool_val(v: &str) -> Option<bool> {
    let t = v.trim();
    if t.eq_ignore_ascii_case("true") || t == "1" {
        Some(true)
    } else if t.eq_ignore_ascii_case("false") || t == "0" {
        Some(false)
    } else {
        None
    }
}

fn find_flag_bool<'a>(
    entries: impl Iterator<Item = (&'a str, &'a str)>,
    clean_target: &str,
) -> Option<(String, bool)> {
    let mut found = None;
    for (name, val) in entries {
        if clean_flag_name(name).eq_ignore_ascii_case(clean_target) {
            if let Some(b) = parse_bool_val(val) {
                found = Some((name.to_owned(), b));
            }
        }
    }
    found
}

fn inspect_renderer_entries<'a>(entries: Vec<(&'a str, &'a str)>) -> Vec<RendererConflict> {
    let prefer_opengl = find_flag_bool(entries.iter().copied(), "DebugGraphicsPreferOpenGL");
    let disable_d3d11 = find_flag_bool(entries.iter().copied(), "DebugGraphicsDisableDirect3D11");
    let prefer_d3d11 = find_flag_bool(entries.iter().copied(), "DebugGraphicsPreferD3D11");
    let prefer_vulkan = find_flag_bool(entries.iter().copied(), "DebugGraphicsPreferVulkan");
    let prefer_d3d11_fl10 = find_flag_bool(entries.iter().copied(), "DebugGraphicsPreferD3D11FL10");

    let mut conflicts = Vec::new();
    if let (Some((og_name, true)), Some((dis_name, true))) = (&prefer_opengl, &disable_d3d11) {
        conflicts.push(RendererConflict {
            kind: RendererRiskKind::OpenGlWithD3D11Disabled,
            flags: vec![og_name.clone(), dis_name.clone()],
            message: format!(
                "Blank white screen hazard: {og_name}=True paired with {dis_name}=True disables Direct3D 11 and forces OpenGL, causing a blank white viewport on Windows."
            ),
            auto_fix: "Auto-override to safe D3D11 (FFlagDebugGraphicsPreferD3D11=True, removing PreferOpenGL and DisableDirect3D11).".into(),
        });
    }
    if let (Some((d3d_name, false)), Some((vk_name, false)), Some((og_name, false))) =
        (&prefer_d3d11, &prefer_vulkan, &prefer_opengl)
    {
        if !matches!(prefer_d3d11_fl10, Some((_, true))) {
            conflicts.push(RendererConflict {
                kind: RendererRiskKind::AllRenderersDisabled,
                flags: vec![d3d_name.clone(), vk_name.clone(), og_name.clone()],
                message: format!(
                    "Blank white screen hazard: all renderers are disabled ({d3d_name}=False, {vk_name}=False, {og_name}=False)."
                ),
                auto_fix: "Auto-override to safe D3D11 (FFlagDebugGraphicsPreferD3D11=True).".into(),
            });
        }
    }
    conflicts
}

/// Detects lethal graphics boot flag combinations that cause blank white viewports on Windows.
pub fn inspect_boot_renderer_risk(flags: &Flags) -> Vec<RendererConflict> {
    let entries: Vec<(&str, &str)> = flags.values().map(|(n, v)| (n.as_str(), v.as_str())).collect();
    inspect_renderer_entries(entries)
}

/// Detects lethal graphics boot flag combinations in an editor/import `(name, value)` list.
pub fn inspect_list_renderer_risk(list: &[(String, String)]) -> Vec<RendererConflict> {
    let entries: Vec<(&str, &str)> = list.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
    inspect_renderer_entries(entries)
}

/// True when the user explicitly selected OpenGL in Muttstrap's renderer setting.
pub fn user_chose_opengl(s: &Settings) -> bool {
    let is_gl = |v: Option<String>| v.is_some_and(|raw| raw.trim().eq_ignore_ascii_case("opengl"));
    is_gl(s.get_field(RS, "preferredRenderer"))
        || is_gl(s.get_field(RS, "renderingMode"))
        || s.get_str("preferredRenderer", "").trim().eq_ignore_ascii_case("opengl")
}

/// Auto-overrides conflicting graphics boot flags back to safe D3D11 (`FFlagDebugGraphicsPreferD3D11 = True`,
/// removing `PreferOpenGL` and `DisableDirect3D11`). Returns warning lines for Console/Editor.
#[allow(dead_code)]
pub fn sanitize_boot_renderer_risk(flags: &mut Flags) -> Vec<String> {
    sanitize_boot_renderer_risk_inner(flags, false)
}

fn sanitize_boot_renderer_risk_inner(flags: &mut Flags, allow_explicit_opengl: bool) -> Vec<String> {
    let conflicts = inspect_boot_renderer_risk(flags);
    if conflicts.is_empty() {
        return Vec::new();
    }
    let mut warnings = Vec::new();
    let mut override_d3d11 = false;
    for c in conflicts {
        if c.kind == RendererRiskKind::OpenGlWithD3D11Disabled && allow_explicit_opengl {
            continue;
        }
        warnings.push(format!("{} {}", c.message, c.auto_fix));
        override_d3d11 = true;
    }
    if override_d3d11 {
        flags.retain(|_, (name, _)| {
            let clean = clean_flag_name(name);
            !clean.eq_ignore_ascii_case("DebugGraphicsPreferOpenGL")
                && !clean.eq_ignore_ascii_case("DebugGraphicsDisableDirect3D11")
                && !clean.eq_ignore_ascii_case("DebugGraphicsPreferD3D11")
        });
        put(flags, "FFlagDebugGraphicsPreferD3D11", T);
    }
    warnings
}

/// The user's list -> flags: values stringified Bloxstrap-style, blanks dropped, canonical prefixes enforced, FPS flags removed.
pub fn build_export(text: &str) -> Flags {
    let mut f = Flags::new();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Ok(Value::Object(m)) = serde_json::from_str::<Value>(text) else { return f };
    let catalog = CatalogLookup::current();
    for (k, v) in m {
        let value = match v {
            Value::String(s) => s,
            Value::Number(n) => n.to_string(),
            Value::Bool(true) => T.into(),
            Value::Bool(false) => F.into(),
            _ => String::new(),
        };
        if value.is_empty() || !looks_like_flag_name(&k) {
            continue;
        }
        let canon = canonicalize_flag_name(&k, Some(&value), Some(&|q| catalog.lookup(q)));
        if !canon.name.is_empty() && !is_fps_flag(&canon.name) {
            put(&mut f, &canon.name, value);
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

/// Computes the final flag set along with any blank-white-screen renderer guard warnings (pure, zero logging).
pub fn compute_with_ffm_checked(
    s: &Settings,
    user_json: &str,
    mods: Option<&crate::mods::ModsSettings>,
    ffm_entries: &[crate::ffm_bridge::FfmFlagEntry],
    ffm_mode: crate::ffm_bridge::FlagMergeMode,
) -> (Flags, Vec<String>) {
    // "Vanilla / No Flags at All" forces a completely empty `{}` (omitting CHANNEL_PIN too).
    if s.switch(settings::VANILLA_NO_FLAGS) {
        return (Flags::new(), Vec::new());
    }
    let mut f = Flags::new();
    if s.switch(settings::MANAGE_FAST_FLAGS) {
        f = build_export(user_json);
        // Auto-execute Flag Presets (global + current game) sit above the editor list, below page toggles
        if !cfg!(test) {
            let catalog = CatalogLookup::current();
            for (k, v) in crate::auto_presets::active_flags() {
                let canon = canonicalize_flag_name(&k, Some(&v), Some(&|q| catalog.lookup(q)));
                if !canon.name.is_empty() && !is_fps_flag(&canon.name) {
                    put(&mut f, &canon.name, v);
                }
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
    let warnings = sanitize_boot_renderer_risk_inner(&mut f, user_chose_opengl(s));
    (f, warnings)
}

pub fn compute_with_ffm(
    s: &Settings,
    user_json: &str,
    mods: Option<&crate::mods::ModsSettings>,
    ffm_entries: &[crate::ffm_bridge::FfmFlagEntry],
    ffm_mode: crate::ffm_bridge::FlagMergeMode,
) -> Flags {
    compute_with_ffm_checked(s, user_json, mods, ffm_entries, ffm_mode).0
}

/// Final set for Roblox plus any renderer-guard warnings.
pub fn compute_checked(s: &Settings, user_json: &str) -> (Flags, Vec<String>) {
    if cfg!(test) {
        compute_with_ffm_checked(s, user_json, None, &[], crate::ffm_bridge::FlagMergeMode::Off)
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
        compute_with_ffm_checked(s, user_json, md.as_ref(), &ffm_entries, ffm_mode)
    }
}

/// Final set for Roblox. Order of precedence: user list < page presets < FFM merge < channel pin.
/// With "Allow Muttstrap to manage Fast Flags" off, only the channel pin is left.
/// With "Vanilla / No Flags at All" on, returns empty `{}` (omitting channel pin too).
pub fn compute(s: &Settings, user_json: &str) -> Flags {
    compute_checked(s, user_json).0
}

/// When `{}` is written while Roblox is already running, reverts live in-memory flags (if Muttstrap is primary)
/// and logs a clear note that static boot FastFlags require restarting Roblox.
pub fn handle_empty_flags_if_running(store: &Settings) {
    if cfg!(test) {
        return;
    }
    if !crate::win::any_running(&[crate::roblox::PLAYER_EXE]) {
        return;
    }
    crate::log::line(
        "Flags",
        "Cleared ClientAppSettings.json to {} while Roblox is running — restart Roblox for static boot flags to fully reset.",
    );
    if !store.switch(settings::PRIMARY_INJECTOR_FFM) {
        match crate::live_flags::revert_live_defaults(store) {
            Ok(n) => crate::log::line("Flags", &format!("Reverted {n} live in-memory FastFlag(s) in running Roblox.")),
            Err(e) => crate::log::line("Flags", &format!("Live FastFlag revert note: {e}")),
        }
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
        assert_eq!(get("FIntSpaced"), Some("1"), "bare numeric flag infers FInt prefix");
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
        let a = keys.iter().position(|k| k == "FFlagalpha").unwrap();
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
        let before = crate::log::thread_log_count();
        let out = compute_with_ffm(&store, "{}", None, &ffm, crate::ffm_bridge::FlagMergeMode::FfmWins);
        assert_eq!(out["FFLAGDEBUGSKYGRAY"].1, "True");
        assert_eq!(crate::log::thread_log_count(), before, "compute_with_ffm must never emit log lines");
    }

    #[test]
    fn all_15_prefixes_normalize_case_insensitively() {
        let cases = [
            ("dfstringMyVal", "DFStringMyVal"),
            ("sfstringMyVal", "SFStringMyVal"),
            ("sdfflagMyVal", "SDFFlagMyVal"),
            ("dffloatMyVal", "DFFloatMyVal"),
            ("sdfintMyVal", "SDFIntMyVal"),
            ("dfflagMyVal", "DFFlagMyVal"),
            ("sfflagMyVal", "SFFlagMyVal"),
            ("fstringMyVal", "FStringMyVal"),
            ("dfintMyVal", "DFIntMyVal"),
            ("sfintMyVal", "SFIntMyVal"),
            ("dflogMyVal", "DFLogMyVal"),
            ("ffloatMyVal", "FFloatMyVal"),
            ("fflagMyVal", "FFlagMyVal"),
            ("fintMyVal", "FIntMyVal"),
            ("flogMyVal", "FLogMyVal"),
            ("dflagMyVal", "DFFlagMyVal"),
            ("fflagdebugskygray", "FFlagDebugSkyGray"),
        ];
        assert_eq!(VALID_FLAG_PREFIXES.len(), 15);
        for (raw, expected) in cases {
            assert_eq!(normalize_flag_name(raw), expected, "failed normalizing {raw}");
            assert!(has_valid_prefix(expected), "{expected} must have valid prefix");
            assert_eq!(clean_flag_name(raw).to_ascii_lowercase(), clean_flag_name(expected).to_ascii_lowercase());
        }
    }

    #[test]
    fn bare_and_lowercase_debugskygray_work_without_gray_sky_toggle() {
        let (s, p) = settings_with(json!({
            "forceLiveClientChannelEnabled": false,
            FFS: { "FFSEnableGraySkyToggle": false }
        }));
        // Bare unprefixed DebugSkyGray -> resolved from catalog to FFlagDebugSkyGray
        let bare = compute(&s, r#"{"DebugSkyGray": "True"}"#);
        assert_eq!(bare.get("FFLAGDEBUGSKYGRAY").map(|(k, v)| (k.as_str(), v.as_str())), Some(("FFlagDebugSkyGray", "True")));

        // Wrong-case prefixed fflagdebugskygray -> normalized to FFlagDebugSkyGray
        let lower = compute(&s, r#"{"fflagdebugskygray": "True"}"#);
        assert_eq!(lower.get("FFLAGDEBUGSKYGRAY").map(|(k, v)| (k.as_str(), v.as_str())), Some(("FFlagDebugSkyGray", "True")));

        // Unknown bare flags infer prefix from value
        let inferred = compute(
            &s,
            r#"{"CustomBool": "True", "CustomInt": "42", "CustomFloat": "1.25", "CustomText": "hello"}"#,
        );
        assert_eq!(inferred.get("FFLAGCUSTOMBOOL").map(|(k, v)| (k.as_str(), v.as_str())), Some(("FFlagCustomBool", "True")));
        assert_eq!(inferred.get("FINTCUSTOMINT").map(|(k, v)| (k.as_str(), v.as_str())), Some(("FIntCustomInt", "42")));
        assert_eq!(inferred.get("FFLOATCUSTOMFLOAT").map(|(k, v)| (k.as_str(), v.as_str())), Some(("FFloatCustomFloat", "1.25")));
        assert_eq!(inferred.get("FSTRINGCUSTOMTEXT").map(|(k, v)| (k.as_str(), v.as_str())), Some(("FStringCustomText", "hello")));

        let c_bool = canonicalize_flag_name("CustomBool", Some("True"), None);
        assert!(matches!(c_bool.change, PrefixChange::InferredFromValue { prefix: "FFlag", .. }));
        let c_cat = canonicalize_flag_name("DebugSkyGray", Some("True"), Some(&default_catalog_lookup));
        assert!(matches!(c_cat.change, PrefixChange::ResolvedFromCatalog { .. }));
        assert_eq!(c_cat.name, "FFlagDebugSkyGray");

        fs::remove_file(p).ok();
    }

    #[test]
    fn final_boss_m1_renderer_guard_overrides_to_safe_d3d11() {
        let (s, p) = settings_with(json!({ "forceLiveClientChannelEnabled": false }));
        // Exact renderer flags from `final boss m1.json` lines 193-196
        let final_boss_m1_renderer = r#"{
            "FFlagDebugGraphicsPreferD3D11": "False",
            "FFlagDebugGraphicsPreferVulkan": "False",
            "FFlagDebugGraphicsPreferOpenGL": "True",
            "FFlagDebugGraphicsDisableDirect3D11": "True",
            "FFlagDebugApplyHSRForTransparentMesh": "True"
        }"#;
        let raw_export = build_export(final_boss_m1_renderer);
        let conflicts = inspect_boot_renderer_risk(&raw_export);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].kind, RendererRiskKind::OpenGlWithD3D11Disabled);

        let mut direct_san = raw_export.clone();
        let direct_warns = sanitize_boot_renderer_risk(&mut direct_san);
        assert_eq!(direct_warns.len(), 1);
        assert_eq!(direct_san.get("FFLAGDEBUGGRAPHICSPREFERD3D11").map(|(_, v)| v.as_str()), Some("True"));
        assert!(!direct_san.contains_key("FFLAGDEBUGGRAPHICSPREFEROPENGL"));
        assert!(!direct_san.contains_key("FFLAGDEBUGGRAPHICSDISABLEDIRECT3D11"));

        let (safe, warnings) = compute_checked(&s, final_boss_m1_renderer);
        assert_eq!(warnings.len(), 1);
        assert_eq!(safe.get("FFLAGDEBUGGRAPHICSPREFERD3D11").map(|(_, v)| v.as_str()), Some("True"));
        assert!(!safe.contains_key("FFLAGDEBUGGRAPHICSPREFEROPENGL"));
        assert!(!safe.contains_key("FFLAGDEBUGGRAPHICSDISABLEDIRECT3D11"));
        assert_eq!(safe.get("FFLAGDEBUGAPPLYHSRFORTRANSPARENTMESH").map(|(_, v)| v.as_str()), Some("True"));

        // All 3 renderers disabled -> also auto-overridden to safe D3D11
        let all_off = r#"{
            "FFlagDebugGraphicsPreferD3D11": "False",
            "FFlagDebugGraphicsPreferVulkan": "False",
            "FFlagDebugGraphicsPreferOpenGL": "False"
        }"#;
        let (safe_all_off, warn_all_off) = compute_checked(&s, all_off);
        assert_eq!(warn_all_off.len(), 1);
        assert_eq!(safe_all_off.get("FFLAGDEBUGGRAPHICSPREFERD3D11").map(|(_, v)| v.as_str()), Some("True"));

        // Explicit OpenGL choice in Muttstrap renderer setting is respected
        let (s_gl, p_gl) = settings_with(json!({
            "forceLiveClientChannelEnabled": false,
            RS: { "preferredRenderer": "OpenGL" }
        }));
        let (gl_kept, gl_warns) = compute_checked(&s_gl, final_boss_m1_renderer);
        assert!(gl_warns.is_empty());
        assert_eq!(gl_kept.get("FFLAGDEBUGGRAPHICSPREFEROPENGL").map(|(_, v)| v.as_str()), Some("True"));

        fs::remove_file(p).ok();
        fs::remove_file(p_gl).ok();
    }

    #[test]
    fn vanilla_no_flags_omits_channel_pin_and_writes_empty_object_over_stale_targets() {
        let (s, p) = settings_with(json!({
            "allowManageFastFlags": true,
            "forceLiveClientChannelEnabled": true,
            "vanillaNoFlagsLaunch": true,
            "fpsCounter": true
        }));
        let computed = compute(&s, r#"{"FFlagDebugSkyGray":"True"}"#);
        assert!(computed.is_empty(), "VANILLA_NO_FLAGS must resolve to 0 flags (omitting CHANNEL_PIN too)");
        let bytes = to_json(&computed);
        assert_eq!(bytes, b"{}");

        let out = std::env::temp_dir()
            .join(format!("muttstrap-vanilla-{}", std::process::id()))
            .join("ClientAppSettings.json");
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        fs::write(&out, r#"{"StaleFlag":"True"}"#).unwrap();

        assert_eq!(write_targets_verified(std::slice::from_ref(&out), &bytes).unwrap(), 1);
        assert_eq!(fs::read_to_string(&out).unwrap(), "{}");

        fs::remove_dir_all(out.parent().unwrap()).ok();
        fs::remove_file(p).ok();
    }

    #[test]
    fn normalize_flag_name_2000_times_on_16k_catalog_completes_in_o1_time() {
        struct StateGuard(Option<crate::known_flags::KnownSet>);
        impl Drop for StateGuard {
            fn drop(&mut self) {
                crate::known_flags::set_for_test(self.0.take());
            }
        }

        let mut names: Vec<String> = (0..16_000).map(|i| format!("FFlagBenchKnownFlag{i:05}")).collect();
        names.push("FFlagDebugSkyGray".into());
        let prev = crate::known_flags::set_for_test(Some(crate::known_flags::KnownSet::from_names(names)));
        let _guard = StateGuard(prev);

        assert_eq!(normalize_flag_name("fflagdebugskygray"), "FFlagDebugSkyGray");
        assert_eq!(normalize_flag_name("DebugSkyGray"), "FFlagDebugSkyGray");
        assert_eq!(normalize_flag_name("fflagbenchknownflag04321"), "FFlagBenchKnownFlag04321");
        assert_eq!(normalize_flag_name("BenchKnownFlag04321"), "FFlagBenchKnownFlag04321");
        assert_eq!(normalize_flag_name("DFFlagBenchKnownFlag04321"), "DFFlagBenchKnownFlag04321");

        let started = std::time::Instant::now();
        for i in 0..2_000 {
            let idx = (i * 13) % 16_000;
            let raw = if i % 2 == 0 {
                format!("fflagbenchknownflag{idx:05}")
            } else {
                format!("BenchKnownFlag{idx:05}")
            };
            assert_eq!(normalize_flag_name(&raw), format!("FFlagBenchKnownFlag{idx:05}"));
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "2,000 normalize_flag_name calls took {:?}",
            started.elapsed()
        );
    }
}
