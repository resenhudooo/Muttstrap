//! 7-tab Windows Optimizer engine + Disk Cleanup + Ping Shield (`--optimizer`, `--ping-shield`).
//! Data-driven tweak catalog with strict `HKCU\`/`HKLM\` whitelist, snapshot-once baseline
//! preservation, immediate registry read-back verification, and exact restore.
//!
//! Strict exclusions: NEVER modifies Windows Defender, Windows Firewall, or Windows Update;
//! NEVER uses PowerShell `-EncodedCommand` obfuscation; zero paywall/tier locks.
use crate::gpu::{self, NvidiaNipOptions};
use crate::log;
use crate::settings::{self, Settings};
use crate::win::elevation::{self, RegSnapshotValue, RegWriteValue};
use crate::window_tiler::{self, TileLayout};
use crate::{AppWindow, CleanupItem, OptimizerState, TweakItem, TweakPair};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

const LOG_CAT: &str = "Optimizer";
const ULTIMATE_PLAN_GUID: &str = "e9a42b02-d5df-448d-aa00-03f14749eb61";
const HIGH_PERF_PLAN_GUID: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";
const POWER_REG_PATH: &str = r"HKLM\SYSTEM\CurrentControlSet\Control\Power";
const QOS_REG_PATH: &str = r"HKLM\SYSTEM\CurrentControlSet\Services\Tcpip\QoS";
const QOS_VALUE_NAME: &str = "Do not use NLA";

#[cfg(test)]
const TAB_NAMES: [&str; 7] = [
    "Gaming",
    "Performance",
    "Power Management",
    "User Experience",
    "Security and Privacy",
    "Ping Shield",
    "Disk Cleanup",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegConstValue {
    Dword(u32),
    Sz(&'static str),
}

impl RegConstValue {
    pub fn to_write_value(self) -> RegWriteValue {
        match self {
            Self::Dword(d) => RegWriteValue::Dword(d),
            Self::Sz(s) => RegWriteValue::Sz(s.to_owned()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegSpec {
    pub path: &'static str,
    pub name: &'static str,
    pub value: RegConstValue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtraAction {
    None,
    Plan,
    Usb,
    Hib,
    Net,
    Qos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RiskLevel {
    Safe,
    Moderate,
}

impl RiskLevel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Safe => "Safe",
            Self::Moderate => "Moderate",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TweakDef {
    pub id: &'static str,
    pub tab: u8,
    pub group: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub reg: &'static [RegSpec],
    pub services: &'static [&'static str],
    pub tasks: &'static [&'static str],
    pub extra: ExtraAction,
    pub risk: RiskLevel,
    pub admin: bool,
    pub recommended: bool,
    pub needs_restart: bool,
    pub restore_point: bool,
}

/// Complete data-driven catalog of 23 Windows optimizations (tabs 0..=5).
/// Zero Windows Defender, Windows Firewall, Windows Update, or network-desync tweaks.
pub const TWEAKS: &[TweakDef] = &[
    // ---- Tab 0: Gaming (6) ----
    TweakDef {
        id: "GameMode",
        tab: 0,
        group: "Gaming",
        title: "Windows Game Mode",
        description: "Lets Windows prioritize games while they are running.",
        reg: &[
            RegSpec { path: r"HKCU\Software\Microsoft\GameBar", name: "AllowAutoGameMode", value: RegConstValue::Dword(1) },
            RegSpec { path: r"HKCU\Software\Microsoft\GameBar", name: "AutoGameModeEnabled", value: RegConstValue::Dword(1) },
        ],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Safe,
        admin: false,
        recommended: true,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "GameBar",
        tab: 0,
        group: "Gaming",
        title: "Xbox Game Bar",
        description: "Controls Xbox Game Bar and its startup panel.",
        reg: &[
            RegSpec {
                path: r"HKCU\Software\Microsoft\Windows\CurrentVersion\GameDVR",
                name: "AppCaptureEnabled",
                value: RegConstValue::Dword(0),
            },
            RegSpec { path: r"HKCU\System\GameConfigStore", name: "GameDVR_Enabled", value: RegConstValue::Dword(0) },
        ],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Safe,
        admin: false,
        recommended: false,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "BackgroundRecording",
        tab: 0,
        group: "Gaming",
        title: "Background Recording",
        description: "Controls Game DVR capture and historical recording.",
        reg: &[
            RegSpec {
                path: r"HKCU\Software\Microsoft\Windows\CurrentVersion\GameDVR",
                name: "HistoricalCaptureEnabled",
                value: RegConstValue::Dword(0),
            },
            RegSpec {
                path: r"HKLM\SOFTWARE\Policies\Microsoft\Windows\GameDVR",
                name: "AllowGameDVR",
                value: RegConstValue::Dword(0),
            },
        ],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Moderate,
        admin: true,
        recommended: true,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "MouseAcceleration",
        tab: 0,
        group: "Gaming",
        title: "Mouse Acceleration",
        description: "Controls Windows enhanced pointer acceleration values.",
        reg: &[
            RegSpec { path: r"HKCU\Control Panel\Mouse", name: "MouseSpeed", value: RegConstValue::Sz("0") },
            RegSpec { path: r"HKCU\Control Panel\Mouse", name: "MouseThreshold1", value: RegConstValue::Sz("0") },
            RegSpec { path: r"HKCU\Control Panel\Mouse", name: "MouseThreshold2", value: RegConstValue::Sz("0") },
        ],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Safe,
        admin: false,
        recommended: false,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "FullscreenOptimizations",
        tab: 0,
        group: "Gaming",
        title: "Fullscreen Optimizations",
        description: "Controls Windows fullscreen optimization behavior for games.",
        reg: &[
            RegSpec { path: r"HKCU\System\GameConfigStore", name: "GameDVR_FSEBehaviorMode", value: RegConstValue::Dword(2) },
            RegSpec {
                path: r"HKCU\System\GameConfigStore",
                name: "GameDVR_HonorUserFSEBehaviorMode",
                value: RegConstValue::Dword(1),
            },
            RegSpec { path: r"HKCU\System\GameConfigStore", name: "GameDVR_FSEBehavior", value: RegConstValue::Dword(2) },
            RegSpec {
                path: r"HKCU\System\GameConfigStore",
                name: "GameDVR_DXGIHonorFSEWindowsCompatible",
                value: RegConstValue::Dword(1),
            },
        ],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Safe,
        admin: false,
        recommended: true,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "HardwareAcceleratedGpuScheduling",
        tab: 0,
        group: "Gaming",
        title: "Hardware-Accelerated GPU Scheduling",
        description: "Controls Windows hardware GPU scheduling (restart required).",
        reg: &[RegSpec {
            path: r"HKLM\SYSTEM\CurrentControlSet\Control\GraphicsDrivers",
            name: "HwSchMode",
            value: RegConstValue::Dword(2),
        }],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Moderate,
        admin: true,
        recommended: true,
        needs_restart: true,
        restore_point: false,
    },
    // ---- Tab 1: Performance (3) ----
    TweakDef {
        id: "DisableBackgroundApps",
        tab: 1,
        group: "Performance",
        title: "Disable Background Apps",
        description: "Prevents background store apps from consuming CPU and RAM while playing.",
        reg: &[RegSpec {
            path: r"HKCU\Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications",
            name: "GlobalUserDisabled",
            value: RegConstValue::Dword(1),
        }],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Safe,
        admin: false,
        recommended: false,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "ProcessPriority",
        tab: 1,
        group: "Performance",
        title: "Process Priority",
        description: "Tunes Win32PrioritySeparation (0x26) for responsive foreground game quanta.",
        reg: &[RegSpec {
            path: r"HKLM\SYSTEM\CurrentControlSet\Control\PriorityControl",
            name: "Win32PrioritySeparation",
            value: RegConstValue::Dword(0x26),
        }],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Moderate,
        admin: true,
        recommended: false,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "OptimizeMultimediaScheduler",
        tab: 1,
        group: "Performance",
        title: "Optimize Multimedia Scheduler",
        description: "Disables MMCSS network throttling and prioritizes the Games scheduling profile.",
        reg: &[
            RegSpec {
                path: r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile",
                name: "NetworkThrottlingIndex",
                value: RegConstValue::Dword(0xffff_ffff),
            },
            RegSpec {
                path: r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile",
                name: "SystemResponsiveness",
                value: RegConstValue::Dword(0),
            },
            RegSpec {
                path: r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile\Tasks\Games",
                name: "GPU Priority",
                value: RegConstValue::Dword(8),
            },
            RegSpec {
                path: r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile\Tasks\Games",
                name: "Priority",
                value: RegConstValue::Dword(6),
            },
            RegSpec {
                path: r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Multimedia\SystemProfile\Tasks\Games",
                name: "Scheduling Category",
                value: RegConstValue::Sz("High"),
            },
        ],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Moderate,
        admin: true,
        recommended: true,
        needs_restart: false,
        restore_point: false,
    },
    // ---- Tab 2: Power Management (4) ----
    TweakDef {
        id: "PerformancePowerPlan",
        tab: 2,
        group: "Power Management",
        title: "Performance Power Plan",
        description: "Activates Ultimate Performance (or High Performance) power plan and remembers previous scheme.",
        reg: &[],
        services: &[],
        tasks: &[],
        extra: ExtraAction::Plan,
        risk: RiskLevel::Moderate,
        admin: true,
        recommended: true,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "DisablePowerSaving",
        tab: 2,
        group: "Power Management",
        title: "Disable Power Throttling",
        description: "Turns off Windows PowerThrottlingOff CPU throttling for steadier frame pacing.",
        reg: &[RegSpec {
            path: r"HKLM\SYSTEM\CurrentControlSet\Control\Power\PowerThrottling",
            name: "PowerThrottlingOff",
            value: RegConstValue::Dword(1),
        }],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Moderate,
        admin: true,
        recommended: false,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "DisableUSBPowerSaving",
        tab: 2,
        group: "Power Management",
        title: "Disable USB Power Saving",
        description: "Disables MSPower_DeviceEnable selective suspend on USB root hubs.",
        reg: &[],
        services: &[],
        tasks: &[],
        extra: ExtraAction::Usb,
        risk: RiskLevel::Moderate,
        admin: true,
        recommended: false,
        needs_restart: false,
        restore_point: true,
    },
    TweakDef {
        id: "DisableHibernateAndFastStartup",
        tab: 2,
        group: "Power Management",
        title: "Disable Hibernate & Fast Startup",
        description: "Snapshots HibernateEnabled and runs powercfg /h off for clean cold boots.",
        reg: &[],
        services: &[],
        tasks: &[],
        extra: ExtraAction::Hib,
        risk: RiskLevel::Moderate,
        admin: true,
        recommended: false,
        needs_restart: false,
        restore_point: false,
    },
    // ---- Tab 3: User Experience (4) ----
    TweakDef {
        id: "DisableAccessibilityKeyboardHotkeys",
        tab: 3,
        group: "User Experience",
        title: "Disable Accessibility Keyboard Hotkeys",
        description: "Stops StickyKeys, FilterKeys, and ToggleKeys popups when tapping Shift in games.",
        reg: &[
            RegSpec { path: r"HKCU\Control Panel\Accessibility\StickyKeys", name: "Flags", value: RegConstValue::Sz("506") },
            RegSpec {
                path: r"HKCU\Control Panel\Accessibility\Keyboard Response",
                name: "Flags",
                value: RegConstValue::Sz("122"),
            },
            RegSpec { path: r"HKCU\Control Panel\Accessibility\ToggleKeys", name: "Flags", value: RegConstValue::Sz("58") },
        ],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Safe,
        admin: false,
        recommended: false,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "SpeedUpExplorerAndMenus",
        tab: 3,
        group: "User Experience",
        title: "Speed Up Explorer & Menus",
        description: "Sets MenuShowDelay and Explorer startup delay to 0 ms.",
        reg: &[
            RegSpec { path: r"HKCU\Control Panel\Desktop", name: "MenuShowDelay", value: RegConstValue::Sz("0") },
            RegSpec {
                path: r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Serialize",
                name: "StartupDelayInMSec",
                value: RegConstValue::Dword(0),
            },
        ],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Safe,
        admin: false,
        recommended: false,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "DisableVisualEffects",
        tab: 3,
        group: "User Experience",
        title: "Disable Visual Effects",
        description: "Turns off taskbar animations, listview shadows, and shell transparency.",
        reg: &[
            RegSpec {
                path: r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced",
                name: "TaskbarAnimations",
                value: RegConstValue::Dword(0),
            },
            RegSpec {
                path: r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced",
                name: "ListviewShadow",
                value: RegConstValue::Dword(0),
            },
            RegSpec {
                path: r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
                name: "EnableTransparency",
                value: RegConstValue::Dword(0),
            },
        ],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Safe,
        admin: false,
        recommended: false,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "DisableStartMenuWebSearch",
        tab: 3,
        group: "User Experience",
        title: "Disable Start Menu Web Search",
        description: "Disables web search box suggestions in the Windows Start Menu.",
        reg: &[RegSpec {
            path: r"HKCU\Software\Policies\Microsoft\Windows\Explorer",
            name: "DisableSearchBoxSuggestions",
            value: RegConstValue::Dword(1),
        }],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Safe,
        admin: false,
        recommended: false,
        needs_restart: false,
        restore_point: false,
    },
    // ---- Tab 4: Security and Privacy (4 — Telemetry/Ads ONLY) ----
    TweakDef {
        id: "DisableAdvertisingAndSuggestions",
        tab: 4,
        group: "Security and Privacy",
        title: "Disable Advertising & Suggestions",
        description: "Turns off Windows Advertising ID and silent suggested app installs.",
        reg: &[
            RegSpec {
                path: r"HKCU\Software\Microsoft\Windows\CurrentVersion\AdvertisingInfo",
                name: "Enabled",
                value: RegConstValue::Dword(0),
            },
            RegSpec {
                path: r"HKCU\Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager",
                name: "SilentInstalledAppsEnabled",
                value: RegConstValue::Dword(0),
            },
        ],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Safe,
        admin: false,
        recommended: false,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "DisableActivityHistory",
        tab: 4,
        group: "Security and Privacy",
        title: "Disable Activity History",
        description: "Disables Windows timeline activity feed publishing and cloud upload.",
        reg: &[
            RegSpec {
                path: r"HKLM\SOFTWARE\Policies\Microsoft\Windows\System",
                name: "PublishUserActivities",
                value: RegConstValue::Dword(0),
            },
            RegSpec {
                path: r"HKLM\SOFTWARE\Policies\Microsoft\Windows\System",
                name: "EnableActivityFeed",
                value: RegConstValue::Dword(0),
            },
            RegSpec {
                path: r"HKLM\SOFTWARE\Policies\Microsoft\Windows\System",
                name: "UploadUserActivities",
                value: RegConstValue::Dword(0),
            },
        ],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Moderate,
        admin: true,
        recommended: false,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "DisableContentDeliveryManager",
        tab: 4,
        group: "Security and Privacy",
        title: "Disable Content Delivery",
        description: "Stops Windows Content Delivery Manager tips and promotional tile pushes.",
        reg: &[
            RegSpec {
                path: r"HKCU\Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager",
                name: "ContentDeliveryAllowed",
                value: RegConstValue::Dword(0),
            },
            RegSpec {
                path: r"HKCU\Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager",
                name: "SubscribedContent-338388Enabled",
                value: RegConstValue::Dword(0),
            },
            RegSpec {
                path: r"HKCU\Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager",
                name: "SubscribedContent-338389Enabled",
                value: RegConstValue::Dword(0),
            },
            RegSpec {
                path: r"HKCU\Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager",
                name: "SubscribedContent-353698Enabled",
                value: RegConstValue::Dword(0),
            },
        ],
        services: &[],
        tasks: &[],
        extra: ExtraAction::None,
        risk: RiskLevel::Safe,
        admin: false,
        recommended: false,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "DisableTelemetry",
        tab: 4,
        group: "Security and Privacy",
        title: "Disable Windows Telemetry",
        description: "Sets AllowTelemetry=0 and disables DiagTrack, dmwappushservice, and CEIP tasks.",
        reg: &[RegSpec {
            path: r"HKLM\SOFTWARE\Policies\Microsoft\Windows\DataCollection",
            name: "AllowTelemetry",
            value: RegConstValue::Dword(0),
        }],
        services: &["DiagTrack", "dmwappushservice"],
        tasks: &[
            r"\Microsoft\Windows\Application Experience\Microsoft Compatibility Appraiser",
            r"\Microsoft\Windows\Customer Experience Improvement Program\Consolidator",
            r"\Microsoft\Windows\Customer Experience Improvement Program\UsbCeip",
        ],
        extra: ExtraAction::None,
        risk: RiskLevel::Moderate,
        admin: true,
        recommended: false,
        needs_restart: false,
        restore_point: true,
    },
    // ---- Tab 5: Ping Shield (2 — Safe Network Stack Only, Unlocked) ----
    TweakDef {
        id: "PingTcp",
        tab: 5,
        group: "Ping Shield",
        title: "TCP Low-Latency (Nagle Off)",
        description: "Sets TcpAckFrequency=1 and TCPNoDelay=1 on the active default-route network adapter.",
        reg: &[],
        services: &[],
        tasks: &[],
        extra: ExtraAction::Net,
        risk: RiskLevel::Moderate,
        admin: true,
        recommended: true,
        needs_restart: false,
        restore_point: false,
    },
    TweakDef {
        id: "PingQos",
        tab: 5,
        group: "Ping Shield",
        title: "Active DSCP 46 QoS Policy",
        description: "Prioritizes RobloxPlayerBeta.exe packets (DSCP 46 ActiveStore, resets on reboot).",
        reg: &[],
        services: &[],
        tasks: &[],
        extra: ExtraAction::Qos,
        risk: RiskLevel::Moderate,
        admin: true,
        recommended: true,
        needs_restart: false,
        restore_point: false,
    },
];

pub fn find_tweak(id: &str) -> Option<&'static TweakDef> {
    TWEAKS.iter().find(|t| t.id.eq_ignore_ascii_case(id))
}

// ---- Snapshot State File (`%APPDATA%\Muttstrap\optimizer-state.json`) ----

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskState {
    Missing,
    Disabled,
    Enabled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsbDeviceSnapshot {
    pub instance_name: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetSnapshot {
    pub adapter_guid: String,
    pub reg_values: Vec<RegSnapshotValue>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureSnapshot {
    #[serde(default)]
    pub reg_values: Vec<RegSnapshotValue>,
    #[serde(default)]
    pub services: BTreeMap<String, Option<u32>>,
    #[serde(default)]
    pub tasks: BTreeMap<String, TaskState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hib_enabled: Option<RegSnapshotValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_plan: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usb_devices: Vec<UsbDeviceSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<NetSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qos_nla: Option<RegSnapshotValue>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptimizerStateFile {
    pub version: u32,
    pub restore_point_done: bool,
    pub features: BTreeMap<String, FeatureSnapshot>,
}

impl Default for OptimizerStateFile {
    fn default() -> Self {
        Self { version: 1, restore_point_done: false, features: BTreeMap::new() }
    }
}

pub fn state_path() -> PathBuf {
    settings::app_dir().join("optimizer-state.json")
}

fn helper_error_path() -> PathBuf {
    settings::app_dir().join("helper-last-error.txt")
}

pub fn clear_helper_error() {
    let _ = fs::remove_file(helper_error_path());
}

pub fn write_helper_error(msg: &str) {
    let _ = settings::write_atomic(&helper_error_path(), msg.as_bytes());
}

pub fn read_and_clear_helper_error() -> Option<String> {
    let p = helper_error_path();
    let txt = fs::read_to_string(&p).ok()?;
    let _ = fs::remove_file(&p);
    let trimmed = txt.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Loads `optimizer-state.json`. Missing -> empty default. Existing & corrupt -> `Err` (never overwritten).
pub fn load_state(path: &Path) -> Result<OptimizerStateFile, String> {
    if !path.exists() {
        return Ok(OptimizerStateFile::default());
    }
    let bytes = fs::read(path).map_err(|e| format!("Could not read optimizer-state.json: {e}"))?;
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let state: OptimizerStateFile = serde_json::from_slice(body)
        .map_err(|_| "optimizer-state.json is unreadable; refusing to overwrite baseline".to_owned())?;
    if state.version == 0 {
        return Err("optimizer-state.json has invalid version 0; refusing to overwrite baseline".into());
    }
    Ok(state)
}

fn save_state(path: &Path, state: &OptimizerStateFile) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
    settings::write_atomic(path, &bytes).map_err(|e| format!("Could not save optimizer-state.json: {e}"))
}

// ---- System Backend Trait (real Win32 + deterministic Mock in unit tests) ----

pub trait OptimizerBackend {
    fn read_reg(&self, path: &str, name: &str) -> Result<RegSnapshotValue, String>;
    fn write_reg(&self, path: &str, name: &str, val: &RegWriteValue) -> Result<(), String>;
    fn restore_reg(&self, snap: &RegSnapshotValue) -> Result<(), String>;
    fn read_service_start(&self, service: &str) -> Result<Option<u32>, String>;
    fn set_service_start(&self, service: &str, start_mode: &str) -> Result<(), String>;
    fn query_task(&self, task_path: &str) -> Result<TaskState, String>;
    fn set_task_enabled(&self, task_path: &str, enabled: bool) -> Result<(), String>;
    fn create_restore_point(&self) -> Result<(), String>;
    fn get_active_power_plan(&self) -> Result<String, String>;
    fn activate_performance_plan(&self) -> Result<Option<String>, String>;
    fn restore_power_plan(&self, prev_plan: &str, new_plan: Option<&str>) -> Result<(), String>;
    fn snapshot_usb_power(&self) -> Result<Vec<UsbDeviceSnapshot>, String>;
    fn disable_usb_power(&self) -> Result<(), String>;
    fn restore_usb_power(&self, devices: &[UsbDeviceSnapshot]) -> Result<(), String>;
    fn set_hibernate(&self, enabled: bool) -> Result<(), String>;
    fn default_adapter_guid(&self) -> Result<String, String>;
    fn set_qos_policy(&self, on: bool) -> Result<(), String>;
}

pub struct Win32OptimizerBackend;

fn service_start_mode_from_dword(start: u32) -> &'static str {
    match start {
        0 => "boot",
        1 => "system",
        2 => "auto",
        3 => "demand",
        _ => "disabled",
    }
}

/// Extracts a 36-char UUID (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`) from `powercfg` output.
pub fn extract_guid(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.len() < 36 {
        return None;
    }
    for i in 0..=bytes.len() - 36 {
        let s = &text[i..i + 36];
        let ok = s.as_bytes().iter().enumerate().all(|(idx, &b)| match idx {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        });
        if ok {
            return Some(s.to_ascii_lowercase());
        }
    }
    None
}

fn is_valid_braced_guid(s: &str) -> bool {
    let trimmed = s.trim();
    trimmed.len() == 38
        && trimmed.starts_with('{')
        && trimmed.ends_with('}')
        && extract_guid(&trimmed[1..37]).is_some()
}

fn run_ps_plain(script: &str) -> Result<(i32, String, String), String> {
    // Plain PowerShell command only — NEVER uses -EncodedCommand.
    elevation::run_hidden("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", script])
}

impl OptimizerBackend for Win32OptimizerBackend {
    fn read_reg(&self, path: &str, name: &str) -> Result<RegSnapshotValue, String> {
        elevation::reg_read_value(path, name)
    }

    fn write_reg(&self, path: &str, name: &str, val: &RegWriteValue) -> Result<(), String> {
        elevation::reg_write_and_verify(path, name, val)
    }

    fn restore_reg(&self, snap: &RegSnapshotValue) -> Result<(), String> {
        elevation::reg_restore_value(snap)
    }

    fn read_service_start(&self, service: &str) -> Result<Option<u32>, String> {
        let path = format!(r"HKLM\SYSTEM\CurrentControlSet\Services\{service}");
        let snap = elevation::reg_read_value(&path, "Start")?;
        Ok(if snap.existed { snap.dword } else { None })
    }

    fn set_service_start(&self, service: &str, start_mode: &str) -> Result<(), String> {
        let (code, _, stderr) = elevation::run_hidden("sc.exe", &["config", service, "start=", start_mode])?;
        if code == 0 {
            Ok(())
        } else {
            Err(format!("sc.exe config {service} start= {start_mode} failed (exit {code}): {}", stderr.trim()))
        }
    }

    fn query_task(&self, task_path: &str) -> Result<TaskState, String> {
        let (code, stdout, _) = elevation::run_hidden("schtasks.exe", &["/Query", "/TN", task_path, "/XML"])?;
        if code != 0 {
            return Ok(TaskState::Missing);
        }
        let lower = stdout.to_ascii_lowercase();
        if lower.contains("<enabled>false</enabled>") {
            Ok(TaskState::Disabled)
        } else {
            Ok(TaskState::Enabled)
        }
    }

    fn set_task_enabled(&self, task_path: &str, enabled: bool) -> Result<(), String> {
        let flag = if enabled { "/Enable" } else { "/Disable" };
        let (code, _, stderr) = elevation::run_hidden("schtasks.exe", &["/Change", "/TN", task_path, flag])?;
        if code == 0 {
            Ok(())
        } else {
            Err(format!("schtasks /Change /TN {task_path} {flag} failed (exit {code}): {}", stderr.trim()))
        }
    }

    fn create_restore_point(&self) -> Result<(), String> {
        let script = "Enable-ComputerRestore -Drive ($env:SystemDrive + '\\') -ErrorAction SilentlyContinue; \
                      Checkpoint-Computer -Description 'Muttstrap Optimizer' -RestorePointType 'MODIFY_SETTINGS' -ErrorAction Stop";
        let (code, _, stderr) = run_ps_plain(script)?;
        if code == 0 {
            Ok(())
        } else {
            Err(format!("Windows could not create a restore point: {}", stderr.trim()))
        }
    }

    fn get_active_power_plan(&self) -> Result<String, String> {
        let (code, stdout, stderr) = elevation::run_hidden("powercfg.exe", &["/getactivescheme"])?;
        if code != 0 {
            return Err(format!("powercfg /getactivescheme failed (exit {code}): {}", stderr.trim()));
        }
        extract_guid(&stdout).ok_or_else(|| format!("Could not parse active power plan GUID from: {}", stdout.trim()))
    }

    fn activate_performance_plan(&self) -> Result<Option<String>, String> {
        // Prefer duplicating Ultimate Performance; fall back to built-in High Performance.
        if let Ok((0, stdout, _)) = elevation::run_hidden("powercfg.exe", &["/duplicatescheme", ULTIMATE_PLAN_GUID]) {
            if let Some(new_guid) = extract_guid(&stdout) {
                let (code, _, stderr) = elevation::run_hidden("powercfg.exe", &["/setactive", &new_guid])?;
                if code == 0 {
                    return Ok(Some(new_guid));
                }
                return Err(format!("powercfg /setactive {new_guid} failed (exit {code}): {}", stderr.trim()));
            }
        }
        let (code, _, stderr) = elevation::run_hidden("powercfg.exe", &["/setactive", HIGH_PERF_PLAN_GUID])?;
        if code == 0 {
            Ok(None)
        } else {
            Err(format!("powercfg /setactive High Performance failed (exit {code}): {}", stderr.trim()))
        }
    }

    fn restore_power_plan(&self, prev_plan: &str, new_plan: Option<&str>) -> Result<(), String> {
        let (code, _, stderr) = elevation::run_hidden("powercfg.exe", &["/setactive", prev_plan])?;
        if code != 0 {
            return Err(format!("powercfg /setactive {prev_plan} failed (exit {code}): {}", stderr.trim()));
        }
        if let Some(dup) = new_plan {
            if !dup.eq_ignore_ascii_case(prev_plan) {
                let _ = elevation::run_hidden("powercfg.exe", &["/delete", dup]);
            }
        }
        Ok(())
    }

    fn snapshot_usb_power(&self) -> Result<Vec<UsbDeviceSnapshot>, String> {
        let script = "Get-CimInstance -Namespace root/wmi -ClassName MSPower_DeviceEnable -ErrorAction Stop | \
                      Where-Object { $_.InstanceName -like '*USB*' } | \
                      ForEach-Object { '{0}|{1}' -f $_.InstanceName, [int]$_.Enable }";
        let (code, stdout, stderr) = run_ps_plain(script)?;
        if code != 0 {
            return Err(format!("Could not snapshot USB power state: {}", stderr.trim()));
        }
        let mut out = Vec::new();
        for line in stdout.lines() {
            if let Some((name, flag)) = line.trim().rsplit_once('|') {
                if !name.is_empty() {
                    out.push(UsbDeviceSnapshot { instance_name: name.to_owned(), enabled: flag.trim() == "1" });
                }
            }
        }
        Ok(out)
    }

    fn disable_usb_power(&self) -> Result<(), String> {
        let script = "Get-CimInstance -Namespace root/wmi -ClassName MSPower_DeviceEnable -ErrorAction Stop | \
                      Where-Object { $_.InstanceName -like '*USB*' } | \
                      ForEach-Object { Set-CimInstance -InputObject $_ -Property @{ Enable = $false } -ErrorAction Stop }";
        let (code, _, stderr) = run_ps_plain(script)?;
        if code == 0 {
            Ok(())
        } else {
            Err(format!("Could not disable USB root hub power saving: {}", stderr.trim()))
        }
    }

    fn restore_usb_power(&self, devices: &[UsbDeviceSnapshot]) -> Result<(), String> {
        let mut errors = Vec::new();
        for dev in devices {
            let escaped = dev.instance_name.replace('\'', "''");
            let val = if dev.enabled { "$true" } else { "$false" };
            let script = format!(
                "Get-CimInstance -Namespace root/wmi -ClassName MSPower_DeviceEnable -ErrorAction SilentlyContinue | \
                 Where-Object {{ $_.InstanceName -eq '{escaped}' }} | \
                 ForEach-Object {{ Set-CimInstance -InputObject $_ -Property @{{ Enable = {val} }} -ErrorAction Stop }}"
            );
            match run_ps_plain(&script) {
                Ok((0, _, _)) => {}
                Ok((code, _, stderr)) => errors.push(format!("USB restore {} failed (exit {code}): {}", dev.instance_name, stderr.trim())),
                Err(e) => errors.push(e),
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
    }

    fn set_hibernate(&self, enabled: bool) -> Result<(), String> {
        let mode = if enabled { "on" } else { "off" };
        let (code, _, stderr) = elevation::run_hidden("powercfg.exe", &["/h", mode])?;
        if code == 0 {
            Ok(())
        } else {
            Err(format!("powercfg /h {mode} failed (exit {code}): {}", stderr.trim()))
        }
    }

    fn default_adapter_guid(&self) -> Result<String, String> {
        let script = "(Get-NetRoute -DestinationPrefix '0.0.0.0/0' -ErrorAction Stop | \
                      Sort-Object RouteMetric, InterfaceMetric | Select-Object -First 1 | \
                      Get-NetAdapter -ErrorAction Stop).InterfaceGuid";
        let (code, stdout, stderr) = run_ps_plain(script)?;
        if code != 0 {
            return Err(format!("Could not detect default-route adapter: {}", stderr.trim()));
        }
        let guid = stdout.trim();
        if !is_valid_braced_guid(guid) {
            return Err(format!("Invalid network adapter GUID returned: {guid}"));
        }
        Ok(guid.to_owned())
    }

    fn set_qos_policy(&self, on: bool) -> Result<(), String> {
        let script = if on {
            "Remove-NetQosPolicy -Name 'MuttstrapRoblox' -PolicyStore ActiveStore -Confirm:$false -ErrorAction SilentlyContinue; \
             New-NetQosPolicy -Name 'MuttstrapRoblox' -AppPathNameMatchCondition 'RobloxPlayerBeta.exe' -DSCPAction 46 -PolicyStore ActiveStore -ErrorAction Stop | Out-Null"
        } else {
            "Remove-NetQosPolicy -Name 'MuttstrapRoblox' -PolicyStore ActiveStore -Confirm:$false -ErrorAction SilentlyContinue"
        };
        let (code, _, stderr) = run_ps_plain(script)?;
        if code == 0 {
            Ok(())
        } else {
            Err(format!("NetQosPolicy update failed (exit {code}): {}", stderr.trim()))
        }
    }
}

// ---- Core Snapshot / Apply / Exact Restore Engine ----

fn capture_snapshot(backend: &dyn OptimizerBackend, tweak: &TweakDef) -> Result<FeatureSnapshot, String> {
    let mut snap = FeatureSnapshot::default();
    for spec in tweak.reg {
        snap.reg_values.push(backend.read_reg(spec.path, spec.name)?);
    }
    for &svc in tweak.services {
        snap.services.insert(svc.to_owned(), backend.read_service_start(svc)?);
    }
    for &task in tweak.tasks {
        snap.tasks.insert(task.to_owned(), backend.query_task(task)?);
    }
    match tweak.extra {
        ExtraAction::None => {}
        ExtraAction::Plan => {
            snap.prev_plan = Some(backend.get_active_power_plan()?);
        }
        ExtraAction::Usb => {
            snap.usb_devices = backend.snapshot_usb_power()?;
        }
        ExtraAction::Hib => {
            snap.hib_enabled = Some(backend.read_reg(POWER_REG_PATH, "HibernateEnabled")?);
        }
        ExtraAction::Net => {
            let guid = backend.default_adapter_guid()?;
            let nic_path = format!(r"HKLM\SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces\{guid}");
            let ack = backend.read_reg(&nic_path, "TcpAckFrequency")?;
            let nodelay = backend.read_reg(&nic_path, "TCPNoDelay")?;
            snap.net = Some(NetSnapshot { adapter_guid: guid, reg_values: vec![ack, nodelay] });
        }
        ExtraAction::Qos => {
            snap.qos_nla = Some(backend.read_reg(QOS_REG_PATH, QOS_VALUE_NAME)?);
        }
    }
    Ok(snap)
}

/// Applies `id`: snapshots baseline ONCE before changing Windows, writes & reads back every value,
/// and applies any service/task/extra action.
pub fn apply_tweak_with(
    state_file: &Path,
    backend: &dyn OptimizerBackend,
    id: &str,
    create_rp: bool,
) -> Result<(), String> {
    let tweak = find_tweak(id).ok_or_else(|| format!("Unknown optimizer tweak: {id}"))?;
    let mut state = load_state(state_file)?;

    if create_rp && tweak.restore_point && !state.restore_point_done {
        backend.create_restore_point()?;
        state.restore_point_done = true;
    }

    // Snapshot ONCE before touching any system setting! Re-applying keeps the initial baseline intact.
    if !state.features.contains_key(tweak.id) {
        let snap = capture_snapshot(backend, tweak)?;
        state.features.insert(tweak.id.to_owned(), snap);
        save_state(state_file, &state)?;
    }

    // Write + read-back verify every registry entry.
    for spec in tweak.reg {
        backend.write_reg(spec.path, spec.name, &spec.value.to_write_value())?;
    }

    // Services & tasks from captured snapshot.
    let (svcs_to_disable, tasks_to_disable, net_guid) = {
        let snap = state.features.get(tweak.id).expect("snapshot inserted above");
        let svcs: Vec<String> = snap.services.iter().filter(|(_, v)| v.is_some()).map(|(k, _)| k.clone()).collect();
        let tasks: Vec<String> =
            snap.tasks.iter().filter(|(_, st)| **st != TaskState::Missing).map(|(k, _)| k.clone()).collect();
        let guid = snap.net.as_ref().map(|n| n.adapter_guid.clone());
        (svcs, tasks, guid)
    };
    for svc in svcs_to_disable {
        backend.set_service_start(&svc, "disabled")?;
    }
    for task in tasks_to_disable {
        backend.set_task_enabled(&task, false)?;
    }

    // Extra actions.
    match tweak.extra {
        ExtraAction::None => {}
        ExtraAction::Plan => {
            if let Some(new_guid) = backend.activate_performance_plan()? {
                if let Some(snap) = state.features.get_mut(tweak.id) {
                    snap.new_plan = Some(new_guid);
                }
            }
        }
        ExtraAction::Usb => {
            backend.disable_usb_power()?;
        }
        ExtraAction::Hib => {
            backend.set_hibernate(false)?;
        }
        ExtraAction::Net => {
            let guid = net_guid.ok_or("Missing snapshotted adapter GUID for PingTcp")?;
            let nic_path = format!(r"HKLM\SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces\{guid}");
            backend.write_reg(&nic_path, "TcpAckFrequency", &RegWriteValue::Dword(1))?;
            backend.write_reg(&nic_path, "TCPNoDelay", &RegWriteValue::Dword(1))?;
        }
        ExtraAction::Qos => {
            backend.write_reg(QOS_REG_PATH, QOS_VALUE_NAME, &RegWriteValue::Sz("1".into()))?;
            backend.set_qos_policy(true)?;
        }
    }

    save_state(state_file, &state)?;
    Ok(())
}

fn restore_snapshot(backend: &dyn OptimizerBackend, snap: &FeatureSnapshot) -> Vec<String> {
    let mut errors = Vec::new();
    for rv in &snap.reg_values {
        if let Err(e) = backend.restore_reg(rv) {
            errors.push(e);
        }
    }
    for (svc, start_opt) in &snap.services {
        if let Some(start_dword) = start_opt {
            if let Err(e) = backend.set_service_start(svc, service_start_mode_from_dword(*start_dword)) {
                errors.push(e);
            }
        }
    }
    for (task, st) in &snap.tasks {
        match st {
            TaskState::Enabled => {
                if let Err(e) = backend.set_task_enabled(task, true) {
                    errors.push(e);
                }
            }
            TaskState::Disabled => {
                if let Err(e) = backend.set_task_enabled(task, false) {
                    errors.push(e);
                }
            }
            TaskState::Missing => {}
        }
    }
    if let Some(hib) = &snap.hib_enabled {
        let want_on = hib.existed && hib.dword.unwrap_or(0) != 0;
        if let Err(e) = backend.set_hibernate(want_on) {
            errors.push(e);
        }
        if let Err(e) = backend.restore_reg(hib) {
            errors.push(e);
        }
    }
    if !snap.usb_devices.is_empty() {
        if let Err(e) = backend.restore_usb_power(&snap.usb_devices) {
            errors.push(e);
        }
    }
    if let Some(prev) = &snap.prev_plan {
        if let Err(e) = backend.restore_power_plan(prev, snap.new_plan.as_deref()) {
            errors.push(e);
        }
    }
    if let Some(net) = &snap.net {
        for rv in &net.reg_values {
            if let Err(e) = backend.restore_reg(rv) {
                errors.push(e);
            }
        }
    }
    if let Some(qos_nla) = &snap.qos_nla {
        if let Err(e) = backend.set_qos_policy(false) {
            errors.push(e);
        }
        if let Err(e) = backend.restore_reg(qos_nla) {
            errors.push(e);
        }
    }
    errors
}

/// Restores `id` from its captured snapshot. Removes `features[id]` from `optimizer-state.json`
/// ONLY when `errors.is_empty()`; any partial error preserves the snapshot on disk for retry!
pub fn remove_tweak_with(state_file: &Path, backend: &dyn OptimizerBackend, id: &str) -> Result<(), String> {
    let canonical = find_tweak(id).map_or(id, |t| t.id);
    let mut state = load_state(state_file)?;
    let Some(snap) = state.features.get(canonical).cloned() else {
        return Ok(());
    };
    let errors = restore_snapshot(backend, &snap);
    if errors.is_empty() {
        state.features.remove(canonical);
        save_state(state_file, &state)?;
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Restores every snapshotted feature. Removes each feature key ONLY when all its restores succeed.
pub fn revert_all_with(state_file: &Path, backend: &dyn OptimizerBackend) -> Result<usize, String> {
    let mut state = load_state(state_file)?;
    let keys: Vec<String> = state.features.keys().cloned().collect();
    let mut reverted = 0usize;
    let mut all_errors = Vec::new();
    for id in keys {
        if let Some(snap) = state.features.get(&id).cloned() {
            let errs = restore_snapshot(backend, &snap);
            if errs.is_empty() {
                state.features.remove(&id);
                reverted += 1;
            } else {
                all_errors.push(format!("{id}: {}", errs.join("; ")));
            }
        }
    }
    save_state(state_file, &state)?;
    if all_errors.is_empty() {
        Ok(reverted)
    } else {
        Err(all_errors.join(" | "))
    }
}

// ---- Elevation Dispatch & CLI Handlers (`--optimizer`, `--ping-shield`) ----

/// Applies or removes one tweak, running HKCU-only tweaks in-process and elevating Admin tweaks.
pub fn set_tweak(id: &str, on: bool, create_rp: bool) -> Result<(), String> {
    let tweak = find_tweak(id).ok_or_else(|| format!("Unknown optimizer tweak: {id}"))?;
    let state_file = state_path();

    if !tweak.admin || elevation::is_elevated() {
        let backend = Win32OptimizerBackend;
        let res = if on {
            apply_tweak_with(&state_file, &backend, tweak.id, create_rp)
        } else {
            remove_tweak_with(&state_file, &backend, tweak.id)
        };
        match &res {
            Ok(()) => log::line(LOG_CAT, &format!("{} {} OK (admin={})", tweak.id, if on { "on" } else { "off" }, elevation::is_elevated())),
            Err(e) => log::line(LOG_CAT, &format!("{} {} FAIL: {e}", tweak.id, if on { "on" } else { "off" })),
        }
        return res;
    }

    let mode = if on { "on" } else { "off" };
    let args: Vec<&str> = if tweak.extra == ExtraAction::Qos {
        vec!["--ping-shield", "qos", mode]
    } else if on && create_rp && tweak.restore_point {
        vec!["--optimizer", tweak.id, mode, "rp"]
    } else {
        vec!["--optimizer", tweak.id, mode]
    };
    let code = elevation::run_elevated_self(&args)?;
    if code == 0 {
        Ok(())
    } else {
        Err(read_and_clear_helper_error().unwrap_or_else(|| format!("Elevated optimizer exited with code {code}")))
    }
}

/// Reverts every active snapshot (elevating only if any snapshotted tweak requires admin rights).
pub fn revert_all() -> Result<usize, String> {
    let state_file = state_path();
    let state = load_state(&state_file)?;
    if state.features.is_empty() {
        return Ok(0);
    }
    let needs_admin = state.features.keys().any(|id| find_tweak(id).is_none_or(|t| t.admin));
    if !needs_admin || elevation::is_elevated() {
        let backend = Win32OptimizerBackend;
        let res = revert_all_with(&state_file, &backend);
        match &res {
            Ok(n) => log::line(LOG_CAT, &format!("revert-all OK ({n} feature(s) restored)")),
            Err(e) => log::line(LOG_CAT, &format!("revert-all FAIL: {e}")),
        }
        return res;
    }
    let code = elevation::run_elevated_self(&["--optimizer", "revert-all"])?;
    if code == 0 {
        Ok(state.features.len())
    } else {
        Err(read_and_clear_helper_error().unwrap_or_else(|| format!("Elevated revert-all exited with code {code}")))
    }
}

/// CLI entrypoint for `--optimizer <id> on|off [rp]` and `--optimizer revert-all`.
pub fn handle_optimizer_cli(args: &[String]) -> i32 {
    clear_helper_error();
    let backend = Win32OptimizerBackend;
    let state_file = state_path();
    let admin = elevation::is_elevated();

    let Some(first) = args.get(1).map(String::as_str) else {
        let msg = "Usage: --optimizer <id> on|off [rp] | --optimizer revert-all";
        write_helper_error(msg);
        eprintln!("{msg}");
        return 2;
    };

    if first.eq_ignore_ascii_case("revert-all") {
        return match revert_all_with(&state_file, &backend) {
            Ok(n) => {
                log::line(LOG_CAT, &format!("revert-all OK ({n} restored, admin={admin})"));
                0
            }
            Err(e) => {
                log::line(LOG_CAT, &format!("revert-all FAIL (admin={admin}): {e}"));
                write_helper_error(&e);
                eprintln!("{e}");
                1
            }
        };
    }

    let Some(mode) = args.get(2).map(|s| s.to_ascii_lowercase()) else {
        let msg = "Usage: --optimizer <id> on|off [rp]";
        write_helper_error(msg);
        eprintln!("{msg}");
        return 2;
    };
    let create_rp = args.get(3).is_some_and(|s| s.eq_ignore_ascii_case("rp"));
    let res = match mode.as_str() {
        "on" => apply_tweak_with(&state_file, &backend, first, create_rp),
        "off" => remove_tweak_with(&state_file, &backend, first),
        _ => Err(format!("Unknown optimizer action: {mode}")),
    };
    match res {
        Ok(()) => {
            log::line(LOG_CAT, &format!("{first} {mode} OK (admin={admin})"));
            0
        }
        Err(e) => {
            log::line(LOG_CAT, &format!("{first} {mode} FAIL (admin={admin}): {e}"));
            write_helper_error(&e);
            eprintln!("{e}");
            1
        }
    }
}

/// CLI entrypoint for `--ping-shield qos on|off`.
pub fn handle_ping_shield_cli(args: &[String]) -> i32 {
    clear_helper_error();
    let sub = args.get(1).map(|s| s.to_ascii_lowercase());
    let mode = args.get(2).map(|s| s.to_ascii_lowercase());
    if sub.as_deref() != Some("qos") || !matches!(mode.as_deref(), Some("on" | "off")) {
        let msg = "Usage: --ping-shield qos on|off";
        write_helper_error(msg);
        eprintln!("{msg}");
        return 2;
    }
    let on = mode.as_deref() == Some("on");
    let backend = Win32OptimizerBackend;
    let state_file = state_path();
    let admin = elevation::is_elevated();
    let res = if on {
        apply_tweak_with(&state_file, &backend, "PingQos", false)
    } else {
        remove_tweak_with(&state_file, &backend, "PingQos")
    };
    match res {
        Ok(()) => {
            log::line(LOG_CAT, &format!("PingQos {} OK (admin={admin})", if on { "on" } else { "off" }));
            0
        }
        Err(e) => {
            log::line(LOG_CAT, &format!("PingQos {} FAIL (admin={admin}): {e}", if on { "on" } else { "off" }));
            write_helper_error(&e);
            eprintln!("{e}");
            1
        }
    }
}

// ---- Tab 6: Safe Disk Cleanup ----

#[derive(Clone, Debug)]
pub struct CleanupTarget {
    pub id: &'static str,
    pub title: &'static str,
    pub path_hint: &'static str,
    pub bytes: u64,
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else { return 0 };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(md) = fs::symlink_metadata(&p) {
            if md.file_type().is_symlink() {
                continue;
            }
            if md.is_dir() {
                total = total.saturating_add(dir_size_bytes(&p));
            } else {
                total = total.saturating_add(md.len());
            }
        }
    }
    total
}

fn is_protected_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("globalbasicsettings")
        || lower == "settings.json"
        || lower == "optimizer-state.json"
        || lower == "macros.json"
        || lower == "fastflags.json"
        || lower == "integrations.json"
}

fn clean_dir_contents(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else { return 0 };
    let mut freed = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_protected_file(&name) {
            continue;
        }
        let Ok(md) = fs::symlink_metadata(&p) else { continue };
        if md.file_type().is_symlink() {
            continue;
        }
        if md.is_dir() {
            let sz = dir_size_bytes(&p);
            if fs::remove_dir_all(&p).is_ok() {
                freed = freed.saturating_add(sz);
            }
        } else if fs::remove_file(&p).is_ok() {
            freed = freed.saturating_add(md.len());
        }
    }
    freed
}

fn temp_roblox_entries(temp_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(temp_dir) else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            name.starts_with("roblox").then(|| e.path())
        })
        .collect()
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Measures all 4 safe Disk Cleanup buckets under explicit root directories (parameterized for tests).
pub fn scan_cleanup_in(local_appdata: &Path, temp_dir: &Path) -> Vec<CleanupTarget> {
    let roblox_logs = local_appdata.join("Roblox").join("logs");
    let roblox_http = local_appdata.join("Roblox").join("http");
    let muttstrap_dl = local_appdata.join("Muttstrap").join("Downloads");

    let temp_bytes: u64 = temp_roblox_entries(temp_dir)
        .into_iter()
        .map(|p| {
            fs::symlink_metadata(&p).map_or(0, |m| if m.is_dir() { dir_size_bytes(&p) } else { m.len() })
        })
        .sum();

    vec![
        CleanupTarget {
            id: "roblox-logs",
            title: "Roblox Logs",
            path_hint: r"%LOCALAPPDATA%\Roblox\logs",
            bytes: dir_size_bytes(&roblox_logs),
        },
        CleanupTarget {
            id: "roblox-http",
            title: "Roblox HTTP Cache",
            path_hint: r"%LOCALAPPDATA%\Roblox\http",
            bytes: dir_size_bytes(&roblox_http),
        },
        CleanupTarget {
            id: "temp-roblox",
            title: "Temporary Roblox Files",
            path_hint: r"%TEMP%\Roblox*",
            bytes: temp_bytes,
        },
        CleanupTarget {
            id: "muttstrap-downloads",
            title: "Muttstrap Downloads Cache",
            path_hint: r"%LOCALAPPDATA%\Muttstrap\Downloads",
            bytes: dir_size_bytes(&muttstrap_dl),
        },
    ]
}

/// Safely cleans one bucket by `id` (or `"all"`), never touching `GlobalBasicSettings_13.xml` or configs.
pub fn clean_target_in(local_appdata: &Path, temp_dir: &Path, id: &str) -> u64 {
    let clean_temp = || -> u64 {
        let mut freed = 0u64;
        for p in temp_roblox_entries(temp_dir) {
            let Ok(md) = fs::symlink_metadata(&p) else { continue };
            if md.file_type().is_symlink() {
                continue;
            }
            if md.is_dir() {
                let sz = dir_size_bytes(&p);
                if fs::remove_dir_all(&p).is_ok() {
                    freed = freed.saturating_add(sz);
                }
            } else if fs::remove_file(&p).is_ok() {
                freed = freed.saturating_add(md.len());
            }
        }
        freed
    };

    match id {
        "roblox-logs" => clean_dir_contents(&local_appdata.join("Roblox").join("logs")),
        "roblox-http" => clean_dir_contents(&local_appdata.join("Roblox").join("http")),
        "temp-roblox" => clean_temp(),
        "muttstrap-downloads" => clean_dir_contents(&local_appdata.join("Muttstrap").join("Downloads")),
        "all" => {
            clean_dir_contents(&local_appdata.join("Roblox").join("logs"))
                .saturating_add(clean_dir_contents(&local_appdata.join("Roblox").join("http")))
                .saturating_add(clean_temp())
                .saturating_add(clean_dir_contents(&local_appdata.join("Muttstrap").join("Downloads")))
        }
        _ => 0,
    }
}

fn default_local_appdata() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

// ---- Slint UI Wiring ----

fn empty_tweak_item() -> TweakItem {
    TweakItem {
        id: SharedString::default(),
        title: SharedString::default(),
        group: SharedString::default(),
        description: SharedString::default(),
        recommended: false,
        risk: SharedString::default(),
        needs_restart: false,
        wants_restore_point: false,
        on: false,
    }
}

fn build_tweak_pairs(tab: i32, query: &str, state: &OptimizerStateFile) -> Vec<TweakPair> {
    let q = query.trim().to_ascii_lowercase();
    let items: Vec<TweakItem> = TWEAKS
        .iter()
        .filter(|t| i32::from(t.tab) == tab)
        .filter(|t| {
            q.is_empty()
                || t.title.to_ascii_lowercase().contains(&q)
                || t.description.to_ascii_lowercase().contains(&q)
                || t.id.to_ascii_lowercase().contains(&q)
        })
        .map(|t| TweakItem {
            id: t.id.into(),
            title: t.title.into(),
            group: t.group.into(),
            description: t.description.into(),
            recommended: t.recommended,
            risk: t.risk.label().into(),
            needs_restart: t.needs_restart,
            wants_restore_point: t.restore_point,
            on: state.features.contains_key(t.id),
        })
        .collect();

    let mut pairs = Vec::with_capacity(items.len().div_ceil(2));
    let mut iter = items.into_iter();
    while let Some(left) = iter.next() {
        let right_opt = iter.next();
        pairs.push(TweakPair {
            left,
            has_right: right_opt.is_some(),
            right: right_opt.unwrap_or_else(empty_tweak_item),
        });
    }
    pairs
}

fn refresh_ui(app: &AppWindow) {
    let ui = app.global::<OptimizerState>();
    let state = match load_state(&state_path()) {
        Ok(s) => s,
        Err(e) => {
            ui.set_message(e.into());
            ui.set_message_error(true);
            OptimizerStateFile::default()
        }
    };
    let pairs = build_tweak_pairs(ui.get_tab(), &ui.get_search(), &state);
    ui.set_tweak_rows(ModelRc::from(Rc::new(VecModel::from(pairs))));
    ui.set_has_snapshots(!state.features.is_empty());
}

fn refresh_cleanup_ui(app: &AppWindow) {
    let local = default_local_appdata();
    let temp = std::env::temp_dir();
    let targets = scan_cleanup_in(&local, &temp);
    let total: u64 = targets.iter().map(|t| t.bytes).sum();
    let rows: Vec<CleanupItem> = targets
        .into_iter()
        .map(|t| CleanupItem {
            id: t.id.into(),
            title: t.title.into(),
            path_hint: t.path_hint.into(),
            size_text: format_bytes(t.bytes).into(),
        })
        .collect();
    let ui = app.global::<OptimizerState>();
    ui.set_cleanup_items(ModelRc::from(Rc::new(VecModel::from(rows))));
    ui.set_cleanup_total(format_bytes(total).into());
}

fn run_tweak_async(weak: slint::Weak<AppWindow>, id: String, on: bool, create_rp: bool) {
    if let Some(a) = weak.upgrade() {
        let ui = a.global::<OptimizerState>();
        ui.set_busy(true);
        ui.set_message(format!("{} {id}...", if on { "Applying" } else { "Restoring" }).into());
        ui.set_message_error(false);
    }
    std::thread::spawn(move || {
        let res = set_tweak(&id, on, create_rp);
        let _ = weak.upgrade_in_event_loop(move |a| {
            let ui = a.global::<OptimizerState>();
            ui.set_busy(false);
            match res {
                Ok(()) => {
                    ui.set_message(format!("{id} {}", if on { "applied." } else { "restored to baseline." }).into());
                    ui.set_message_error(false);
                }
                Err(e) => {
                    ui.set_message(e.into());
                    ui.set_message_error(true);
                }
            }
            refresh_ui(&a);
        });
    });
}

/// Wires the 7-tab OptimizerPage, Disk Cleanup, GPU profile actions, and WindowTiler controls.
pub fn wire(app: &AppWindow, store: &Arc<Settings>) {
    let ui = app.global::<OptimizerState>();
    let saved_gpu = store.get_str("gpuPerfMode", "Default");
    let gpu_label = match saved_gpu.as_str() {
        "High Performance" | "NVIDIA" => saved_gpu.as_str(),
        _ => "Default",
    };
    ui.set_gpu_perf_mode(gpu_label.into());
    let saved_tile = store.get_str("windowTileLayout", "Auto");
    ui.set_tile_layout(TileLayout::from_label(&saved_tile).label().into());
    refresh_ui(app);

    let weak = app.as_weak();
    ui.on_select_tab(move |tab| {
        if let Some(a) = weak.upgrade() {
            let ui = a.global::<OptimizerState>();
            ui.set_tab(tab);
            ui.set_confirm_id("".into());
            refresh_ui(&a);
            if tab == 6 {
                refresh_cleanup_ui(&a);
            }
        }
    });

    let weak = app.as_weak();
    ui.on_search_changed(move |q| {
        if let Some(a) = weak.upgrade() {
            a.global::<OptimizerState>().set_search(q);
            refresh_ui(&a);
        }
    });

    let weak = app.as_weak();
    ui.on_toggle_tweak(move |id, want_on| {
        let Some(a) = weak.upgrade() else { return };
        let ui = a.global::<OptimizerState>();
        if ui.get_busy() {
            refresh_ui(&a);
            return;
        }
        let Some(tweak) = find_tweak(&id) else {
            refresh_ui(&a);
            return;
        };
        if want_on && tweak.risk == RiskLevel::Moderate {
            // Ask once before applying a Moderate Windows tweak (snap toggle back until confirmed).
            ui.set_confirm_id(tweak.id.into());
            ui.set_confirm_title(tweak.title.into());
            ui.set_confirm_wants_rp(tweak.restore_point);
            refresh_ui(&a);
            return;
        }
        run_tweak_async(weak.clone(), tweak.id.to_owned(), want_on, false);
    });

    let weak = app.as_weak();
    ui.on_confirm_apply(move |create_rp| {
        let Some(a) = weak.upgrade() else { return };
        let ui = a.global::<OptimizerState>();
        let id = ui.get_confirm_id().to_string();
        ui.set_confirm_id("".into());
        if !id.is_empty() && !ui.get_busy() {
            run_tweak_async(weak.clone(), id, true, create_rp);
        }
    });

    let weak = app.as_weak();
    ui.on_cancel_confirm(move || {
        if let Some(a) = weak.upgrade() {
            a.global::<OptimizerState>().set_confirm_id("".into());
            refresh_ui(&a);
        }
    });

    let weak = app.as_weak();
    ui.on_revert_all(move || {
        let Some(a) = weak.upgrade() else { return };
        let ui = a.global::<OptimizerState>();
        if ui.get_busy() || !ui.get_has_snapshots() {
            return;
        }
        ui.set_busy(true);
        ui.set_message("Reverting all optimizations to baseline...".into());
        ui.set_message_error(false);
        let w = weak.clone();
        std::thread::spawn(move || {
            let res = revert_all();
            let _ = w.upgrade_in_event_loop(move |a| {
                let ui = a.global::<OptimizerState>();
                ui.set_busy(false);
                match res {
                    Ok(n) => {
                        ui.set_message(format!("Reverted {n} optimization(s) to default.").into());
                        ui.set_message_error(false);
                    }
                    Err(e) => {
                        ui.set_message(e.into());
                        ui.set_message_error(true);
                    }
                }
                refresh_ui(&a);
            });
        });
    });

    let weak = app.as_weak();
    ui.on_refresh_cleanup(move || {
        if let Some(a) = weak.upgrade() {
            refresh_cleanup_ui(&a);
            let ui = a.global::<OptimizerState>();
            ui.set_message("Disk cleanup sizes refreshed.".into());
            ui.set_message_error(false);
        }
    });

    let weak = app.as_weak();
    ui.on_clean_item(move |id| {
        let id = id.to_string();
        let w = weak.clone();
        std::thread::spawn(move || {
            let freed = clean_target_in(&default_local_appdata(), &std::env::temp_dir(), &id);
            log::line(LOG_CAT, &format!("Disk cleanup ({id}) freed {}", format_bytes(freed)));
            let _ = w.upgrade_in_event_loop(move |a| {
                refresh_cleanup_ui(&a);
                let ui = a.global::<OptimizerState>();
                ui.set_message(format!("Cleaned {id}: freed {}.", format_bytes(freed)).into());
                ui.set_message_error(false);
            });
        });
    });

    let weak = app.as_weak();
    ui.on_clean_all(move || {
        let w = weak.clone();
        std::thread::spawn(move || {
            let freed = clean_target_in(&default_local_appdata(), &std::env::temp_dir(), "all");
            log::line(LOG_CAT, &format!("Disk cleanup (all) freed {}", format_bytes(freed)));
            let _ = w.upgrade_in_event_loop(move |a| {
                refresh_cleanup_ui(&a);
                let ui = a.global::<OptimizerState>();
                ui.set_message(format!("Disk cleanup complete: freed {}.", format_bytes(freed)).into());
                ui.set_message_error(false);
            });
        });
    });

    let (weak, st) = (app.as_weak(), store.clone());
    ui.on_set_gpu_perf_mode(move |mode| {
        let mode_str = mode.to_string();
        st.set("gpuPerfMode", serde_json::Value::String(mode_str.clone()));
        let _ = st.save();
        let w = weak.clone();
        let st = st.clone();
        std::thread::spawn(move || {
            let exe = crate::roblox::find_player();
            let res = gpu::sync_from_settings(&st, exe.as_deref());
            let _ = w.upgrade_in_event_loop(move |a| {
                let ui = a.global::<OptimizerState>();
                match res {
                    Ok(()) => {
                        ui.set_message(format!("GPU profile updated ({mode_str}).").into());
                        ui.set_message_error(false);
                    }
                    Err(e) => {
                        ui.set_message(e.into());
                        ui.set_message_error(true);
                    }
                }
            });
        });
    });

    let (weak, st) = (app.as_weak(), store.clone());
    ui.on_export_nvidia_nip(move || {
        let max_perf = st.get_str("gpuPerfMode", "Default").eq_ignore_ascii_case("NVIDIA");
        let no_tex = st.get_bool("noTextureEnabled", false)
            && st.get_str("noTextureMode", "").eq_ignore_ascii_case("NVIDIA");
        let opts = NvidiaNipOptions {
            max_performance: max_perf || !no_tex,
            no_texture: no_tex,
            ansel_freestyle: false,
        };
        let w = weak.clone();
        std::thread::spawn(move || {
            let res = gpu::export_and_maybe_import_nvidia_nip(opts);
            let _ = w.upgrade_in_event_loop(move |a| {
                let ui = a.global::<OptimizerState>();
                match res {
                    Ok((p, imported)) => {
                        let msg = if imported {
                            format!("Imported NVIDIA profile {}", p.display())
                        } else {
                            format!("Exported NVIDIA profile to {}", p.display())
                        };
                        ui.set_message(msg.into());
                        ui.set_message_error(false);
                    }
                    Err(e) => {
                        ui.set_message(e.into());
                        ui.set_message_error(true);
                    }
                }
            });
        });
    });

    let (weak, st) = (app.as_weak(), store.clone());
    ui.on_tile_windows(move |layout_str| {
        let layout = TileLayout::from_label(&layout_str);
        st.set("windowTileLayout", serde_json::Value::String(layout.label().into()));
        let _ = st.save();
        let count = window_tiler::tile_roblox_windows(layout);
        if let Some(a) = weak.upgrade() {
            let ui = a.global::<OptimizerState>();
            let msg = if count == 0 {
                "No visible Roblox windows found to tile.".into()
            } else {
                format!("Tiled {count} Roblox window(s) ({}).", layout.label())
            };
            ui.set_message(msg.into());
            ui.set_message_error(false);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::elevation::RegKind;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockOptBackend {
        regs: Mutex<BTreeMap<(String, String), RegSnapshotValue>>,
        fail_restore_name: Mutex<Option<String>>,
        services: Mutex<BTreeMap<String, u32>>,
        tasks: Mutex<BTreeMap<String, TaskState>>,
    }

    impl MockOptBackend {
        fn set_initial_dword(&self, path: &str, name: &str, v: u32) {
            self.regs.lock().unwrap().insert(
                (path.to_ascii_lowercase(), name.to_ascii_lowercase()),
                RegSnapshotValue {
                    path: path.into(),
                    name: name.into(),
                    existed: true,
                    kind: Some(RegKind::Dword),
                    dword: Some(v),
                    text: None,
                    bytes: None,
                },
            );
        }
    }

    impl OptimizerBackend for MockOptBackend {
        fn read_reg(&self, path: &str, name: &str) -> Result<RegSnapshotValue, String> {
            elevation::parse_reg_path(path)?;
            Ok(self
                .regs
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
            self.regs.lock().unwrap().insert((path.to_ascii_lowercase(), name.to_ascii_lowercase()), snap);
            Ok(())
        }

        fn restore_reg(&self, snap: &RegSnapshotValue) -> Result<(), String> {
            if self.fail_restore_name.lock().unwrap().as_deref() == Some(snap.name.as_str()) {
                return Err(format!("simulated restore failure on {}", snap.name));
            }
            if !snap.existed {
                self.regs
                    .lock()
                    .unwrap()
                    .remove(&(snap.path.to_ascii_lowercase(), snap.name.to_ascii_lowercase()));
                Ok(())
            } else {
                self.write_reg(&snap.path, &snap.name, &snap.to_write_value()?)
            }
        }

        fn read_service_start(&self, service: &str) -> Result<Option<u32>, String> {
            Ok(self.services.lock().unwrap().get(service).copied())
        }

        fn set_service_start(&self, service: &str, start_mode: &str) -> Result<(), String> {
            let v = match start_mode {
                "boot" => 0,
                "system" => 1,
                "auto" => 2,
                "demand" => 3,
                _ => 4,
            };
            self.services.lock().unwrap().insert(service.into(), v);
            Ok(())
        }

        fn query_task(&self, task_path: &str) -> Result<TaskState, String> {
            Ok(self.tasks.lock().unwrap().get(task_path).copied().unwrap_or(TaskState::Missing))
        }

        fn set_task_enabled(&self, task_path: &str, enabled: bool) -> Result<(), String> {
            self.tasks
                .lock()
                .unwrap()
                .insert(task_path.into(), if enabled { TaskState::Enabled } else { TaskState::Disabled });
            Ok(())
        }

        fn create_restore_point(&self) -> Result<(), String> {
            Ok(())
        }

        fn get_active_power_plan(&self) -> Result<String, String> {
            Ok("381b4222-f694-41f0-9685-ff5bb260df2e".into())
        }

        fn activate_performance_plan(&self) -> Result<Option<String>, String> {
            Ok(Some("11111111-2222-3333-4444-555555555555".into()))
        }

        fn restore_power_plan(&self, _prev_plan: &str, _new_plan: Option<&str>) -> Result<(), String> {
            Ok(())
        }

        fn snapshot_usb_power(&self) -> Result<Vec<UsbDeviceSnapshot>, String> {
            Ok(vec![])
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

    #[test]
    fn catalog_guardrails_forbid_defender_firewall_windows_update_and_desync() {
        assert_eq!(TWEAKS.len(), 23, "all 23 spec tweaks across tabs 0..=5");
        let forbidden = [
            "windefend",
            "mpssvc",
            "wuauserv",
            "firewall",
            "defender",
            "windowsupdate",
            "s2physicssenderrate",
            "datasenderrate",
        ];
        for t in TWEAKS {
            assert_eq!(t.group, TAB_NAMES[usize::from(t.tab)], "tweak {} group must match tab name", t.id);
            let mut haystack = format!("{} {} {}", t.id, t.title, t.description).to_ascii_lowercase();
            for r in t.reg {
                elevation::parse_reg_path(r.path).expect("every tweak reg path must pass HKCU/HKLM whitelist");
                haystack.push(' ');
                haystack.push_str(&r.path.to_ascii_lowercase());
                haystack.push(' ');
                haystack.push_str(&r.name.to_ascii_lowercase());
            }
            for s in t.services {
                haystack.push(' ');
                haystack.push_str(&s.to_ascii_lowercase());
            }
            for task in t.tasks {
                haystack.push(' ');
                haystack.push_str(&task.to_ascii_lowercase());
            }
            for bad in forbidden {
                assert!(!haystack.contains(bad), "tweak {} illegally references {bad}", t.id);
            }
        }
    }

    #[test]
    fn snapshot_once_preserves_initial_baseline_and_partial_restore_keeps_snapshot() {
        let dir = std::env::temp_dir().join(format!("muttstrap-opt-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sf = dir.join("optimizer-state.json");

        let mock = MockOptBackend::default();
        mock.set_initial_dword(r"HKCU\Software\Microsoft\GameBar", "AllowAutoGameMode", 0);
        // AutoGameModeEnabled initially missing

        apply_tweak_with(&sf, &mock, "GameMode", false).unwrap();
        let st1 = load_state(&sf).unwrap();
        assert_eq!(st1.features["GameMode"].reg_values[0].dword, Some(0));
        assert!(!st1.features["GameMode"].reg_values[1].existed);
        assert_eq!(mock.read_reg(r"HKCU\Software\Microsoft\GameBar", "AllowAutoGameMode").unwrap().dword, Some(1));
        assert_eq!(mock.read_reg(r"HKCU\Software\Microsoft\GameBar", "AutoGameModeEnabled").unwrap().dword, Some(1));

        // Second apply MUST NOT overwrite initial baseline (0 / missing) with current (1 / existed)!
        apply_tweak_with(&sf, &mock, "GameMode", false).unwrap();
        let st2 = load_state(&sf).unwrap();
        assert_eq!(st2.features["GameMode"].reg_values[0].dword, Some(0), "initial baseline must stay 0");
        assert!(!st2.features["GameMode"].reg_values[1].existed, "initial missing flag must stay false");

        // Partial restore error MUST keep snapshot on disk!
        *mock.fail_restore_name.lock().unwrap() = Some("AutoGameModeEnabled".into());
        assert!(remove_tweak_with(&sf, &mock, "GameMode").is_err());
        let st_after_fail = load_state(&sf).unwrap();
        assert!(st_after_fail.features.contains_key("GameMode"), "snapshot must remain on disk after partial restore error");

        // Full restore clears snapshot and restores exact initial values (0 and deleted)
        *mock.fail_restore_name.lock().unwrap() = None;
        remove_tweak_with(&sf, &mock, "GameMode").unwrap();
        assert!(load_state(&sf).unwrap().features.is_empty());
        assert_eq!(mock.read_reg(r"HKCU\Software\Microsoft\GameBar", "AllowAutoGameMode").unwrap().dword, Some(0));
        assert!(!mock.read_reg(r"HKCU\Software\Microsoft\GameBar", "AutoGameModeEnabled").unwrap().existed);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn corrupt_optimizer_state_is_refused_without_overwriting() {
        let dir = std::env::temp_dir().join(format!("muttstrap-opt-corrupt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sf = dir.join("optimizer-state.json");
        fs::write(&sf, b"{corrupt!").unwrap();

        let mock = MockOptBackend::default();
        assert!(apply_tweak_with(&sf, &mock, "GameMode", false).is_err());
        assert_eq!(fs::read(&sf).unwrap(), b"{corrupt!");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn disk_cleanup_preserves_global_basic_settings_and_configs() {
        let dir = std::env::temp_dir().join(format!("muttstrap-clean-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let local = dir.join("Local");
        let temp = dir.join("Temp");
        fs::create_dir_all(local.join("Roblox").join("logs")).unwrap();
        fs::create_dir_all(local.join("Roblox").join("http")).unwrap();
        fs::create_dir_all(local.join("Muttstrap").join("Downloads")).unwrap();
        fs::create_dir_all(temp.join("RobloxCache123")).unwrap();

        fs::write(local.join("Roblox").join("GlobalBasicSettings_13.xml"), b"<roblox/>").unwrap();
        fs::write(local.join("Roblox").join("logs").join("0.log"), vec![b'a'; 100]).unwrap();
        fs::write(local.join("Roblox").join("http").join("item"), vec![b'b'; 200]).unwrap();
        fs::write(local.join("Muttstrap").join("Downloads").join("pkg.zip"), vec![b'c'; 300]).unwrap();
        fs::write(temp.join("RobloxCache123").join("x.tmp"), vec![b'd'; 50]).unwrap();

        let targets = scan_cleanup_in(&local, &temp);
        assert_eq!(targets.iter().map(|t| t.bytes).sum::<u64>(), 650);
        let freed = clean_target_in(&local, &temp, "all");
        assert_eq!(freed, 650);
        assert!(local.join("Roblox").join("GlobalBasicSettings_13.xml").exists());
        assert_eq!(scan_cleanup_in(&local, &temp).iter().map(|t| t.bytes).sum::<u64>(), 0);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ui_tab_filter_search_and_moderate_confirmation_gate() {
        use slint::Model;
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let sp = std::env::temp_dir().join(format!("muttstrap-opt-ui-{}.json", std::process::id()));
        let store = Arc::new(Settings::open(sp.clone()));
        wire(&app, &store);

        let ui = app.global::<OptimizerState>();
        // Tab 0 Gaming: 6 tweaks -> 3 pairs
        assert_eq!(ui.get_tweak_rows().row_count(), 3);
        // Tab 1 Performance: 3 tweaks -> 2 pairs (last right slot empty)
        ui.invoke_select_tab(1);
        assert_eq!(ui.get_tweak_rows().row_count(), 2);
        assert!(!ui.get_tweak_rows().row_data(1).unwrap().has_right);
        // Tab 5 Ping Shield: 2 unlocked tweaks (PingTcp + PingQos) -> 1 pair
        ui.invoke_select_tab(5);
        assert_eq!(ui.get_tweak_rows().row_count(), 1);
        assert!(ui.get_tweak_rows().row_data(0).unwrap().has_right);
        // Search filter inside Ping Shield narrows to PingQos only
        ui.invoke_search_changed("DSCP".into());
        assert_eq!(ui.get_tweak_rows().row_count(), 1);
        assert_eq!(ui.get_tweak_rows().row_data(0).unwrap().left.id, "PingQos");
        assert!(!ui.get_tweak_rows().row_data(0).unwrap().has_right);
        // Toggling Moderate tweak opens confirmation prompt rather than running immediately
        ui.invoke_toggle_tweak("PingQos".into(), true);
        assert_eq!(ui.get_confirm_id(), "PingQos");
        ui.invoke_cancel_confirm();
        assert_eq!(ui.get_confirm_id(), "");
        fs::remove_file(&sp).ok();
    }
}
