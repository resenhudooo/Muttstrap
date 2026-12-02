//! Schema-v2 real shipped-default capture store (`%APPDATA%\Muttstrap\flag_defaults.json`).
//! Captures untouched Roblox default flag values per build GUID before Muttstrap writes any live
//! FastFlag so "Revert Live Defaults" always restores authentic values rather than guessing `0`/`False`.
use crate::offset_discovery::{DiscoveredFlag, FlagValueType};
use crate::settings;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const SCHEMA_VERSION: u32 = 2;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct StoredDefault {
    pub full_name: String,
    pub flag_type: FlagValueType,
    pub value: Value,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FlagDefaultsStore {
    pub schema: u32,
    pub build_version: String,
    pub flags: BTreeMap<String, StoredDefault>,
}

pub fn default_path() -> PathBuf {
    settings::app_dir().join("flag_defaults.json")
}

/// Loads defaults from `path`, returning an empty store if missing, unreadable, or schema < 2.
pub fn load(path: &Path) -> FlagDefaultsStore {
    let Ok(bytes) = fs::read(path) else {
        return FlagDefaultsStore { schema: SCHEMA_VERSION, ..Default::default() };
    };
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    match serde_json::from_slice::<FlagDefaultsStore>(body) {
        Ok(store) if store.schema == SCHEMA_VERSION => store,
        _ => FlagDefaultsStore { schema: SCHEMA_VERSION, ..Default::default() },
    }
}

/// Atomically persists defaults for `build_version`.
pub fn save(path: &Path, store: &FlagDefaultsStore) -> Result<(), String> {
    let mut normalized = store.clone();
    normalized.schema = SCHEMA_VERSION;
    let bytes = serde_json::to_vec_pretty(&normalized).map_err(|e| e.to_string())?;
    settings::write_atomic(path, &bytes).map_err(|e| e.to_string())
}

/// Records untouched shipped defaults for `build_version` from `discovered` (never overwrites an
/// already-captured entry for the same build, and never stores `FlagValueType::Unknown`).
pub fn capture_untouched_for_build(
    path: &Path,
    build_version: &str,
    discovered: &std::collections::HashMap<String, DiscoveredFlag>,
) -> Result<usize, String> {
    let mut store = load(path);
    if !store.build_version.eq_ignore_ascii_case(build_version) {
        store = FlagDefaultsStore {
            schema: SCHEMA_VERSION,
            build_version: build_version.to_owned(),
            flags: BTreeMap::new(),
        };
    }
    let mut added = 0usize;
    for (clean, info) in discovered {
        if info.flag_type == FlagValueType::Unknown {
            continue;
        }
        let Some(ref val) = info.value else { continue };
        if !store.flags.contains_key(clean) {
            store.flags.insert(
                clean.clone(),
                StoredDefault {
                    full_name: info.full_name.clone(),
                    flag_type: info.flag_type,
                    value: val.clone(),
                },
            );
            added += 1;
        }
    }
    if added > 0 {
        save(path, &store)?;
    }
    Ok(added)
}

/// Loads FFM's `%USERPROFILE%\.FFlagManager\flag_defaults.json` (schema v2) read-only for `wanted_build`.
pub fn load_ffm_defaults_for_build(ffm_dir: &Path, wanted_build: &str) -> Option<FlagDefaultsStore> {
    let path = ffm_dir.join("flag_defaults.json");
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() as usize > crate::ffm_bridge::MAX_META_BYTES {
        return None;
    }
    let bytes = fs::read(&path).ok()?;
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let root: Value = serde_json::from_slice(body).ok()?;
    let obj = root.as_object()?;
    let schema = obj
        .get("schema_version")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    if schema < SCHEMA_VERSION {
        return None;
    }
    let build = obj.get("build_version").and_then(Value::as_str).unwrap_or("");
    if !build.eq_ignore_ascii_case(wanted_build) {
        return None;
    }
    let values = obj.get("values").and_then(Value::as_object)?;
    let mut flags = BTreeMap::new();
    for (clean, v) in values {
        let flag_type = match v {
            Value::Bool(_) => FlagValueType::Bool,
            Value::Number(n) if n.is_i64() || n.is_u64() => FlagValueType::Int,
            Value::Number(_) => FlagValueType::Float,
            Value::String(_) => FlagValueType::String,
            _ => continue,
        };
        flags.insert(
            clean.clone(),
            StoredDefault {
                full_name: clean.clone(),
                flag_type,
                value: v.clone(),
            },
        );
    }
    if flags.is_empty() {
        return None;
    }
    Some(FlagDefaultsStore {
        schema: SCHEMA_VERSION,
        build_version: build.to_owned(),
        flags,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn ffm_flag_defaults_v2_loads_matching_build_and_rejects_v1() {
        let dir = std::env::temp_dir().join(format!("muttstrap-ffm-fdef-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        fs::write(
            dir.join("flag_defaults.json"),
            r#"{"schema_version":1,"build_version":"version-aaaa1111bbbb2222","values":{"DebugSkyGray":0}}"#,
        )
        .unwrap();
        assert!(load_ffm_defaults_for_build(&dir, "version-aaaa1111bbbb2222").is_none());

        fs::write(
            dir.join("flag_defaults.json"),
            r#"{"schema_version":2,"build_version":"version-aaaa1111bbbb2222","values":{"DebugSkyGray":false,"MaxClients":60}}"#,
        )
        .unwrap();
        assert!(load_ffm_defaults_for_build(&dir, "version-99999999ffffffff").is_none());
        let loaded = load_ffm_defaults_for_build(&dir, "version-aaaa1111bbbb2222").expect("v2 defaults should load");
        assert_eq!(loaded.flags["DebugSkyGray"].value, Value::Bool(false));
        assert_eq!(loaded.flags["MaxClients"].flag_type, FlagValueType::Int);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn captures_real_defaults_per_build_and_skips_unknown() {
        let dir = std::env::temp_dir().join(format!("muttstrap-fdef-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("flag_defaults.json");

        let mut map = HashMap::new();
        map.insert(
            "DebugDisplayFPS".into(),
            DiscoveredFlag {
                rva: 0x200000,
                full_name: "FFlagDebugDisplayFPS".into(),
                flag_type: FlagValueType::Bool,
                value: Some(Value::Bool(false)),
            },
        );
        map.insert(
            "OpaqueFlag".into(),
            DiscoveredFlag {
                rva: 0x200010,
                full_name: "OpaqueFlag".into(),
                flag_type: FlagValueType::Unknown,
                value: Some(Value::Number(123.into())),
            },
        );

        let added = capture_untouched_for_build(&path, "version-aaaa1111bbbb2222", &map).unwrap();
        assert_eq!(added, 1, "Unknown type must never enter defaults store");

        // Second capture on same build must preserve original untouched default (false), never overwrite with true.
        map.get_mut("DebugDisplayFPS").unwrap().value = Some(Value::Bool(true));
        let added2 = capture_untouched_for_build(&path, "version-aaaa1111bbbb2222", &map).unwrap();
        assert_eq!(added2, 0);
        let loaded = load(&path);
        assert_eq!(loaded.flags["DebugDisplayFPS"].value, Value::Bool(false));

        // New build rotates store cleanly.
        let added3 = capture_untouched_for_build(&path, "version-cccc3333dddd4444", &map).unwrap();
        assert_eq!(added3, 1);
        let loaded2 = load(&path);
        assert_eq!(loaded2.build_version, "version-cccc3333dddd4444");
        assert_eq!(loaded2.flags["DebugDisplayFPS"].value, Value::Bool(true));

        let _ = fs::remove_dir_all(&dir);
    }
}
