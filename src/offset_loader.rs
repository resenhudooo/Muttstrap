//! Multi-source remote `FFlags.hpp` offset loader, captive-portal validator, Format A/B parser,
//! rolling per-build disk cache, and `.hpp`/`.json`/`.txt` exporter.
use crate::offset_discovery::{DiscoveredFlag, FlagValueType, StructOffsets, RVA_MAX, RVA_MIN};
use crate::{http, log, settings};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LOG_CAT: &str = "Offsets";
const MAX_BODY_BYTES: usize = 5 * 1024 * 1024;
const MIN_VALID_FLAGS: usize = 500;
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const HISTORY_KEEP: usize = 3;

/// Multi-tier remote `FFlags.hpp` offset chain with local fallback mirror.
/// Mirror endpoints under `4anti/Roblox-Offsets-ALL/main/endpoints/` require sibling `meta.json`
/// `"verified": true` (bypassable via `FFM_TRUST_MIRROR=1`).
pub const REMOTE_SOURCES: [(&str, &str); 10] = [
    ("imtheo_dev", "https://dev.imtheo.lol/Offsets/FFlags.hpp"),
    ("imtheo_stable", "https://offsets.imtheo.lol/FFlags.hpp"),
    (
        "mirror_imtheo",
        "https://raw.githubusercontent.com/4anti/Roblox-Offsets-ALL/main/endpoints/imtheo/FFlags.hpp",
    ),
    (
        "souloveryall",
        "https://raw.githubusercontent.com/souloveryall/offsets.hpp/main/Offsets.hpp",
    ),
    (
        "ntrvm",
        "https://raw.githubusercontent.com/NtReadVirtualMemory/Roblox-Offsets-Website/main/FFlags.hpp",
    ),
    ("workers_dev", "https://offsets.ntgetwritewatch.workers.dev/FFlags.hpp"),
    (
        "mirror_souloveryall",
        "https://raw.githubusercontent.com/4anti/Roblox-Offsets-ALL/main/endpoints/souloveryall/Offsets.hpp",
    ),
    (
        "mirror_ntrvm",
        "https://raw.githubusercontent.com/4anti/Roblox-Offsets-ALL/main/endpoints/ntreadvirtualmemory/FFlags.hpp",
    ),
    (
        "mirror_workers_dev",
        "https://raw.githubusercontent.com/4anti/Roblox-Offsets-ALL/main/endpoints/workers-dev/FFlags.hpp",
    ),
    (
        "ffm_fallback",
        "https://raw.githubusercontent.com/4anti/Roblox-Fastflag-Manager/main/data/FFlags.hpp",
    ),
];

/// Returns the sibling `meta.json` URL for `4anti/Roblox-Offsets-ALL` mirror endpoints, or `None`.
pub fn mirror_meta_url(url: &str) -> Option<String> {
    if !url.contains("/4anti/Roblox-Offsets-ALL/main/endpoints/") {
        return None;
    }
    let slash = url.rfind('/')?;
    Some(format!("{}/meta.json", &url[..slash]))
}

/// Checks whether a mirror `meta.json` body explicitly marks `"verified": true`.
pub fn parse_mirror_meta_verified(json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|v| v.get("verified")?.as_bool())
        == Some(true)
}

fn mirror_meta_verified(url: &str) -> bool {
    let Some(meta_url) = mirror_meta_url(url) else {
        return true;
    };
    if std::env::var("FFM_TRUST_MIRROR").ok().as_deref() == Some("1") {
        return true;
    }
    let body = fetch_via_ureq(&meta_url).or_else(|| fetch_via_curl(&meta_url));
    body.as_deref().is_some_and(parse_mirror_meta_verified)
}

#[derive(Clone, Debug)]
pub struct LoadedOffsets {
    pub source_id: String,
    pub target_build: Option<String>,
    pub generated_at: u64,
    pub structs: StructOffsets,
    pub flags: HashMap<String, DiscoveredFlag>,
}

#[derive(Serialize, Deserialize)]
struct DiskCache {
    source_id: String,
    target_build: Option<String>,
    generated_at: u64,
    structs: StructOffsets,
    /// clean_name -> (rva, full_name, flag_type)
    flags: HashMap<String, (usize, String, FlagValueType)>,
}

pub fn cache_path() -> PathBuf {
    settings::app_dir().join("offsets_cache.json")
}

fn history_cache_path(idx: usize) -> PathBuf {
    settings::app_dir().join(format!("offsets_cache_v{idx}.json"))
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Extracts `ClientVersion = "version-..."`, `// Roblox Version: version-...`, or any header
/// `version-<hex>` build GUID from the top of an `FFlags.hpp` body.
pub fn extract_target_build(body: &str) -> Option<String> {
    for line in body.lines().take(120) {
        if let Some((_, rest)) = line.split_once("ClientVersion") {
            if let Some((_, q)) = rest.split_once('"') {
                if let Some((ver, _)) = q.split_once('"') {
                    let v = ver.trim();
                    if crate::install::is_valid_version_guid(v) {
                        return Some(v.to_owned());
                    }
                }
            }
        }
        if let Some((_, rest)) = line.split_once("Roblox Version") {
            for tok in rest.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
                if tok.starts_with("version-") && crate::install::is_valid_version_guid(tok) {
                    return Some(tok.to_owned());
                }
            }
        }
        for tok in line.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
            if tok.starts_with("version-") && crate::install::is_valid_version_guid(tok) {
                return Some(tok.to_owned());
            }
        }
    }
    None
}

/// Parses one `uintptr_t NAME = 0xHEX;` declaration (supports optional `inline constexpr`).
fn parse_uintptr_decl(line: &str) -> Option<(&str, usize)> {
    let trimmed = line.split("//").next().unwrap_or(line).trim();
    let idx = trimmed.find("uintptr_t")?;
    let after_type = trimmed[idx + "uintptr_t".len()..].trim_start();
    let (ident_raw, rhs) = after_type.split_once('=')?;
    let ident = ident_raw.trim();
    if ident.is_empty()
        || ident.len() > 128
        || !(ident.as_bytes()[0].is_ascii_alphabetic() || ident.as_bytes()[0] == b'_')
        || !ident.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return None;
    }
    let hex_part = rhs.trim().trim_end_matches(';').trim();
    let hex_digits = hex_part.strip_prefix("0x").or_else(|| hex_part.strip_prefix("0X"))?;
    if hex_digits.is_empty() || hex_digits.len() > 8 {
        return None;
    }
    let val = usize::from_str_radix(hex_digits, 16).ok()?;
    Some((ident, val))
}

/// Parsed `FFlags.hpp` output: `(flags_by_name, struct_offsets, target_build)`.
pub type ParsedHpp = (HashMap<String, DiscoveredFlag>, StructOffsets, Option<String>);

/// Parses both Format A (`namespace FFlagList { Pointer/ToFlag/ToValue }`) and Format B
/// (`namespace FFlagOffsets { FFlagList/ValueGetSet/FlagToValue }`) `FFlags.hpp` files safely.
pub fn parse_hpp(body: &str, min_valid_flags: usize) -> Result<ParsedHpp, String> {
    if body.len() > MAX_BODY_BYTES {
        return Err("FFlags.hpp exceeds 5 MB safety cap".into());
    }
    // Reject obvious HTML error / captive-portal pages immediately.
    let head = body.trim_start();
    if head.starts_with('<') && (head.contains("<html") || head.contains("<HTML") || head.contains("<!DOCTYPE")) {
        return Err("Rejected HTML / captive-portal response".into());
    }

    let target_build = extract_target_build(body);
    let mut structs = StructOffsets::default();
    let mut flags: HashMap<String, DiscoveredFlag> = HashMap::new();

    let mut in_fflag_list_ns = false;
    let mut in_fflag_offsets_ns = false;
    let mut ns_depth = 0i32;

    for raw_line in body.lines() {
        let code = raw_line.split("//").next().unwrap_or(raw_line).trim();
        if code.is_empty() {
            continue;
        }
        if code.contains("namespace") && code.contains("FFlagList") {
            in_fflag_list_ns = true;
            ns_depth = code.matches('{').count() as i32 - code.matches('}').count() as i32;
            continue;
        }
        if code.contains("namespace")
            && (code.contains("FFlagOffsets") || code.contains("FFlags"))
            && !in_fflag_list_ns
        {
            in_fflag_offsets_ns = true;
            ns_depth = code.matches('{').count() as i32 - code.matches('}').count() as i32;
            continue;
        }

        if let Some((ident, val)) = parse_uintptr_decl(code) {
            if in_fflag_list_ns {
                match ident {
                    "Pointer" if (RVA_MIN..=RVA_MAX).contains(&val) => structs.pointer = val,
                    "ToFlag" => structs.to_flag = val,
                    "ToValue" => structs.to_value = val,
                    _ => {}
                }
            } else if in_fflag_offsets_ns
                && matches!(ident, "FFlagList" | "Pointer" | "ValueGetSet" | "ToFlag" | "FlagToValue" | "ToValue")
            {
                match ident {
                    "FFlagList" | "Pointer" if (RVA_MIN..=RVA_MAX).contains(&val) => structs.pointer = val,
                    "ValueGetSet" | "ToFlag" => structs.to_flag = val,
                    "FlagToValue" | "ToValue" => structs.to_value = val,
                    _ => {}
                }
            } else if (RVA_MIN..=RVA_MAX).contains(&val) {
                let clean = crate::fastflags::clean_flag_name(ident);
                flags.entry(clean).or_insert_with(|| DiscoveredFlag {
                    rva: val,
                    flag_type: FlagValueType::from_name(ident),
                    full_name: ident.to_owned(),
                    value: None,
                });
            }
        }

        if in_fflag_list_ns || in_fflag_offsets_ns {
            ns_depth += code.matches('{').count() as i32;
            ns_depth -= code.matches('}').count() as i32;
            if ns_depth <= 0 {
                in_fflag_list_ns = false;
                in_fflag_offsets_ns = false;
            }
        }
    }

    if flags.len() < min_valid_flags {
        return Err(format!(
            "Parsed only {} valid flags (pointer=0x{:x}); rejected as incomplete/invalid",
            flags.len(),
            structs.pointer
        ));
    }
    Ok((flags, structs, target_build))
}

fn fetch_via_ureq(url: &str) -> Option<String> {
    let agent = http::build_agent(url, "Muttstrap-OffsetLoader/1.0", FETCH_TIMEOUT, FETCH_TIMEOUT);
    let resp = match agent.get(url).call() {
        Ok(r) => r,
        Err(_) => http::build_direct_agent("Muttstrap-OffsetLoader/1.0", FETCH_TIMEOUT, FETCH_TIMEOUT)
            .get(url)
            .call()
            .ok()?,
    };
    let mut buf = Vec::new();
    resp.into_reader()
        .take((MAX_BODY_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_BODY_BYTES {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn fetch_via_curl(url: &str) -> Option<String> {
    let out = Command::new("curl.exe")
        .args(["-fsSL", "--max-time", "12", "--max-filesize", "5242880", url])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.len() > MAX_BODY_BYTES {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// Persists `loaded` to `offsets_cache.json` and rotates up to `HISTORY_KEEP` prior builds.
pub fn save_cache(loaded: &LoadedOffsets) -> Result<(), String> {
    let main_path = cache_path();
    // Roll older caches down by 1 if the build version changed.
    if main_path.is_file() {
        let should_roll = load_cache_file(&main_path)
            .is_some_and(|old| old.target_build != loaded.target_build && old.target_build.is_some());
        if should_roll {
            for idx in (1..HISTORY_KEEP).rev() {
                let src = history_cache_path(idx);
                let dst = history_cache_path(idx + 1);
                if src.is_file() {
                    let _ = fs::rename(&src, &dst);
                }
            }
            let _ = fs::copy(&main_path, history_cache_path(1));
        }
    }

    let payload = DiskCache {
        source_id: loaded.source_id.clone(),
        target_build: loaded.target_build.clone(),
        generated_at: loaded.generated_at,
        structs: loaded.structs,
        flags: loaded
            .flags
            .iter()
            .map(|(k, v)| (k.clone(), (v.rva, v.full_name.clone(), v.flag_type)))
            .collect(),
    };
    let bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    settings::write_atomic(&main_path, &bytes).map_err(|e| e.to_string())
}

pub fn load_cache_file(path: &Path) -> Option<LoadedOffsets> {
    let bytes = fs::read(path).ok()?;
    let cached: DiskCache = serde_json::from_slice(&bytes).ok()?;
    if cached.flags.is_empty() {
        return None;
    }
    let flags = cached
        .flags
        .into_iter()
        .map(|(k, (rva, full_name, flag_type))| {
            (
                k,
                DiscoveredFlag {
                    rva,
                    full_name,
                    flag_type,
                    value: None,
                },
            )
        })
        .collect();
    Some(LoadedOffsets {
        source_id: cached.source_id,
        target_build: cached.target_build,
        generated_at: cached.generated_at,
        structs: cached.structs,
        flags,
    })
}

/// Checks `offsets_cache.json` and rolling history caches (`offsets_cache_v1..3.json`) for a build match.
pub fn find_cached_for_build(wanted_build: &str) -> Option<LoadedOffsets> {
    let mut paths = vec![cache_path()];
    for idx in 1..=HISTORY_KEEP {
        paths.push(history_cache_path(idx));
    }
    for p in paths {
        if let Some(c) = load_cache_file(&p) {
            if c.target_build
                .as_deref()
                .is_some_and(|b| b.eq_ignore_ascii_case(wanted_build))
            {
                return Some(c);
            }
        }
    }
    None
}

fn select_remote_candidate<F>(
    sources: &[(&str, &str)],
    wanted_build: Option<&str>,
    min_valid_flags: usize,
    mut fetch_body: F,
) -> Option<LoadedOffsets>
where
    F: FnMut(&str, &str) -> Option<(String, String)>,
{
    let mut fallback_hit: Option<LoadedOffsets> = None;
    for &(id, url) in sources {
        let Some((method, text)) = fetch_body(id, url) else { continue };
        match parse_hpp(&text, min_valid_flags) {
            Ok((flags, structs, target_build)) => {
                let loaded = LoadedOffsets {
                    source_id: format!("{id}_{method}"),
                    target_build,
                    generated_at: unix_now(),
                    structs,
                    flags,
                };
                let exact = wanted_build.is_some_and(|wb| {
                    loaded
                        .target_build
                        .as_deref()
                        .is_some_and(|tb| tb.eq_ignore_ascii_case(wb))
                });
                if wanted_build.is_none() || exact {
                    return Some(loaded);
                }
                if fallback_hit.is_none() {
                    fallback_hit = Some(loaded);
                }
            }
            Err(e) => {
                log::line(LOG_CAT, &format!("Source {id}_{method} skipped: {e}"));
            }
        }
    }
    fallback_hit
}

/// Walks all remote `FFlags.hpp` tiers (`ureq` then `curl.exe` per source), enforcing mirror
/// `meta.json` verification and preferring the source matching `wanted_build` when specified.
pub fn fetch_remote_offsets_for_build(wanted_build: Option<&str>) -> Option<LoadedOffsets> {
    if let Some(loaded) = select_remote_candidate(&REMOTE_SOURCES, wanted_build, MIN_VALID_FLAGS, |id, url| {
        if !mirror_meta_verified(url) {
            log::line(LOG_CAT, &format!("Mirror {id} skipped: meta.json not verified"));
            return None;
        }
        if let Some(text) = fetch_via_ureq(url) {
            return Some(("http".to_owned(), text));
        }
        fetch_via_curl(url).map(|text| ("curl".to_owned(), text))
    }) {
        let _ = save_cache(&loaded);
        log::line(
            LOG_CAT,
            &format!(
                "Loaded {} FFlag offsets from {} (target: {}).",
                loaded.flags.len(),
                loaded.source_id,
                loaded.target_build.as_deref().unwrap_or("untagged")
            ),
        );
        return Some(loaded);
    }
    load_cache_file(&cache_path())
}

/// Fetches the first valid remote `FFlags.hpp` source without build filtering (used for offline refresh).
pub fn fetch_remote_offsets() -> Option<LoadedOffsets> {
    fetch_remote_offsets_for_build(None)
}

fn parse_hex_usize(raw: &str) -> Option<usize> {
    let s = raw.trim();
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
    if hex.is_empty() || hex.len() > 16 {
        return None;
    }
    usize::from_str_radix(hex, 16).ok()
}

fn parse_ffm_value_type(raw: &str, full_name: &str) -> FlagValueType {
    match raw.trim().to_ascii_lowercase().as_str() {
        "bool" | "flag" => FlagValueType::Bool,
        "int" | "log" => FlagValueType::Int,
        "float" => FlagValueType::Float,
        "string" => FlagValueType::String,
        _ => FlagValueType::from_name(full_name),
    }
}

/// Parses FFM's `%USERPROFILE%\.FFlagManager\offsets_cache.json` strictly read-only.
pub fn parse_ffm_offsets_cache(bytes: &[u8], min_valid_flags: usize) -> Option<LoadedOffsets> {
    if bytes.is_empty() || bytes.len() > crate::ffm_bridge::MAX_OFFSETS_BYTES {
        return None;
    }
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let root: serde_json::Value = serde_json::from_slice(body).ok()?;
    let obj = root.as_object()?;
    let target_build = obj
        .get("source_build_version")
        .and_then(serde_json::Value::as_str)
        .filter(|s| crate::install::is_valid_version_guid(s))
        .or_else(|| {
            obj.get("build_version")
                .and_then(serde_json::Value::as_str)
                .filter(|s| crate::install::is_valid_version_guid(s))
        })
        .map(str::to_owned);
    let generated_at = obj
        .get("generated_at")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);

    let mut structs = StructOffsets::default();
    if let Some(so) = obj.get("struct_offsets").and_then(serde_json::Value::as_object) {
        if let Some(v) = so.get("Pointer").and_then(serde_json::Value::as_str).and_then(parse_hex_usize) {
            structs.pointer = v;
        }
        if let Some(v) = so.get("ToFlag").and_then(serde_json::Value::as_str).and_then(parse_hex_usize) {
            structs.to_flag = v;
        }
        if let Some(v) = so.get("ToValue").and_then(serde_json::Value::as_str).and_then(parse_hex_usize) {
            structs.to_value = v;
        }
    }

    let flags_obj = obj.get("flags").and_then(serde_json::Value::as_object)?;
    let mut flags = HashMap::with_capacity(flags_obj.len());
    for (clean, entry) in flags_obj {
        let Some(eo) = entry.as_object() else { continue };
        let Some(rva) = eo
            .get("rva")
            .and_then(serde_json::Value::as_str)
            .and_then(parse_hex_usize)
        else {
            continue;
        };
        if !(RVA_MIN..=RVA_MAX).contains(&rva) {
            continue;
        }
        let full_name = eo
            .get("full_name")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(clean.as_str())
            .to_owned();
        let raw_ty = eo.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
        let flag_type = parse_ffm_value_type(raw_ty, &full_name);
        flags.insert(
            clean.clone(),
            DiscoveredFlag {
                rva,
                full_name,
                flag_type,
                value: None,
            },
        );
    }

    if flags.len() < min_valid_flags || structs.pointer == 0 {
        return None;
    }

    Some(LoadedOffsets {
        source_id: "ffm_cache".into(),
        target_build,
        generated_at,
        structs,
        flags,
    })
}

/// Probes FFM's `offsets_cache.json` + `offsets_cache_v1..3.json` for an exact build match.
pub fn load_from_ffm_cache_for_build(ffm_dir: &Path, wanted_build: &str) -> Option<LoadedOffsets> {
    let mut paths = vec![ffm_dir.join("offsets_cache.json")];
    for idx in 1..=HISTORY_KEEP {
        paths.push(ffm_dir.join(format!("offsets_cache_v{idx}.json")));
    }
    for path in paths {
        let Ok(meta) = fs::metadata(&path) else { continue };
        if !meta.is_file() || meta.len() as usize > crate::ffm_bridge::MAX_OFFSETS_BYTES {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else { continue };
        if let Some(loaded) = parse_ffm_offsets_cache(&bytes, MIN_VALID_FLAGS) {
            if loaded
                .target_build
                .as_deref()
                .is_some_and(|b| b.eq_ignore_ascii_case(wanted_build))
            {
                return Some(loaded);
            }
        }
    }
    None
}

/// Loads FFM's latest `offsets_cache.json` on cold start (for editor `Live Memory` badges).
pub fn load_latest_from_ffm_cache(ffm_dir: &Path) -> Option<LoadedOffsets> {
    let path = ffm_dir.join("offsets_cache.json");
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() as usize > crate::ffm_bridge::MAX_OFFSETS_BYTES {
        return None;
    }
    let bytes = fs::read(&path).ok()?;
    parse_ffm_offsets_cache(&bytes, MIN_VALID_FLAGS)
}

/// Exports `loaded` offsets in `.hpp`, `.json`, or `.txt` format.
pub fn export_offsets(loaded: &LoadedOffsets, fmt: &str) -> Result<String, String> {
    let mut sorted: Vec<(&String, &DiscoveredFlag)> = loaded.flags.iter().collect();
    sorted.sort_by(|a, b| a.1.full_name.cmp(&b.1.full_name));
    match fmt.trim().to_ascii_lowercase().as_str() {
        "hpp" => {
            let mut out = String::with_capacity(sorted.len() * 64 + 512);
            out.push_str("#pragma once\n#include <cstdint>\n");
            if let Some(ref build) = loaded.target_build {
                out.push_str(&format!("// Roblox Version: {build}\n"));
            }
            out.push_str("namespace FFlagOffsets {\n  namespace FFlagList {\n");
            out.push_str(&format!("    inline constexpr uintptr_t Pointer = 0x{:X};\n", loaded.structs.pointer));
            out.push_str(&format!("    inline constexpr uintptr_t ToFlag = 0x{:X};\n", loaded.structs.to_flag));
            out.push_str(&format!("    inline constexpr uintptr_t ToValue = 0x{:X};\n", loaded.structs.to_value));
            out.push_str("  }\n");
            for (_, info) in sorted {
                out.push_str(&format!("  inline constexpr uintptr_t {} = 0x{:X};\n", info.full_name, info.rva));
            }
            out.push_str("}\n");
            Ok(out)
        }
        "json" => {
            let mut flags_map = serde_json::Map::new();
            for (clean, info) in sorted {
                flags_map.insert(
                    clean.clone(),
                    serde_json::json!({
                        "rva": format!("0x{:X}", info.rva),
                        "full_name": info.full_name,
                        "type": format!("{:?}", info.flag_type).to_ascii_lowercase(),
                    }),
                );
            }
            let doc = serde_json::json!({
                "source_id": loaded.source_id,
                "target_build": loaded.target_build.clone().unwrap_or_default(),
                "generated_at": loaded.generated_at,
                "struct_offsets": {
                    "Pointer": format!("0x{:X}", loaded.structs.pointer),
                    "ToFlag": format!("0x{:X}", loaded.structs.to_flag),
                    "ToValue": format!("0x{:X}", loaded.structs.to_value),
                },
                "flags": flags_map,
            });
            serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())
        }
        "txt" => {
            let mut out = String::with_capacity(sorted.len() * 48);
            for (_, info) in sorted {
                out.push_str(&format!("{}=0x{:X}\n", info.full_name, info.rva));
            }
            Ok(out)
        }
        other => Err(format!("Unsupported offset export format '{other}' (use hpp, json, or txt)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_offsets_formats_hpp_json_and_txt() {
        let mut flags = HashMap::new();
        flags.insert(
            "DebugSkyGray".into(),
            DiscoveredFlag {
                rva: 0x200000,
                full_name: "FFlagDebugSkyGray".into(),
                flag_type: FlagValueType::Bool,
                value: None,
            },
        );
        flags.insert(
            "TaskSchedulerTargetFps".into(),
            DiscoveredFlag {
                rva: 0x200010,
                full_name: "DFIntTaskSchedulerTargetFps".into(),
                flag_type: FlagValueType::Int,
                value: None,
            },
        );
        let loaded = LoadedOffsets {
            source_id: "live_discovery".into(),
            target_build: Some("version-1122334455667788".into()),
            generated_at: 1730000000,
            structs: StructOffsets { pointer: 0x6543210, to_flag: 0x38, to_value: 0x40 },
            flags,
        };
        let hpp = export_offsets(&loaded, "hpp").expect("hpp export");
        assert!(hpp.contains("namespace FFlagList"));
        let (parsed, structs, ver) = parse_hpp(&hpp, 2).expect("hpp roundtrip");
        assert_eq!(parsed.len(), 2);
        assert_eq!(structs.pointer, 0x6543210);
        assert_eq!(ver.as_deref(), Some("version-1122334455667788"));

        let json = export_offsets(&loaded, "json").expect("json export");
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["target_build"], "version-1122334455667788");

        let txt = export_offsets(&loaded, "txt").expect("txt export");
        assert!(txt.contains("FFlagDebugSkyGray=0x200000"));
        assert!(export_offsets(&loaded, "xml").is_err());
    }

    #[test]
    fn ffm_offsets_cache_parses_hex_rvas_and_enforces_build_and_bounds() {
        let sample = br#"{
            "schema_version": 1,
            "source": "imtheo_only",
            "build_version": "version-aaaa1111bbbb2222",
            "source_build_version": "version-aaaa1111bbbb2222",
            "generated_at": 1730000000,
            "struct_offsets": {"Pointer": "0x6543210", "ToFlag": "0x38", "ToValue": "0x40"},
            "flags": {
                "DebugSkyGray": {"rva": "0x200000", "full_name": "FFlagDebugSkyGray", "type": "bool"},
                "TaskSchedulerTargetFps": {"rva": "0x200010", "full_name": "DFIntTaskSchedulerTargetFps", "type": "int"},
                "BadOutOfBounds": {"rva": "0x10", "full_name": "FFlagBad", "type": "bool"}
            }
        }"#;
        let loaded = parse_ffm_offsets_cache(sample, 2).expect("ffm offsets cache should parse");
        assert_eq!(loaded.source_id, "ffm_cache");
        assert_eq!(loaded.target_build.as_deref(), Some("version-aaaa1111bbbb2222"));
        assert_eq!(loaded.structs.pointer, 0x6543210);
        assert_eq!(loaded.flags.len(), 2);
        assert_eq!(loaded.flags["DebugSkyGray"].rva, 0x200000);
        assert_eq!(loaded.flags["TaskSchedulerTargetFps"].flag_type, FlagValueType::Int);
    }

    #[test]
    fn parses_format_a_format_b_and_rejects_captive_portals() {
        let mut format_a = String::from(
            "#pragma once\n// Roblox Version: version-1122334455667788\nnamespace FFlagOffsets {\n  namespace FFlagList {\n    inline constexpr uintptr_t Pointer = 0x6543210;\n    inline constexpr uintptr_t ToFlag = 0x38;\n    inline constexpr uintptr_t ToValue = 0x40;\n  }\n",
        );
        for i in 0..10 {
            format_a.push_str(&format!(
                "  inline constexpr uintptr_t FFlagSample{i} = 0x{:x};\n",
                0x200000 + i * 8
            ));
        }
        format_a.push_str("}\n");

        let (flags_a, structs_a, ver_a) = parse_hpp(&format_a, 5).unwrap();
        assert_eq!(ver_a.as_deref(), Some("version-1122334455667788"));
        assert_eq!(structs_a.pointer, 0x6543210);
        assert_eq!(structs_a.to_flag, 0x38);
        assert_eq!(flags_a.len(), 10);
        assert_eq!(flags_a["Sample0"].flag_type, FlagValueType::Bool);

        let mut format_b = String::from(
            "namespace FFlagOffsets {\n  uintptr_t FFlagList = 0x7123456;\n  uintptr_t ValueGetSet = 0x48;\n  uintptr_t FlagToValue = 0x50;\n}\n",
        );
        for i in 0..8 {
            format_b.push_str(&format!("uintptr_t DFIntCount{i} = 0x{:x};\n", 0x300000 + i * 4));
        }
        let (flags_b, structs_b, _) = parse_hpp(&format_b, 5).unwrap();
        assert_eq!(structs_b.pointer, 0x7123456);
        assert_eq!(structs_b.to_flag, 0x48);
        assert_eq!(structs_b.to_value, 0x50);
        assert_eq!(flags_b["Count0"].flag_type, FlagValueType::Int);

        // Captive portal HTML must be rejected.
        assert!(parse_hpp("<!DOCTYPE html><html><body>Captive Portal</body></html>", 1).is_err());
    }

    #[test]
    fn remote_sources_match_ffm_4_tier_chain_and_verify_mirror_meta() {
        assert_eq!(REMOTE_SOURCES.len(), 10);
        assert_eq!(REMOTE_SOURCES[0].1, "https://dev.imtheo.lol/Offsets/FFlags.hpp");
        assert_eq!(REMOTE_SOURCES[1].1, "https://offsets.imtheo.lol/FFlags.hpp");
        assert_eq!(
            REMOTE_SOURCES[2].1,
            "https://raw.githubusercontent.com/4anti/Roblox-Offsets-ALL/main/endpoints/imtheo/FFlags.hpp"
        );
        assert_eq!(
            REMOTE_SOURCES[9].1,
            "https://raw.githubusercontent.com/4anti/Roblox-Fastflag-Manager/main/data/FFlags.hpp"
        );
        assert_eq!(
            mirror_meta_url(REMOTE_SOURCES[2].1).as_deref(),
            Some("https://raw.githubusercontent.com/4anti/Roblox-Offsets-ALL/main/endpoints/imtheo/meta.json")
        );
        assert_eq!(mirror_meta_url(REMOTE_SOURCES[0].1), None);
        assert!(parse_mirror_meta_verified(r#"{"verified": true}"#));
        assert!(!parse_mirror_meta_verified(r#"{"verified": false}"#));
        assert!(!parse_mirror_meta_verified(r#"{}"#));
        assert_eq!(
            extract_target_build("// Build: version-2c6fd5e09aaf4cfa\n").as_deref(),
            Some("version-2c6fd5e09aaf4cfa")
        );
    }

    #[test]
    fn parses_rva_only_hpp_and_selects_build_matching_remote_tier() {
        let make_rva_hpp = |build: &str, base_rva: usize| -> String {
            let mut s = format!("// Roblox Version: {build}\nnamespace FFlags {{\n");
            for i in 0..6 {
                s.push_str(&format!(
                    "  inline constexpr uintptr_t FFlagItem{i} = 0x{:x};\n",
                    base_rva + i * 8
                ));
            }
            s.push_str("}\n");
            s
        };

        let stale = make_rva_hpp("version-1111111111111111", 0x200000);
        let target = make_rva_hpp("version-2222222222222222", 0x300000);
        let (flags_only, structs_only, _) = parse_hpp(&stale, 5).expect("RVA-only FFlags.hpp must parse");
        assert_eq!(structs_only.pointer, 0);
        assert_eq!(flags_only["Item0"].rva, 0x200000);

        let sources = [("tier1", "https://one"), ("tier2", "https://two")];
        let picked = select_remote_candidate(&sources, Some("version-2222222222222222"), 5, |id, _| {
            Some(("http".into(), if id == "tier1" { stale.clone() } else { target.clone() }))
        })
        .expect("should select matching tier2 build over stale tier1");
        assert_eq!(picked.source_id, "tier2_http");
        assert_eq!(picked.target_build.as_deref(), Some("version-2222222222222222"));
    }
}
