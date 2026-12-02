//! GPU profile management:
//! - HKCU `DirectX\UserGpuPreferences` high-performance GPU preference tracking (`gpuPerfPrefPaths`).
//! - Pure-Rust NVIDIA `.nip` XML generator (`%APPDATA%\Muttstrap\GpuProfiles\muttstrap-nvidia.nip`).
//! - AMD `LodAdj` registry manager (`--gpu-amd on|off`) with mandatory unreadable-backup recovery guard.
use crate::log;
use crate::settings::{self, Settings};
use crate::win::elevation::{
    self, RegSnapshotValue, RegWriteValue,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const LOG_CAT: &str = "Gpu";
pub const USER_GPU_PREFS_KEY: &str = r"HKCU\Software\Microsoft\DirectX\UserGpuPreferences";
pub const GPU_PREF_HIGH_PERF: &str = "GpuPreference=2;";
pub const DISPLAY_CLASS_KEY: &str = r"HKLM\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";
pub const UNREADABLE_AMD_BACKUP_ERR: &str = "the existing AMD LOD backup is unreadable; it was kept for recovery";

/// `%APPDATA%\Muttstrap\GpuProfiles`
pub fn gpu_profiles_dir() -> PathBuf {
    settings::app_dir().join("GpuProfiles")
}

/// `%APPDATA%\Muttstrap\GpuProfiles\muttstrap-nvidia.nip`
pub fn nvidia_nip_path() -> PathBuf {
    gpu_profiles_dir().join("muttstrap-nvidia.nip")
}

/// `%APPDATA%\Muttstrap\GpuProfiles\amd-lod-backup.json`
pub fn amd_backup_path() -> PathBuf {
    gpu_profiles_dir().join("amd-lod-backup.json")
}

/// Abstract registry backend so GPU preference & AMD `LodAdj` logic can be unit-tested offline.
pub trait GpuRegBackend {
    fn read_value(&self, path: &str, name: &str) -> Result<RegSnapshotValue, String>;
    fn write_and_verify(&self, path: &str, name: &str, val: &RegWriteValue) -> Result<(), String>;
    fn restore_value(&self, snap: &RegSnapshotValue) -> Result<(), String>;
    fn delete_value(&self, path: &str, name: &str) -> Result<(), String>;
    fn enum_subkeys(&self, path: &str) -> Result<Vec<String>, String>;
}

pub struct Win32GpuRegBackend;

impl GpuRegBackend for Win32GpuRegBackend {
    fn read_value(&self, path: &str, name: &str) -> Result<RegSnapshotValue, String> {
        elevation::reg_read_value(path, name)
    }

    fn write_and_verify(&self, path: &str, name: &str, val: &RegWriteValue) -> Result<(), String> {
        elevation::reg_write_and_verify(path, name, val)
    }

    fn restore_value(&self, snap: &RegSnapshotValue) -> Result<(), String> {
        elevation::reg_restore_value(snap)
    }

    fn delete_value(&self, path: &str, name: &str) -> Result<(), String> {
        elevation::reg_delete_value(path, name)
    }

    fn enum_subkeys(&self, path: &str) -> Result<Vec<String>, String> {
        elevation::reg_enum_subkeys(path)
    }
}

// ---- 1. Windows DirectX UserGpuPreferences (HKCU) ----

/// Reads previously tracked `gpuPerfPrefPaths` from a `settings.json` file on disk.
pub fn read_tracked_gpu_paths(settings_path: &Path) -> Vec<String> {
    let Ok(bytes) = fs::read(settings_path) else { return Vec::new() };
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(body) else { return Vec::new() };
    map.get("gpuPerfPrefPaths")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Applies or removes `HKCU\Software\Microsoft\DirectX\UserGpuPreferences\<exe>` = `GpuPreference=2;`,
/// recording applied paths in `settings.json -> gpuPerfPrefPaths` for exact cleanup on `Default`.
pub fn set_user_gpu_preference_with(
    backend: &dyn GpuRegBackend,
    store: &Settings,
    settings_path: &Path,
    roblox_exe: Option<&Path>,
    high_perf: bool,
) -> Result<(), String> {
    let mut tracked = read_tracked_gpu_paths(settings_path);
    if high_perf {
        let Some(exe) = roblox_exe else {
            return Ok(());
        };
        let exe_str = exe.to_string_lossy().replace('/', "\\");
        backend.write_and_verify(USER_GPU_PREFS_KEY, &exe_str, &RegWriteValue::Sz(GPU_PREF_HIGH_PERF.into()))?;
        if !tracked.iter().any(|p| p.eq_ignore_ascii_case(&exe_str)) {
            tracked.push(exe_str);
        }
        store.set("gpuPerfPrefPaths", Value::Array(tracked.into_iter().map(Value::String).collect()));
        let _ = store.save();
        Ok(())
    } else {
        if tracked.is_empty() {
            return Ok(());
        }
        let mut errors = Vec::new();
        let mut remaining = Vec::new();
        for p in tracked {
            if let Err(e) = backend.delete_value(USER_GPU_PREFS_KEY, &p) {
                errors.push(e);
                remaining.push(p);
            }
        }
        if let Some(exe) = roblox_exe {
            let exe_str = exe.to_string_lossy().replace('/', "\\");
            if let Err(e) = backend.delete_value(USER_GPU_PREFS_KEY, &exe_str) {
                errors.push(e);
            }
        }
        store.set("gpuPerfPrefPaths", Value::Array(remaining.into_iter().map(Value::String).collect()));
        let _ = store.save();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

pub fn set_user_gpu_preference(store: &Settings, roblox_exe: Option<&Path>, high_perf: bool) -> Result<(), String> {
    set_user_gpu_preference_with(&Win32GpuRegBackend, store, &Settings::default_path(), roblox_exe, high_perf)
}

// ---- 2. Pure-Rust NVIDIA `.nip` XML Profile Generator ----

/// Options controlling which NVIDIA driver profile settings are emitted into `muttstrap-nvidia.nip`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NvidiaNipOptions {
    pub max_performance: bool,
    pub no_texture: bool,
    pub ansel_freestyle: bool,
}

#[derive(Clone, Copy)]
struct NipSetting {
    id: u32,
    name: &'static str,
    value: u32,
}

/// NVIDIA Ansel / Freestyle overlay enablement for Roblox (`Alt+F3` game filters, zero DLL injection).
const NVIDIA_ANSEL_FREESTYLE_ON: &[NipSetting] = &[
    NipSetting { id: 0x1033_cec1, name: "Ansel - Enable (0x1033cec1)", value: 1 },
    NipSetting { id: 0x1033_dcd2, name: "Ansel - Allow (0x1033dcd2)", value: 1 },
    NipSetting { id: 0x1033_dcd3, name: "Ansel - Allowlisted (0x1033dcd3)", value: 1 },
    NipSetting { id: 0x1033_dcd1, name: "Ansel flags for enabled applications (0x1033dcd1)", value: 4 },
];

/// Max Performance profile settings (Spec #8 & Atlas 8).
const NVIDIA_PERF_ON: &[NipSetting] = &[
    NipSetting { id: 0x1057_eb71, name: "Power management mode (0x1057eb71)", value: 1 },
    NipSetting { id: 0x20c1_221e, name: "Threaded optimization (0x20c1221e)", value: 1 },
    NipSetting { id: 0x007b_a09e, name: "Maximum pre-rendered frames (0x7ba09e)", value: 1 },
    NipSetting { id: 0x1083_5000, name: "Ultra Low Latency (0x10835000)", value: 1 },
    NipSetting { id: 0x00ce_2691, name: "Texture filtering - Quality (0xce2691)", value: 4_294_967_286 },
    NipSetting { id: 0x0084_cd70, name: "Texture filtering - Anisotropic filter optimization (0x84cd70)", value: 1 },
    NipSetting { id: 0x00e7_3211, name: "Texture filtering - Anisotropic sample optimization (0xe73211)", value: 1 },
];

/// No Texture LOD settings (Spec #8 & Atlas 8).
const NVIDIA_NO_TEXTURE_ON: &[NipSetting] = &[
    NipSetting { id: 0x0019_bb68, name: "Texture filtering - Negative LOD bias (0x19bb68)", value: 1 },
    NipSetting { id: 0x0073_8e8f, name: "Texture filtering - Driver Controlled LOD Bias DX (0x738e8f)", value: 255 },
    NipSetting { id: 0x2040_3f79, name: "Texture filtering - LOD Bias OGL (0x20403f79)", value: 255 },
    NipSetting { id: 0x0063_8e8f, name: "Texture filtering - Driver Controlled LOD Bias (0x638e8f)", value: 0 },
    NipSetting { id: 0x00ce_2691, name: "Texture filtering - Quality (0xce2691)", value: 4_294_967_286 },
    NipSetting { id: 0x0084_cd70, name: "Texture filtering - Anisotropic filter optimization (0x84cd70)", value: 1 },
    NipSetting { id: 0x00e7_3211, name: "Texture filtering - Anisotropic sample optimization (0xe73211)", value: 1 },
    NipSetting { id: 0x002e_caf2, name: "Texture filtering - Trilinear optimization (0x2ecaf2)", value: 0 },
    NipSetting { id: 0x2079_7d6c, name: "OpenGL rendering quality (0x20797d6c)", value: 20 },
    NipSetting { id: 0x101e_61a9, name: "Anisotropic filtering setting (0x101e61a9)", value: 0 },
    NipSetting { id: 0x10d2_bb16, name: "Anisotropic filtering mode (0x10d2bb16)", value: 1 },
    NipSetting { id: 0x10d4_8a85, name: "Antialiasing - Transparency Supersampling (0x10d48a85)", value: 8 },
];

/// Default/restore values when resetting both Max Performance and No Texture to stock (`0`, trilinear `1`).
const NVIDIA_RESTORE: &[NipSetting] = &[
    NipSetting { id: 0x1057_eb71, name: "Power management mode (0x1057eb71)", value: 0 },
    NipSetting { id: 0x20c1_221e, name: "Threaded optimization (0x20c1221e)", value: 0 },
    NipSetting { id: 0x007b_a09e, name: "Maximum pre-rendered frames (0x7ba09e)", value: 0 },
    NipSetting { id: 0x1083_5000, name: "Ultra Low Latency (0x10835000)", value: 0 },
    NipSetting { id: 0x00ce_2691, name: "Texture filtering - Quality (0xce2691)", value: 0 },
    NipSetting { id: 0x0084_cd70, name: "Texture filtering - Anisotropic filter optimization (0x84cd70)", value: 0 },
    NipSetting { id: 0x00e7_3211, name: "Texture filtering - Anisotropic sample optimization (0xe73211)", value: 0 },
    NipSetting { id: 0x0019_bb68, name: "Texture filtering - Negative LOD bias (0x19bb68)", value: 0 },
    NipSetting { id: 0x0073_8e8f, name: "Texture filtering - Driver Controlled LOD Bias DX (0x738e8f)", value: 0 },
    NipSetting { id: 0x2040_3f79, name: "Texture filtering - LOD Bias OGL (0x20403f79)", value: 0 },
    NipSetting { id: 0x0063_8e8f, name: "Texture filtering - Driver Controlled LOD Bias (0x638e8f)", value: 0 },
    NipSetting { id: 0x002e_caf2, name: "Texture filtering - Trilinear optimization (0x2ecaf2)", value: 1 },
    NipSetting { id: 0x2079_7d6c, name: "OpenGL rendering quality (0x20797d6c)", value: 0 },
    NipSetting { id: 0x101e_61a9, name: "Anisotropic filtering setting (0x101e61a9)", value: 0 },
    NipSetting { id: 0x10d2_bb16, name: "Anisotropic filtering mode (0x10d2bb16)", value: 0 },
    NipSetting { id: 0x10d4_8a85, name: "Antialiasing - Transparency Supersampling (0x10d48a85)", value: 0 },
];

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Generates a valid NVIDIA Profile Inspector `.nip` XML document targeting `robloxplayerbeta.exe`.
pub fn generate_nvidia_nip_xml(opts: NvidiaNipOptions) -> String {
    // Deduplicate settings by ID while preserving deterministic order.
    let mut merged: BTreeMap<u32, (&'static str, u32)> = BTreeMap::new();
    if !opts.max_performance && !opts.no_texture && !opts.ansel_freestyle {
        for s in NVIDIA_RESTORE {
            merged.insert(s.id, (s.name, s.value));
        }
    } else {
        if opts.max_performance {
            for s in NVIDIA_PERF_ON {
                merged.insert(s.id, (s.name, s.value));
            }
        }
        if opts.no_texture {
            for s in NVIDIA_NO_TEXTURE_ON {
                merged.insert(s.id, (s.name, s.value));
            }
        }
        if opts.ansel_freestyle {
            for s in NVIDIA_ANSEL_FREESTYLE_ON {
                merged.insert(s.id, (s.name, s.value));
            }
        }
    }

    let mut xml = String::with_capacity(2048);
    xml.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    xml.push_str("<ArrayOfProfile>\n");
    xml.push_str("  <Profile>\n");
    xml.push_str("    <ProfileName>Roblox</ProfileName>\n");
    xml.push_str("    <Executeables>\n");
    xml.push_str("      <string>robloxplayerbeta.exe</string>\n");
    xml.push_str("    </Executeables>\n");
    xml.push_str("    <Settings>\n");
    for (id, (name, val)) in merged {
        xml.push_str("      <ProfileSetting>\n");
        xml.push_str(&format!("        <SettingNameInfo>{}</SettingNameInfo>\n", xml_escape(name)));
        xml.push_str(&format!("        <SettingID>{id}</SettingID>\n"));
        xml.push_str(&format!("        <SettingValue>{val}</SettingValue>\n"));
        xml.push_str("        <ValueType>Dword</ValueType>\n");
        xml.push_str("      </ProfileSetting>\n");
    }
    xml.push_str("    </Settings>\n");
    xml.push_str("  </Profile>\n");
    xml.push_str("</ArrayOfProfile>\n");
    xml
}

/// Writes `muttstrap-nvidia.nip` atomically and optionally invokes a user-installed
/// `nvidiaProfileInspector.exe` if found in `GpuProfiles\`, `%LOCALAPPDATA%\Muttstrap\`, or `PATH`.
pub fn export_and_maybe_import_nvidia_nip(opts: NvidiaNipOptions) -> Result<(PathBuf, bool), String> {
    let path = nvidia_nip_path();
    let xml = generate_nvidia_nip_xml(opts);
    settings::write_atomic(&path, xml.as_bytes()).map_err(|e| format!("Could not write {}: {e}", path.display()))?;
    log::line(
        LOG_CAT,
        &format!("Exported NVIDIA profile {} (perf={}, noTexture={})", path.display(), opts.max_performance, opts.no_texture),
    );

    if let Some(inspector) = find_user_nvidia_inspector() {
        let nip_str = path.to_string_lossy().into_owned();
        let (code, _, stderr) = elevation::run_hidden(&inspector.to_string_lossy(), &[&nip_str])?;
        if code == 0 {
            log::line(LOG_CAT, "Imported NVIDIA .nip profile via user-installed nvidiaProfileInspector.exe.");
            return Ok((path, true));
        }
        return Err(format!("nvidiaProfileInspector.exe exited with code {code}: {}", stderr.trim()));
    }
    Ok((path, false))
}

fn find_user_nvidia_inspector() -> Option<PathBuf> {
    let candidates = [
        gpu_profiles_dir().join("nvidiaProfileInspector.exe"),
        crate::roblox::local_dir().map(|d| d.join("nvidiaProfileInspector.exe")).unwrap_or_default(),
    ];
    for c in candidates {
        if !c.as_os_str().is_empty() && c.is_file() {
            return Some(c);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let p = dir.join("nvidiaProfileInspector.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

// ---- 3. AMD `LodAdj` Registry Manager + Unreadable Backup Guard ----

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AmdLodBackup {
    pub version: u32,
    pub entries: Vec<RegSnapshotValue>,
}

fn is_amd_marker(text: &str) -> bool {
    let up = text.to_ascii_uppercase();
    up.contains("VEN_1002") || up.contains("ADVANCED MICRO DEVICES") || up.contains("RADEON") || up.contains("AMD")
}

/// Enumerates `HKLM\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-...}\0*` adapters belonging
/// to AMD and returns their `\UMD` subkey paths.
pub fn find_amd_umd_keys(backend: &dyn GpuRegBackend) -> Result<Vec<String>, String> {
    let subkeys = backend.enum_subkeys(DISPLAY_CLASS_KEY)?;
    let mut umd_keys = Vec::new();
    for sub in subkeys {
        if !sub.starts_with('0') || sub.len() != 4 || !sub.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let adapter_key = format!(r"{DISPLAY_CLASS_KEY}\{sub}");
        let mut matched = false;
        for prop in ["DriverDesc", "ProviderName", "MatchingDeviceId", "Driver", "Service"] {
            if let Ok(snap) = backend.read_value(&adapter_key, prop) {
                if snap.existed && snap.text.as_deref().is_some_and(is_amd_marker) {
                    matched = true;
                    break;
                }
            }
        }
        if matched {
            umd_keys.push(format!(r"{adapter_key}\UMD"));
        }
    }
    Ok(umd_keys)
}

/// Validates an existing `amd-lod-backup.json` file.
/// Returns `Ok(None)` when the file does not exist, `Ok(Some(backup))` when valid, and
/// `Err(UNREADABLE_AMD_BACKUP_ERR)` when the file exists but cannot be read or parsed.
pub fn load_amd_backup(backup_path: &Path) -> Result<Option<AmdLodBackup>, String> {
    if !backup_path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(backup_path).map_err(|_| UNREADABLE_AMD_BACKUP_ERR.to_owned())?;
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let parsed: AmdLodBackup = serde_json::from_slice(body).map_err(|_| UNREADABLE_AMD_BACKUP_ERR.to_owned())?;
    if parsed.version == 0 {
        return Err(UNREADABLE_AMD_BACKUP_ERR.to_owned());
    }
    for e in &parsed.entries {
        if elevation::parse_reg_path(&e.path).is_err() || e.name.is_empty() {
            return Err(UNREADABLE_AMD_BACKUP_ERR.to_owned());
        }
        if e.existed && e.kind.is_none() {
            return Err(UNREADABLE_AMD_BACKUP_ERR.to_owned());
        }
    }
    Ok(Some(parsed))
}

/// Applies (`on = true`, writes `LodAdj = "5"`) or restores (`on = false`) AMD UMD `LodAdj` values.
/// Strictly refuses to touch either the backup file or the registry if an existing backup is unreadable!
pub fn apply_amd_lod_with(backend: &dyn GpuRegBackend, backup_path: &Path, on: bool) -> Result<usize, String> {
    // Mandatory unreadable-backup guard BEFORE any file or registry mutation!
    let existing_backup = load_amd_backup(backup_path)?;

    if on {
        let umd_keys = find_amd_umd_keys(backend)?;
        if umd_keys.is_empty() {
            return Err("No AMD display adapter registry keys found.".into());
        }
        if existing_backup.is_none() {
            let mut entries = Vec::with_capacity(umd_keys.len());
            for key in &umd_keys {
                entries.push(backend.read_value(key, "LodAdj")?);
            }
            let backup = AmdLodBackup { version: 1, entries };
            let bytes = serde_json::to_vec_pretty(&backup).map_err(|e| e.to_string())?;
            settings::write_atomic(backup_path, &bytes)
                .map_err(|e| format!("Could not save AMD LOD backup {}: {e}", backup_path.display()))?;
        }
        for key in &umd_keys {
            backend.write_and_verify(key, "LodAdj", &RegWriteValue::Sz("5".into()))?;
        }
        Ok(umd_keys.len())
    } else {
        let Some(backup) = existing_backup else {
            return Ok(0);
        };
        let mut errors = Vec::new();
        for entry in &backup.entries {
            if let Err(e) = backend.restore_value(entry) {
                errors.push(e);
            }
        }
        if errors.is_empty() {
            let _ = fs::remove_file(backup_path);
            Ok(backup.entries.len())
        } else {
            Err(errors.join("; "))
        }
    }
}

/// Requests AMD `LodAdj` apply/restore, elevating via `--gpu-amd on|off` when not already admin.
pub fn set_amd_lod_elevated(on: bool) -> Result<(), String> {
    let mode = if on { "on" } else { "off" };
    if elevation::is_elevated() {
        apply_amd_lod_with(&Win32GpuRegBackend, &amd_backup_path(), on).map(|_| ())
    } else {
        let code = elevation::run_elevated_self(&["--gpu-amd", mode])?;
        if code == 0 {
            Ok(())
        } else {
            Err(crate::optimizer::read_and_clear_helper_error()
                .unwrap_or_else(|| format!("Elevated --gpu-amd {mode} failed (exit code {code})")))
        }
    }
}

/// CLI entrypoint for `--gpu-amd on|off` (called from `src/main.rs::run_headless`).
pub fn handle_amd_cli(args: &[String]) -> i32 {
    crate::optimizer::clear_helper_error();
    let mode = args.get(1).map(|s| s.to_ascii_lowercase());
    let on = match mode.as_deref() {
        Some("on") => true,
        Some("off") => false,
        _ => {
            let msg = "Usage: --gpu-amd on|off";
            crate::optimizer::write_helper_error(msg);
            eprintln!("{msg}");
            return 2;
        }
    };
    match apply_amd_lod_with(&Win32GpuRegBackend, &amd_backup_path(), on) {
        Ok(n) => {
            log::line(LOG_CAT, &format!("AMD LodAdj {} OK ({n} adapter key(s))", if on { "on" } else { "off" }));
            0
        }
        Err(e) => {
            log::line(LOG_CAT, &format!("AMD LodAdj {} FAIL: {e}", if on { "on" } else { "off" }));
            crate::optimizer::write_helper_error(&e);
            eprintln!("{e}");
            1
        }
    }
}

/// Synchronizes GPU preferences & driver profiles from `settings.json` (`gpuPerfMode` / `noTextureMode`).
pub fn sync_from_settings(store: &Settings, roblox_exe: Option<&Path>) -> Result<(), String> {
    let gpu_perf = store.get_str("gpuPerfMode", "Default");
    let high_perf = !gpu_perf.eq_ignore_ascii_case("Default") && !gpu_perf.is_empty();
    let _ = set_user_gpu_preference(store, roblox_exe, high_perf);

    let no_tex_on = store.get_bool("noTextureEnabled", false);
    let no_tex_mode = if no_tex_on { store.get_str("noTextureMode", "Default") } else { "Default".into() };
    let want_nv_perf = gpu_perf.eq_ignore_ascii_case("NVIDIA");
    let want_nv_notex = no_tex_mode.eq_ignore_ascii_case("NVIDIA");
    let prev_brand = store.get_str("gpuDriverProfileBrand", "");

    if want_nv_perf || want_nv_notex {
        export_and_maybe_import_nvidia_nip(NvidiaNipOptions {
            max_performance: want_nv_perf,
            no_texture: want_nv_notex,
            ansel_freestyle: false,
        })?;
        store.set("nvidiaDriverProfileActive", Value::Bool(true));
        store.set("gpuDriverProfileBrand", Value::String("NVIDIA".into()));
        let _ = store.save();
    } else if prev_brand.eq_ignore_ascii_case("NVIDIA") {
        export_and_maybe_import_nvidia_nip(NvidiaNipOptions::default())?;
        store.set("nvidiaDriverProfileActive", Value::Bool(false));
        store.set("gpuDriverProfileBrand", Value::String("Default".into()));
        let _ = store.save();
    }

    let want_amd_notex = no_tex_mode.eq_ignore_ascii_case("AMD");
    if want_amd_notex {
        set_amd_lod_elevated(true)?;
        store.set("gpuDriverProfileBrand", Value::String("AMD".into()));
        let _ = store.save();
    } else if prev_brand.eq_ignore_ascii_case("AMD") || amd_backup_path().exists() {
        set_amd_lod_elevated(false)?;
        if prev_brand.eq_ignore_ascii_case("AMD") {
            store.set("gpuDriverProfileBrand", Value::String("Default".into()));
            let _ = store.save();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::elevation::RegKind;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockGpuReg {
        values: Mutex<BTreeMap<(String, String), RegSnapshotValue>>,
        subkeys: Mutex<BTreeMap<String, Vec<String>>>,
        write_count: Mutex<usize>,
        fail_restore_for: Mutex<Option<String>>,
    }

    impl MockGpuReg {
        fn insert_sz(&self, path: &str, name: &str, text: &str) {
            self.values.lock().unwrap().insert(
                (path.to_ascii_lowercase(), name.to_ascii_lowercase()),
                RegSnapshotValue {
                    path: path.into(),
                    name: name.into(),
                    existed: true,
                    kind: Some(RegKind::Sz),
                    dword: None,
                    text: Some(text.into()),
                    bytes: None,
                },
            );
        }
    }

    impl GpuRegBackend for MockGpuReg {
        fn read_value(&self, path: &str, name: &str) -> Result<RegSnapshotValue, String> {
            elevation::parse_reg_path(path)?;
            let map = self.values.lock().unwrap();
            Ok(map
                .get(&(path.to_ascii_lowercase(), name.to_ascii_lowercase()))
                .cloned()
                .unwrap_or_else(|| RegSnapshotValue::missing(path, name)))
        }

        fn write_and_verify(&self, path: &str, name: &str, val: &RegWriteValue) -> Result<(), String> {
            elevation::parse_reg_path(path)?;
            *self.write_count.lock().unwrap() += 1;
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
            self.values
                .lock()
                .unwrap()
                .insert((path.to_ascii_lowercase(), name.to_ascii_lowercase()), snap);
            Ok(())
        }

        fn restore_value(&self, snap: &RegSnapshotValue) -> Result<(), String> {
            if self.fail_restore_for.lock().unwrap().as_deref() == Some(snap.path.as_str()) {
                return Err("simulated restore failure".into());
            }
            if !snap.existed {
                self.delete_value(&snap.path, &snap.name)
            } else {
                self.write_and_verify(&snap.path, &snap.name, &snap.to_write_value()?)
            }
        }

        fn delete_value(&self, path: &str, name: &str) -> Result<(), String> {
            elevation::parse_reg_path(path)?;
            self.values
                .lock()
                .unwrap()
                .remove(&(path.to_ascii_lowercase(), name.to_ascii_lowercase()));
            Ok(())
        }

        fn enum_subkeys(&self, path: &str) -> Result<Vec<String>, String> {
            elevation::parse_reg_path(path)?;
            Ok(self.subkeys.lock().unwrap().get(&path.to_ascii_lowercase()).cloned().unwrap_or_default())
        }
    }

    #[test]
    fn nvidia_nip_xml_generates_valid_perf_and_no_texture_profiles() {
        // Max Performance only
        let perf_xml = generate_nvidia_nip_xml(NvidiaNipOptions {
            max_performance: true,
            ..Default::default()
        });
        let doc = roxmltree::Document::parse(&perf_xml).expect("valid perf XML");
        assert_eq!(doc.root_element().tag_name().name(), "ArrayOfProfile");
        assert!(perf_xml.contains("<string>robloxplayerbeta.exe</string>"));
        for expected_id in [0x1057_eb71u32, 0x20c1_221e, 0x007b_a09e, 0x1083_5000, 0x00ce_2691, 0x0084_cd70, 0x00e7_3211] {
            assert!(perf_xml.contains(&format!("<SettingID>{expected_id}</SettingID>")), "missing perf ID {expected_id:#x}");
        }
        assert!(perf_xml.contains("<SettingValue>4294967286</SettingValue>"));

        // No Texture + Perf combined (no duplicate SettingIDs)
        let both_xml = generate_nvidia_nip_xml(NvidiaNipOptions {
            max_performance: true,
            no_texture: true,
            ansel_freestyle: false,
        });
        let both_doc = roxmltree::Document::parse(&both_xml).expect("valid combined XML");
        let ids: Vec<&str> = both_doc
            .descendants()
            .filter(|n| n.has_tag_name("SettingID"))
            .filter_map(|n| n.text())
            .collect();
        let unique: std::collections::HashSet<&str> = ids.iter().copied().collect();
        assert_eq!(ids.len(), unique.len(), "shared SettingIDs must be deduplicated");
        for expected_id in [0x0019_bb68u32, 0x0073_8e8f, 0x2040_3f79, 0x10d2_bb16, 0x10d4_8a85] {
            assert!(both_xml.contains(&format!("<SettingID>{expected_id}</SettingID>")), "missing LOD ID {expected_id:#x}");
        }
        assert!(both_xml.contains("<SettingValue>255</SettingValue>"));

        // Restore profile
        let restore_xml = generate_nvidia_nip_xml(NvidiaNipOptions::default());
        roxmltree::Document::parse(&restore_xml).expect("valid restore XML");
        assert!(restore_xml.contains("<SettingID>7573135</SettingID>\n        <SettingValue>0</SettingValue>"));

        // NVIDIA Freestyle / Ansel profile
        let freestyle_xml = generate_nvidia_nip_xml(NvidiaNipOptions {
            ansel_freestyle: true,
            ..Default::default()
        });
        roxmltree::Document::parse(&freestyle_xml).expect("valid freestyle XML");
        for expected_id in [0x1033_cec1u32, 0x1033_dcd2, 0x1033_dcd3, 0x1033_dcd1] {
            assert!(
                freestyle_xml.contains(&format!("<SettingID>{expected_id}</SettingID>")),
                "missing Ansel/Freestyle ID {expected_id:#x}"
            );
        }
        assert!(freestyle_xml.contains("<SettingValue>4</SettingValue>"));
    }

    #[test]
    fn amd_unreadable_backup_returns_error_and_leaves_corrupt_file_and_registry_intact() {
        let dir = std::env::temp_dir().join(format!("muttstrap-gpu-corrupt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let backup = dir.join("amd-lod-backup.json");
        let corrupt_bytes = b"{not valid json!! \x00 broken";
        fs::write(&backup, corrupt_bytes).unwrap();

        let mock = MockGpuReg::default();
        mock.subkeys
            .lock()
            .unwrap()
            .insert(DISPLAY_CLASS_KEY.to_ascii_lowercase(), vec!["0000".into()]);
        mock.insert_sz(&format!(r"{DISPLAY_CLASS_KEY}\0000"), "ProviderName", "Advanced Micro Devices, Inc.");

        for on in [true, false] {
            let err = apply_amd_lod_with(&mock, &backup, on).unwrap_err();
            assert_eq!(err, UNREADABLE_AMD_BACKUP_ERR);
            assert_eq!(fs::read(&backup).unwrap(), corrupt_bytes, "corrupt backup must stay byte-for-byte intact");
            assert_eq!(*mock.write_count.lock().unwrap(), 0, "registry must not be touched when backup is unreadable");
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn amd_lod_snapshot_apply_and_exact_restore() {
        let dir = std::env::temp_dir().join(format!("muttstrap-gpu-amd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let backup = dir.join("amd-lod-backup.json");

        let mock = MockGpuReg::default();
        mock.subkeys
            .lock()
            .unwrap()
            .insert(DISPLAY_CLASS_KEY.to_ascii_lowercase(), vec!["0000".into(), "0001".into()]);
        let k0 = format!(r"{DISPLAY_CLASS_KEY}\0000");
        let k1 = format!(r"{DISPLAY_CLASS_KEY}\0001");
        mock.insert_sz(&k0, "MatchingDeviceId", r"PCI\VEN_1002&DEV_73BF");
        mock.insert_sz(&format!(r"{k0}\UMD"), "LodAdj", "0");
        mock.insert_sz(&k1, "DriverDesc", "NVIDIA GeForce RTX 4090"); // non-AMD -> skipped

        assert_eq!(apply_amd_lod_with(&mock, &backup, true).unwrap(), 1);
        assert!(backup.exists());
        assert_eq!(mock.read_value(&format!(r"{k0}\UMD"), "LodAdj").unwrap().text.as_deref(), Some("5"));
        assert_eq!(mock.read_value(&format!(r"{k0}\UMD"), "LodAdj").unwrap().kind, Some(RegKind::Sz));

        // Second apply must keep original baseline "0" in backup
        assert_eq!(apply_amd_lod_with(&mock, &backup, true).unwrap(), 1);
        let saved = load_amd_backup(&backup).unwrap().unwrap();
        assert_eq!(saved.entries[0].text.as_deref(), Some("0"));

        // Restore puts "0" back and deletes backup
        assert_eq!(apply_amd_lod_with(&mock, &backup, false).unwrap(), 1);
        assert_eq!(mock.read_value(&format!(r"{k0}\UMD"), "LodAdj").unwrap().text.as_deref(), Some("0"));
        assert!(!backup.exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn user_gpu_preferences_tracks_and_removes_paths() {
        let dir = std::env::temp_dir().join(format!("muttstrap-gpu-pref-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sp = dir.join("settings.json");
        let store = Settings::open(sp.clone());
        let mock = MockGpuReg::default();
        let exe = PathBuf::from(r"C:\Users\Test\AppData\Local\Muttstrap\version\version-123\RobloxPlayerBeta.exe");

        set_user_gpu_preference_with(&mock, &store, &sp, Some(&exe), true).unwrap();
        let snap = mock.read_value(USER_GPU_PREFS_KEY, &exe.to_string_lossy()).unwrap();
        assert_eq!(snap.text.as_deref(), Some(GPU_PREF_HIGH_PERF));
        assert_eq!(read_tracked_gpu_paths(&sp), vec![exe.to_string_lossy().to_string()]);

        set_user_gpu_preference_with(&mock, &store, &sp, Some(&exe), false).unwrap();
        assert!(!mock.read_value(USER_GPU_PREFS_KEY, &exe.to_string_lossy()).unwrap().existed);
        assert!(read_tracked_gpu_paths(&sp).is_empty());
        fs::remove_dir_all(&dir).ok();
    }
}
