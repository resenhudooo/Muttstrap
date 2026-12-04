//! Native Win32 / DXGI / Registry hardware & OS scanner for System Advisor.
//! Zero PowerShell or WMIC shelling: every hardware and OS metric is read directly via
//! Win32 APIs, DXGI adapter enumeration, and whitelisted HKCU/HKLM registry reads.
use crate::gpu::{self, GPU_PREF_HIGH_PERF, USER_GPU_PREFS_KEY};
use crate::optimizer::{self, ExtraAction};
use crate::win::elevation;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::ptr;

const POWER_SCHEMES_KEY: &str = r"HKLM\SYSTEM\CurrentControlSet\Control\Power\User\PowerSchemes";
const DEFAULT_POWER_SCHEMES_KEY: &str = r"HKLM\SYSTEM\CurrentControlSet\Control\Power\User\Default\PowerSchemes";
const CPU_REG_KEY: &str = r"HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\0";
const WIN_CURRENT_VER_KEY: &str = r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion";
const HAGS_REG_KEY: &str = r"HKLM\SYSTEM\CurrentControlSet\Control\GraphicsDrivers";
const GAME_BAR_REG_KEY: &str = r"HKCU\Software\Microsoft\GameBar";

const GUID_BALANCED: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";
const GUID_HIGH_PERF: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";
const GUID_POWER_SAVER: &str = "a1841308-3541-4fab-bc81-f71556f20b4a";
const GUID_ULTIMATE_PERF: &str = "e9a42b02-d5df-448d-aa00-03f14749eb61";
const GUID_RYZEN_BALANCED: &str = "9897998c-92de-4669-853f-b7cd3ecb2790";
const GUID_RYZEN_HIGH_PERF: &str = "9935e61f-1661-40c5-ae2f-8495027d5d5d";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HardwareTier {
    Low,
    Mid,
    High,
    Enthusiast,
}

impl HardwareTier {
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Entry / Low-Spec",
            Self::Mid => "Mid-Range",
            Self::High => "High-End",
            Self::Enthusiast => "Enthusiast",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuInfo {
    pub name: String,
    pub vendor: GpuVendor,
    pub vendor_id: u32,
    pub vram_mb: u64,
    pub is_integrated: bool,
    pub is_software: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HardwareProfile {
    pub cpu_name: String,
    pub physical_cores: u32,
    pub logical_cpus: u32,
    pub ram_total_mb: u64,
    pub ram_avail_mb: u64,
    pub gpus: Vec<GpuInfo>,
    pub has_discrete_gpu: bool,
    pub is_hybrid_gpu: bool,
    pub primary_hz: u32,
    pub primary_res: (u32, u32),
    pub dpi_percent: u32,
    pub on_battery: bool,
    pub has_battery: bool,
    pub win_major: u32,
    pub win_build: u32,
    pub is_win11: bool,
    pub hags_enabled: bool,
    pub game_mode_enabled: bool,
    pub power_plan_guid: String,
    pub power_plan_name: String,
    pub free_disk_mb: u64,
}

impl HardwareProfile {
    /// Returns the strongest hardware GPU (discrete preferred over integrated; software last).
    pub fn primary_gpu(&self) -> Option<&GpuInfo> {
        self.gpus
            .iter()
            .find(|g| !g.is_integrated && !g.is_software)
            .or_else(|| self.gpus.iter().find(|g| !g.is_software))
            .or_else(|| self.gpus.first())
    }

    pub fn primary_vram_mb(&self) -> u64 {
        self.primary_gpu().map_or(0, |g| g.vram_mb)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_laptop(&self) -> bool {
        self.has_battery || self.on_battery || self.is_hybrid_gpu
    }

    pub fn is_power_plan_performance(&self) -> bool {
        let g = self.power_plan_guid.trim().to_ascii_lowercase();
        if g == GUID_HIGH_PERF || g == GUID_ULTIMATE_PERF || g == GUID_RYZEN_HIGH_PERF {
            return true;
        }
        let n = self.power_plan_name.to_ascii_lowercase();
        n.contains("high performance") || n.contains("ultimate performance") || n.contains("bitsum")
    }

    pub fn os_label(&self) -> String {
        let name = if self.is_win11 { "Windows 11" } else { "Windows 10" };
        if self.win_build > 0 {
            format!("{name} (Build {})", self.win_build)
        } else {
            name.to_owned()
        }
    }

    pub fn tier(&self) -> HardwareTier {
        let vram = self.primary_vram_mb();
        if !self.has_discrete_gpu || self.ram_total_mb <= 8_192 {
            if self.has_discrete_gpu && vram >= 4_096 && self.ram_total_mb >= 8_000 && self.physical_cores >= 6 {
                return HardwareTier::Mid;
            }
            return HardwareTier::Low;
        }
        if vram >= 8_192 && self.ram_total_mb >= 24_576 && self.physical_cores >= 8 {
            return HardwareTier::Enthusiast;
        }
        if vram >= 6_144 && self.ram_total_mb >= 15_360 && self.physical_cores >= 6 {
            return HardwareTier::High;
        }
        HardwareTier::Mid
    }
}

/// True when the current process holds Administrator privileges.
pub fn is_admin() -> bool {
    elevation::is_elevated()
}

/// Collapses runs of whitespace in registry CPU strings (e.g., `"Intel(R)   Core(TM)..."`).
pub fn clean_hw_string(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Maps PCI vendor ID or adapter name to a canonical `GpuVendor`.
pub fn classify_gpu_vendor(vendor_id: u32, name: &str) -> GpuVendor {
    match vendor_id {
        0x10DE => return GpuVendor::Nvidia,
        0x1002 | 0x1022 => return GpuVendor::Amd,
        0x8086 => return GpuVendor::Intel,
        _ => {}
    }
    let up = name.to_ascii_uppercase();
    if up.contains("NVIDIA") || up.contains("GEFORCE") || up.contains("RTX") || up.contains("GTX") || up.contains("QUADRO") {
        GpuVendor::Nvidia
    } else if up.contains("AMD") || up.contains("RADEON") || up.contains("ADVANCED MICRO") {
        GpuVendor::Amd
    } else if up.contains("INTEL") || up.contains("UHD") || up.contains("IRIS") || up.contains("ARC") {
        GpuVendor::Intel
    } else {
        GpuVendor::Other
    }
}

/// Heuristically separates integrated graphics from discrete GPUs using vendor, name, and dedicated VRAM.
pub fn classify_integrated_gpu(vendor: GpuVendor, name: &str, vram_mb: u64, is_software: bool) -> bool {
    if is_software {
        return true;
    }
    let up = name.to_ascii_uppercase();
    match vendor {
        GpuVendor::Nvidia => false,
        GpuVendor::Intel => {
            // Intel Arc A/B discrete cards have >= 3 GB dedicated VRAM and explicit Arc model markers.
            let discrete_arc = (up.contains("ARC A") || up.contains("ARC B") || up.contains("ARC PRO")) && vram_mb >= 3_072;
            !discrete_arc && (up.contains("UHD") || up.contains("HD GRAPHICS") || up.contains("IRIS") || vram_mb < 2_048)
        }
        GpuVendor::Amd => {
            let igpu_name = up == "AMD RADEON(TM) GRAPHICS"
                || up == "AMD RADEON GRAPHICS"
                || up.contains("VEGA 3")
                || up.contains("VEGA 6")
                || up.contains("VEGA 7")
                || up.contains("VEGA 8")
                || up.contains("VEGA 10")
                || up.contains("VEGA 11")
                || up.contains("610M")
                || up.contains("660M")
                || up.contains("680M")
                || up.contains("740M")
                || up.contains("760M")
                || up.contains("780M")
                || up.contains("880M")
                || up.contains("890M");
            igpu_name || vram_mb <= 1_024
        }
        GpuVendor::Other => vram_mb < 1_024,
    }
}

/// Resolves a Windows power scheme GUID and optional raw `FriendlyName` registry string to a clean name.
pub fn resolve_power_plan_name(guid: &str, raw_friendly: Option<&str>) -> String {
    let g = guid.trim().trim_matches(|c| c == '{' || c == '}').to_ascii_lowercase();
    match g.as_str() {
        GUID_BALANCED => return "Balanced".into(),
        GUID_HIGH_PERF => return "High Performance".into(),
        GUID_POWER_SAVER => return "Power Saver".into(),
        GUID_ULTIMATE_PERF => return "Ultimate Performance".into(),
        GUID_RYZEN_BALANCED => return "AMD Ryzen Balanced".into(),
        GUID_RYZEN_HIGH_PERF => return "AMD Ryzen High Performance".into(),
        _ => {}
    }
    if let Some(raw) = raw_friendly {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix('@') {
            if let Some((_, fallback)) = rest.rsplit_once(',') {
                let clean = fallback.trim();
                if !clean.is_empty() {
                    return clean.to_owned();
                }
            }
        } else if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if g.is_empty() {
        "Unknown".into()
    } else {
        format!("Custom ({})", &g[..g.len().min(8)])
    }
}

fn probe_cpu_name() -> String {
    elevation::reg_read_value(CPU_REG_KEY, "ProcessorNameString")
        .ok()
        .and_then(|s| s.text)
        .map(|s| clean_hw_string(&s))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unknown CPU".into())
}

fn probe_cpu_cores() -> (u32, u32) {
    use windows_sys::Win32::System::SystemInformation::{
        GetLogicalProcessorInformationEx, GetSystemInfo, RelationProcessorCore, SYSTEM_INFO,
        SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    };

    let mut sys_info: SYSTEM_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: `sys_info` is valid local POD storage.
    unsafe { GetSystemInfo(&mut sys_info) };
    let fallback_logical = sys_info.dwNumberOfProcessors.max(1);

    let mut needed = 0u32;
    // SAFETY: null buffer queries required byte size.
    unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, ptr::null_mut(), &mut needed) };
    if needed == 0 {
        return ((fallback_logical / 2).max(1), fallback_logical);
    }

    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` has exact `needed` capacity; alignment is handled via `read_unaligned`.
    let ok = unsafe {
        GetLogicalProcessorInformationEx(
            RelationProcessorCore,
            buf.as_mut_ptr().cast::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>(),
            &mut needed,
        )
    };
    if ok == 0 {
        return ((fallback_logical / 2).max(1), fallback_logical);
    }

    let total = (needed as usize).min(buf.len());
    let mut offset = 0usize;
    let mut physical = 0u32;
    let mut logical = 0u32;

    while offset + std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>() <= total {
        // SAFETY: bounds checked above; `read_unaligned` avoids alignment UB on byte buffer.
        let info = unsafe {
            ptr::read_unaligned(buf.as_ptr().add(offset).cast::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>())
        };
        let entry_size = info.Size as usize;
        if entry_size == 0 || offset + entry_size > total {
            break;
        }
        if info.Relationship == RelationProcessorCore {
            physical = physical.saturating_add(1);
            // SAFETY: Relationship == RelationProcessorCore selects the `Processor` union variant.
            let proc_rel = unsafe { info.Anonymous.Processor };
            let group_count = usize::from(proc_rel.GroupCount).max(1);
            let mask_base_offset = offset
                + std::mem::offset_of!(SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX, Anonymous)
                + std::mem::offset_of!(
                    windows_sys::Win32::System::SystemInformation::PROCESSOR_RELATIONSHIP,
                    GroupMask
                );
            let mask_stride =
                std::mem::size_of::<windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY>();
            for g in 0..group_count {
                let pos = mask_base_offset + g * mask_stride;
                if pos + mask_stride > offset + entry_size {
                    break;
                }
                // SAFETY: `pos + mask_stride <= offset + entry_size <= total`.
                let ga = unsafe {
                    ptr::read_unaligned(
                        buf.as_ptr()
                            .add(pos)
                            .cast::<windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY>(),
                    )
                };
                logical = logical.saturating_add(ga.Mask.count_ones());
            }
        }
        offset += entry_size;
    }

    let final_logical = if logical > 0 { logical } else { fallback_logical };
    let final_physical = if physical > 0 { physical } else { (final_logical / 2).max(1) };
    (final_physical, final_logical)
}

fn probe_ram_mb() -> (u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: MEMORYSTATUSEX is POD; dwLength must equal its byte size.
    let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: valid local struct with initialized dwLength.
    if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 {
        (ms.ullTotalPhys / (1024 * 1024), ms.ullAvailPhys / (1024 * 1024))
    } else {
        (0, 0)
    }
}

fn probe_power_status() -> (bool, bool) {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    // SAFETY: SYSTEM_POWER_STATUS is plain POD bytes.
    let mut st: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: valid mutable reference to local POD struct.
    if unsafe { GetSystemPowerStatus(&mut st) } != 0 {
        let on_battery = st.ACLineStatus == 0;
        let has_battery = st.BatteryFlag != 255 && (st.BatteryFlag & 128) == 0;
        (on_battery, has_battery)
    } else {
        (false, false)
    }
}

fn probe_display() -> (u32, (u32, u32), u32) {
    use windows_sys::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};
    use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;

    // SAFETY: DEVMODEW is plain POD; dmSize is set to its exact size.
    let mut dm: DEVMODEW = unsafe { std::mem::zeroed() };
    dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
    // SAFETY: null device name queries the primary display; `dm` has valid dmSize.
    let ok = unsafe { EnumDisplaySettingsW(ptr::null(), ENUM_CURRENT_SETTINGS, &mut dm) } != 0;
    let hz = if ok && dm.dmDisplayFrequency > 1 { dm.dmDisplayFrequency } else { 60 };
    let res = if ok && dm.dmPelsWidth > 0 && dm.dmPelsHeight > 0 {
        (dm.dmPelsWidth, dm.dmPelsHeight)
    } else {
        (1920, 1080)
    };
    // SAFETY: GetDpiForSystem takes no arguments and returns 0 or system DPI.
    let dpi_raw = unsafe { GetDpiForSystem() };
    let dpi = if dpi_raw == 0 { 96 } else { dpi_raw };
    let dpi_percent = ((dpi * 100 + 48) / 96).max(100);
    (hz, res, dpi_percent)
}

fn probe_os_version() -> (u32, u32) {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

    #[repr(C)]
    struct OsVersionInfoW {
        dw_os_version_info_size: u32,
        dw_major_version: u32,
        dw_minor_version: u32,
        dw_build_number: u32,
        dw_platform_id: u32,
        sz_csd_version: [u16; 128],
    }

    let ntdll: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
    // SAFETY: NUL-terminated UTF-16 module name; `ntdll.dll` is always loaded in every Win32 process.
    let hmod = unsafe { GetModuleHandleW(ntdll.as_ptr()) };
    if !hmod.is_null() {
        // SAFETY: `hmod` is valid and `"RtlGetVersion\0"` is NUL-terminated ASCII.
        if let Some(proc_fn) = unsafe { GetProcAddress(hmod, c"RtlGetVersion".as_ptr().cast()) } {
            type RtlGetVersionFn = unsafe extern "system" fn(*mut OsVersionInfoW) -> i32;
            // SAFETY: `RtlGetVersion` has exact `extern "system" fn(*mut OsVersionInfoW) -> NTSTATUS` ABI.
            let rtl_get_version: RtlGetVersionFn = unsafe { std::mem::transmute(proc_fn) };
            let mut info = OsVersionInfoW {
                dw_os_version_info_size: std::mem::size_of::<OsVersionInfoW>() as u32,
                dw_major_version: 0,
                dw_minor_version: 0,
                dw_build_number: 0,
                dw_platform_id: 0,
                sz_csd_version: [0; 128],
            };
            // SAFETY: `info` has initialized `dw_os_version_info_size` matching `OsVersionInfoW`.
            if unsafe { rtl_get_version(&mut info) } == 0 && info.dw_build_number > 0 {
                return (info.dw_major_version, info.dw_build_number);
            }
        }
    }

    // Registry fallback
    let major = elevation::reg_read_value(WIN_CURRENT_VER_KEY, "CurrentMajorVersionNumber")
        .ok()
        .and_then(|s| s.dword)
        .unwrap_or(10);
    let build = elevation::reg_read_value(WIN_CURRENT_VER_KEY, "CurrentBuildNumber")
        .ok()
        .and_then(|s| s.text)
        .and_then(|t| t.trim().parse::<u32>().ok())
        .unwrap_or(0);
    (major, build)
}

fn probe_hags_enabled() -> bool {
    elevation::reg_read_value(HAGS_REG_KEY, "HwSchMode")
        .ok()
        .is_some_and(|s| s.existed && s.dword == Some(2))
}

fn probe_game_mode_enabled() -> bool {
    let auto = elevation::reg_read_value(GAME_BAR_REG_KEY, "AutoGameModeEnabled").ok();
    if let Some(s) = auto.as_ref().filter(|s| s.existed) {
        return s.dword != Some(0);
    }
    let allow = elevation::reg_read_value(GAME_BAR_REG_KEY, "AllowAutoGameMode").ok();
    if let Some(s) = allow.as_ref().filter(|s| s.existed) {
        return s.dword != Some(0);
    }
    // Windows 10 1809+ and Windows 11 enable Game Mode by default when the key is absent.
    true
}

fn probe_power_plan() -> (String, String) {
    let guid = elevation::reg_read_value(POWER_SCHEMES_KEY, "ActivePowerScheme")
        .ok()
        .and_then(|s| s.text)
        .or_else(|| {
            elevation::reg_read_value(DEFAULT_POWER_SCHEMES_KEY, "ActivePowerScheme")
                .ok()
                .and_then(|s| s.text)
        })
        .map(|s| s.trim().trim_matches(|c| c == '{' || c == '}').to_ascii_lowercase())
        .unwrap_or_default();

    let friendly = if !guid.is_empty() {
        let sub = format!(r"{POWER_SCHEMES_KEY}\{guid}");
        elevation::reg_read_value(&sub, "FriendlyName")
            .ok()
            .and_then(|s| s.text)
            .or_else(|| {
                let def_sub = format!(r"{DEFAULT_POWER_SCHEMES_KEY}\{guid}");
                elevation::reg_read_value(&def_sub, "FriendlyName").ok().and_then(|s| s.text)
            })
    } else {
        None
    };

    let name = resolve_power_plan_name(&guid, friendly.as_deref());
    (guid, name)
}

fn probe_gpus_dxgi() -> Vec<GpuInfo> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE};

    // SAFETY: `CreateDXGIFactory1` is a standard DXGI entry point with no preconditions.
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut idx = 0u32;
    loop {
        // SAFETY: `factory` is a valid COM pointer; loop stops on first error (`DXGI_ERROR_NOT_FOUND`).
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(idx) }) else {
            break;
        };
        idx += 1;
        // SAFETY: `adapter` is a valid COM pointer from `EnumAdapters1`.
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        let name = clean_hw_string(&String::from_utf16_lossy(&desc.Description[..end]));
        if name.is_empty() {
            continue;
        }
        let vendor_id = desc.VendorId;
        let is_software = (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0
            || vendor_id == 0x1414
            || name.to_ascii_lowercase().contains("basic render driver");
        let vram_mb = (desc.DedicatedVideoMemory as u64) / (1024 * 1024);
        let vendor = classify_gpu_vendor(vendor_id, &name);
        let is_integrated = classify_integrated_gpu(vendor, &name, vram_mb, is_software);
        // Deduplicate identical adapters exposed across linked paths
        if out.iter().any(|g: &GpuInfo| g.name.eq_ignore_ascii_case(&name) && g.vram_mb == vram_mb) {
            continue;
        }
        out.push(GpuInfo { name, vendor, vendor_id, vram_mb, is_integrated, is_software });
    }
    out
}

fn probe_gpus_registry_fallback() -> Vec<GpuInfo> {
    let Ok(subkeys) = elevation::reg_enum_subkeys(gpu::DISPLAY_CLASS_KEY) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for sub in subkeys {
        if !sub.starts_with('0') || sub.len() != 4 || !sub.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let key = format!(r"{}\{sub}", gpu::DISPLAY_CLASS_KEY);
        let Some(name) = elevation::reg_read_value(&key, "DriverDesc")
            .ok()
            .and_then(|s| s.text)
            .map(|s| clean_hw_string(&s))
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let vram_bytes = elevation::reg_read_value(&key, "HardwareInformation.qwMemorySize")
            .ok()
            .and_then(|s| {
                s.bytes
                    .as_deref()
                    .and_then(|b| b.get(..8))
                    .map(|b| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
                    .or_else(|| s.dword.map(u64::from))
            })
            .or_else(|| {
                elevation::reg_read_value(&key, "HardwareInformation.MemorySize")
                    .ok()
                    .and_then(|s| {
                        s.dword.map(u64::from).or_else(|| {
                            s.bytes
                                .as_deref()
                                .and_then(|b| b.get(..4))
                                .map(|b| u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])))
                        })
                    })
            })
            .unwrap_or(0);
        let vram_mb = vram_bytes / (1024 * 1024);
        let is_software = name.to_ascii_lowercase().contains("basic display");
        let vendor = classify_gpu_vendor(0, &name);
        let is_integrated = classify_integrated_gpu(vendor, &name, vram_mb, is_software);
        out.push(GpuInfo { name, vendor, vendor_id: 0, vram_mb, is_integrated, is_software });
    }
    out
}

fn probe_gpus() -> Vec<GpuInfo> {
    let mut gpus = probe_gpus_dxgi();
    let has_real = gpus.iter().any(|g| !g.is_software);
    if !has_real {
        let reg_gpus = probe_gpus_registry_fallback();
        if !reg_gpus.is_empty() {
            gpus = reg_gpus;
        }
    } else {
        gpus.retain(|g| !g.is_software);
    }
    // Discrete first, then highest VRAM first, for stable `primary_gpu()`.
    gpus.sort_by(|a, b| {
        a.is_software
            .cmp(&b.is_software)
            .then(a.is_integrated.cmp(&b.is_integrated))
            .then(b.vram_mb.cmp(&a.vram_mb))
    });
    gpus
}

fn probe_free_disk_mb() -> u64 {
    let app_dir = crate::settings::app_dir();
    let probe_dir = if app_dir.exists() {
        app_dir
    } else if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        std::path::PathBuf::from(local)
    } else {
        std::path::PathBuf::from(r"C:\")
    };
    crate::win::free_disk_space(&probe_dir).map_or(0, |b| b / (1024 * 1024))
}

/// Probes the host machine's CPU, RAM, GPUs (DXGI + Registry fallback), primary monitor,
/// power/battery state, Windows build, HAGS, Game Mode, Power Plan, and free disk space.
pub fn probe_hardware() -> HardwareProfile {
    let cpu_name = probe_cpu_name();
    let (physical_cores, logical_cpus) = probe_cpu_cores();
    let (ram_total_mb, ram_avail_mb) = probe_ram_mb();
    let gpus = probe_gpus();
    let has_discrete_gpu = gpus.iter().any(|g| !g.is_integrated && !g.is_software);
    let is_hybrid_gpu = has_discrete_gpu && gpus.iter().any(|g| g.is_integrated && !g.is_software);
    let (primary_hz, primary_res, dpi_percent) = probe_display();
    let (on_battery, has_battery) = probe_power_status();
    let (win_major, win_build) = probe_os_version();
    let is_win11 = win_build >= 22_000;
    let hags_enabled = probe_hags_enabled();
    let game_mode_enabled = probe_game_mode_enabled();
    let (power_plan_guid, power_plan_name) = probe_power_plan();
    let free_disk_mb = probe_free_disk_mb();

    HardwareProfile {
        cpu_name,
        physical_cores,
        logical_cpus,
        ram_total_mb,
        ram_avail_mb,
        gpus,
        has_discrete_gpu,
        is_hybrid_gpu,
        primary_hz,
        primary_res,
        dpi_percent,
        on_battery,
        has_battery,
        win_major,
        win_build,
        is_win11,
        hags_enabled,
        game_mode_enabled,
        power_plan_guid,
        power_plan_name,
        free_disk_mb,
    }
}

/// Checks whether Windows `DirectX\UserGpuPreferences` currently pins `roblox_exe` to High Performance (`GpuPreference=2;`).
pub fn probe_gpu_high_perf_active(roblox_exe: Option<&Path>) -> bool {
    let Some(exe) = roblox_exe else {
        return false;
    };
    let exe_str = exe.to_string_lossy().replace('/', "\\");
    elevation::reg_read_value(USER_GPU_PREFS_KEY, &exe_str)
        .ok()
        .is_some_and(|s| s.existed && s.text.as_deref().is_some_and(|v| v.contains(GPU_PREF_HIGH_PERF)))
}

/// Probes current Windows Optimizer tweak states from BOTH `optimizer-state.json` snapshots
/// and live HKCU/HKLM registry values so already-applied settings never cause false positives.
pub fn probe_optimizer_states(hw: &HardwareProfile) -> BTreeMap<String, bool> {
    let state = optimizer::load_state(&optimizer::state_path()).unwrap_or_default();
    let mut out = BTreeMap::new();

    for tweak in optimizer::TWEAKS {
        if state.features.contains_key(tweak.id) {
            out.insert(tweak.id.to_owned(), true);
            continue;
        }
        let active = match tweak.id {
            "GameMode" => hw.game_mode_enabled,
            "HardwareAcceleratedGpuScheduling" => hw.hags_enabled,
            "PerformancePowerPlan" => hw.is_power_plan_performance(),
            "DisableTelemetry" => {
                let reg_ok = tweak.reg.iter().all(|spec| {
                    elevation::reg_read_value(spec.path, spec.name)
                        .ok()
                        .is_some_and(|s| s.matches_write(&spec.value.to_write_value()))
                });
                let diag_disabled = elevation::reg_read_value(
                    r"HKLM\SYSTEM\CurrentControlSet\Services\DiagTrack",
                    "Start",
                )
                .ok()
                .is_some_and(|s| !s.existed || s.dword == Some(4));
                reg_ok && diag_disabled
            }
            _ if tweak.extra == ExtraAction::None
                && tweak.services.is_empty()
                && tweak.tasks.is_empty()
                && !tweak.reg.is_empty() =>
            {
                tweak.reg.iter().all(|spec| {
                    elevation::reg_read_value(spec.path, spec.name)
                        .ok()
                        .is_some_and(|s| s.matches_write(&spec.value.to_write_value()))
                })
            }
            _ => false,
        };
        out.insert(tweak.id.to_owned(), active);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_gpu_vendors_and_integrated_vs_discrete() {
        assert_eq!(classify_gpu_vendor(0x10DE, "Unknown"), GpuVendor::Nvidia);
        assert_eq!(classify_gpu_vendor(0x1002, "Unknown"), GpuVendor::Amd);
        assert_eq!(classify_gpu_vendor(0x8086, "Unknown"), GpuVendor::Intel);
        assert_eq!(classify_gpu_vendor(0, "NVIDIA GeForce RTX 4070"), GpuVendor::Nvidia);
        assert_eq!(classify_gpu_vendor(0, "AMD Radeon RX 7800 XT"), GpuVendor::Amd);
        assert_eq!(classify_gpu_vendor(0, "Intel(R) UHD Graphics 630"), GpuVendor::Intel);

        assert!(!classify_integrated_gpu(GpuVendor::Nvidia, "NVIDIA GeForce RTX 4070", 12288, false));
        assert!(classify_integrated_gpu(GpuVendor::Intel, "Intel(R) UHD Graphics 620", 128, false));
        assert!(!classify_integrated_gpu(GpuVendor::Intel, "Intel(R) Arc(TM) A750 Graphics", 8192, false));
        assert!(classify_integrated_gpu(GpuVendor::Amd, "AMD Radeon(TM) Graphics", 512, false));
        assert!(!classify_integrated_gpu(GpuVendor::Amd, "AMD Radeon RX 6700 XT", 12288, false));
        assert!(classify_integrated_gpu(GpuVendor::Other, "Microsoft Basic Render Driver", 0, true));
    }

    #[test]
    fn resolves_power_plan_guids_and_indirect_friendly_names() {
        assert_eq!(resolve_power_plan_name(GUID_BALANCED, None), "Balanced");
        assert_eq!(resolve_power_plan_name(GUID_HIGH_PERF, None), "High Performance");
        assert_eq!(resolve_power_plan_name(GUID_ULTIMATE_PERF, None), "Ultimate Performance");
        assert_eq!(resolve_power_plan_name(GUID_POWER_SAVER, None), "Power Saver");
        assert_eq!(
            resolve_power_plan_name("11111111-2222-3333-4444-555555555555", Some("@%SystemRoot%\\system32\\powrprof.dll,-15,Custom Gaming")),
            "Custom Gaming"
        );
        assert_eq!(
            resolve_power_plan_name("11111111-2222-3333-4444-555555555555", Some("My Turbo Plan")),
            "My Turbo Plan"
        );
    }

    #[test]
    fn cleans_whitespace_and_computes_hardware_tiers() {
        assert_eq!(clean_hw_string("Intel(R)   Core(TM)   i7-12700K   "), "Intel(R) Core(TM) i7-12700K");

        let low = HardwareProfile {
            cpu_name: "Intel Core i5-8250U".into(),
            physical_cores: 4,
            logical_cpus: 8,
            ram_total_mb: 8_192,
            ram_avail_mb: 2_400,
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
            power_plan_guid: GUID_BALANCED.into(),
            power_plan_name: "Balanced".into(),
            free_disk_mb: 40_000,
        };
        assert_eq!(low.tier(), HardwareTier::Low);
        assert!(low.is_laptop());
        assert!(!low.is_power_plan_performance());
        assert_eq!(low.os_label(), "Windows 10 (Build 19045)");

        let high = HardwareProfile {
            cpu_name: "AMD Ryzen 7 7800X3D".into(),
            physical_cores: 8,
            logical_cpus: 16,
            ram_total_mb: 32_768,
            ram_avail_mb: 22_000,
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
            hags_enabled: true,
            game_mode_enabled: true,
            power_plan_guid: GUID_ULTIMATE_PERF.into(),
            power_plan_name: "Ultimate Performance".into(),
            free_disk_mb: 500_000,
        };
        assert_eq!(high.tier(), HardwareTier::Enthusiast);
        assert!(!high.is_laptop());
        assert!(high.is_power_plan_performance());
        assert_eq!(high.os_label(), "Windows 11 (Build 26100)");
    }

    #[test]
    fn live_probe_hardware_returns_sane_host_metrics() {
        let hw = probe_hardware();
        assert!(!hw.cpu_name.is_empty());
        assert!(hw.physical_cores >= 1);
        assert!(hw.logical_cpus >= hw.physical_cores);
        assert!(hw.ram_total_mb >= 512, "expected host RAM >= 512 MB, got {}", hw.ram_total_mb);
        assert!(hw.primary_hz >= 30, "expected valid refresh rate, got {}", hw.primary_hz);
        assert!(hw.primary_res.0 >= 640 && hw.primary_res.1 >= 480);
        assert!(hw.dpi_percent >= 100);
        assert!(hw.win_build >= 10_240, "expected Windows 10/11 build, got {}", hw.win_build);
        assert_eq!(hw.is_win11, hw.win_build >= 22_000);
    }
}
