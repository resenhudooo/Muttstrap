//! `%APPDATA%\Muttstrap\settings.json` — ported from Masterstrap's AppSettings model (MIT, see
//! THIRD_PARTY_NOTICES.md): schemaless object, unknown keys kept, setters only touch memory, `save()`
//! merges pending keys over a fresh read of the file and writes atomically, and an unreadable file is
//! never overwritten.
use serde_json::{Map, Value};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
};

pub struct Settings {
    path: PathBuf,
    st: Mutex<State>,
}

struct State {
    doc: Map<String, Value>,
    pending: Map<String, Value>,
}

enum Disk {
    Missing,
    Obj(Map<String, Value>),
    Unreadable,
}

fn read_disk(p: &Path) -> Disk {
    let bytes = match fs::read(p) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Disk::Missing,
        Err(_) => return Disk::Unreadable,
    };
    let b = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    match serde_json::from_slice::<Value>(b) {
        Ok(Value::Object(m)) => Disk::Obj(m),
        _ => Disk::Unreadable,
    }
}

impl Settings {
    pub fn default_path() -> PathBuf {
        app_dir().join("settings.json")
    }

    pub fn open(path: PathBuf) -> Self {
        // unreadable -> defaults in memory; the file itself is left untouched
        let doc = match read_disk(&path) {
            Disk::Obj(m) => m,
            _ => Map::new(),
        };
        Self { path, st: Mutex::new(State { doc, pending: Map::new() }) }
    }

    pub fn get_bool(&self, k: &str, d: bool) -> bool {
        self.st.lock().unwrap().doc.get(k).and_then(Value::as_bool).unwrap_or(d)
    }

    pub fn get_i32(&self, k: &str, d: i32) -> i32 {
        self.st.lock().unwrap().doc.get(k).and_then(Value::as_i64).and_then(|n| i32::try_from(n).ok()).unwrap_or(d)
    }

    pub fn get_str(&self, k: &str, d: &str) -> String {
        self.st.lock().unwrap().doc.get(k).and_then(Value::as_str).unwrap_or(d).to_owned()
    }

    /// Scalar inside a nested object, as text (string unquoted, bool/number as written).
    pub fn get_field(&self, obj: &str, f: &str) -> Option<String> {
        match self.st.lock().unwrap().doc.get(obj)?.as_object()?.get(f)? {
            Value::String(s) => Some(s.clone()),
            v @ (Value::Bool(_) | Value::Number(_)) => Some(v.to_string()),
            _ => None,
        }
    }

    /// Callers pass only bool / i32 / string values.
    pub fn set(&self, k: &str, v: Value) {
        let mut s = self.st.lock().unwrap();
        s.doc.insert(k.into(), v.clone());
        s.pending.insert(k.into(), v);
    }

    pub fn set_field(&self, obj: &str, f: &str, v: Value) {
        let mut g = self.st.lock().unwrap();
        let State { doc, pending } = &mut *g;
        let e = doc.entry(obj).or_insert_with(|| Value::Object(Map::new()));
        if !e.is_object() {
            *e = Value::Object(Map::new());
        }
        e.as_object_mut().unwrap().insert(f.into(), v);
        pending.insert(obj.into(), e.clone());
    }

    /// false = file unreadable or the write failed; pending changes are kept for the next try.
    pub fn save(&self) -> bool {
        let mut s = self.st.lock().unwrap();
        if s.pending.is_empty() {
            return true;
        }
        let mut disk = match read_disk(&self.path) {
            Disk::Missing => Map::new(),
            Disk::Obj(m) => m,
            Disk::Unreadable => return false,
        };
        for (k, v) in &s.pending {
            disk.insert(k.clone(), v.clone());
        }
        let bytes = serde_json::to_vec(&Value::Object(disk)).expect("object serializes");
        let same = fs::read(&self.path).is_ok_and(|old| old == bytes);
        if !same && write_atomic(&self.path, &bytes).is_err() {
            return false;
        }
        s.pending.clear();
        true
    }
}

/// `%APPDATA%\Muttstrap` — every Muttstrap file lives here.
pub fn app_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join("AppData").join("Roaming")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Muttstrap")
}

pub(crate) fn write_atomic(p: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir)?;
    }
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let tmp = PathBuf::from(format!("{}.{:x}{:x}.tmp", p.display(), std::process::id(), n));
    let r = (|| {
        let mut f = fs::File::create(&tmp)?;
        io::Write::write_all(&mut f, bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, p) // MoveFileExW(REPLACE_EXISTING)
    })();
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

// ---- typed accessors: key names and defaults live here only ----

/// An on/off setting: (settings.json key, default when the key is missing).
pub type Switch = (&'static str, bool);
/// "Allow Muttstrap to manage Fast Flags" (FastFlag page)
pub const MANAGE_FAST_FLAGS: Switch = ("allowManageFastFlags", true);
/// "Channel": keep Roblox on the LIVE channel (Settings page)
pub const FORCE_LIVE_CHANNEL: Switch = ("forceLiveClientChannelEnabled", true);
/// "Multi Roblox": allow several clients at once (Settings page)
pub const MULTI_INSTANCE: Switch = ("multiInstanceEnabled", false);
/// "Confirm launches": ask before a new launch closes the Roblox that is running (Settings page)
pub const CONFIRM_LAUNCHES: Switch = ("confirmLaunches", false);
/// "Background updates": start the installed build now, install a Roblox update for next time (Settings page)
pub const BACKGROUND_UPDATES: Switch = ("backgroundUpdatesEnabled", false);
/// "Launch via Muttstrap": roblox:// links open Muttstrap instead of Roblox (Settings page)
pub const PROTOCOL_INTERCEPTION: Switch = ("isProtocolInterceptionEnabled", true);
/// FFM Companion mode: auto-detect ~/.FFlagManager, reuse caches, yield conflicting live loops
pub const FFM_COMPANION: Switch = ("ffmCompanionEnabled", true);
/// Manual override: run Muttstrap Layer 2 live writer even while FFM.exe is active
pub const FFM_FORCE_LIVE: Switch = ("ffmForceMuttstrapLive", false);
/// Expose ~/.FFlagManager/presets.json live inside Presets page
pub const FFM_SYNC_PRESETS: Switch = ("ffmSyncPresets", true);
/// Flag merge priority key: "ffm_wins" (default) | "muttstrap_wins" | "off"
pub const FFM_MERGE_MODE_KEY: &str = "ffmFlagMergeMode";
/// Layer 2 live in-memory FastFlag injection (standalone without FFM; yields while FFM runs)
pub const LIVE_FAST_FLAGS: Switch = ("liveFastFlagInjectionEnabled", true);
/// Layer 2 periodic watchdog loop (re-applies flags across join/refresh; yields while FFM runs)
pub const LIVE_WATCHDOG: Switch = ("liveWatchdogEnabled", true);
pub const LIVE_WATCHDOG_INTERVAL_KEY: &str = "liveWatchdogIntervalSecs";
pub const LIVE_REAPPLY_HOTKEY_KEY: &str = "liveReapplyHotkey";
/// Set once the first-run "keep your Windows language or switch to English" prompt was answered
pub const WINDOWS_LANGUAGE_ASKED: Switch = ("windowsLanguageAsked", false);
/// Set once About was opened, which retires the flashy "CLICK ME!!" nav tag for good
pub const ABOUT_CLICK_ME_SEEN: Switch = ("aboutClickMeSeen", false);
/// Set once the first-start welcome popup (Discord / GitHub) was closed
pub const WELCOME_SEEN: Switch = ("welcomeSeen", false);
/// Set once the user acted on "FFM is on this PC" (flipped the link switch or chose "Don't show again");
/// until then Settings pings red and its FFM card glows
pub const FFM_NOTICE_ACK: Switch = ("ffmNoticeAck", false);
/// "Vanilla / No Flags at All": force an empty `{}` ClientAppSettings.json (omitting CHANNEL_PIN too) and skip live injection
pub const VANILLA_NO_FLAGS: Switch = ("vanillaNoFlagsLaunch", false);
/// Hide FastFlag prefixes (`FFlag`, `DFInt`, ...) visually in the FastFlag Editor list while keeping canonical keys on disk
pub const COMPACT_FLAG_NAMES: Switch = ("compactFlagNames", false);
/// Primary FastFlag Injector: `false` = Muttstrap owns ClientAppSettings.json & live memory; `true` = FFM owns them
pub const PRIMARY_INJECTOR_FFM: Switch = ("primaryFastFlagInjectorFfm", false);

impl Settings {
    pub fn switch(&self, (key, default): Switch) -> bool {
        self.get_bool(key, default)
    }
}

/// FPS limit: ignored (3000) until the user has saved one; clamped to 1..=9999.
pub fn fps_limit(s: &Settings) -> i32 {
    if !s.get_bool("unlock240GlobalFpsExplicitlySaved", false) {
        return 3000;
    }
    s.get_i32("unlock240GlobalFpsRequested", 3000).clamp(1, 9999)
}

/// The FPS limit the user picked, or None while they never chose one (then Roblox's own cap is left alone).
pub fn fps_limit_chosen(s: &Settings) -> Option<i32> {
    s.get_bool("unlock240GlobalFpsExplicitlySaved", false).then(|| fps_limit(s))
}

pub fn set_fps_limit(s: &Settings, v: i32) {
    s.set("unlock240GlobalFpsRequested", Value::from(v.clamp(1, 9999)));
    s.set("unlock240GlobalFpsExplicitlySaved", Value::Bool(true));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("muttstrap-settings-{name}-{}.json", std::process::id()));
        let _ = fs::remove_file(&p);
        p
    }
    fn reread(p: &Path) -> Value {
        serde_json::from_slice(&fs::read(p).unwrap()).unwrap()
    }

    #[test]
    fn keeps_foreign_keys_and_big_numbers() {
        let p = tmp("foreign");
        fs::write(&p, r#"{"locale":"vi","integrations":{"x":[1,2]},"big":12345678901234567890,"multiInstanceEnabled":false}"#).unwrap();
        let s = Settings::open(p.clone());
        s.set("multiInstanceEnabled", json!(true));
        s.set("forceLiveClientChannelEnabled", json!(false));
        assert!(s.save());
        let v = reread(&p);
        assert_eq!(v["locale"], "vi");
        assert_eq!(v["integrations"]["x"].as_array().unwrap().len(), 2);
        assert!(fs::read_to_string(&p).unwrap().contains("12345678901234567890"));
        assert_eq!(v["multiInstanceEnabled"], true);
        assert_eq!(v["forceLiveClientChannelEnabled"], false);
        fs::remove_file(&p).ok();
    }

    #[test]
    fn merges_only_pending_over_fresh_read() {
        let p = tmp("merge");
        fs::write(&p, r#"{"old":true}"#).unwrap();
        let s = Settings::open(p.clone());
        fs::write(&p, r#"{"keep":1}"#).unwrap(); // another process rewrote it
        s.set("unlock240GlobalFpsRequested", json!(3000));
        s.set("unlock240FpsMode", json!("Global"));
        assert_eq!(s.get_i32("unlock240GlobalFpsRequested", 0), 3000);
        assert_eq!(s.get_str("unlock240FpsMode", ""), "Global");
        assert!(s.save());
        let v = reread(&p);
        assert_eq!(v["unlock240GlobalFpsRequested"], 3000);
        assert_eq!(v["unlock240FpsMode"], "Global");
        assert_eq!(v["keep"], 1);
        assert!(v.get("old").is_none(), "loaded-but-unchanged keys must not be written back");
        fs::remove_file(&p).ok();
    }

    #[test]
    fn never_overwrites_unreadable_file() {
        for bad in ["{broken", "[]"] {
            let p = tmp("broken");
            fs::write(&p, bad).unwrap();
            let s = Settings::open(p.clone());
            s.set("multiInstanceEnabled", json!(false));
            assert!(!s.save());
            assert_eq!(fs::read_to_string(&p).unwrap(), bad);
            fs::remove_file(&p).ok();
        }
    }

    #[test]
    fn creates_missing_file_with_only_pending_keys_and_skips_noop_saves() {
        let p = tmp("missing");
        let s = Settings::open(p.clone());
        assert!(s.save(), "empty pending is a successful no-op");
        assert!(!p.exists());
        s.set("allowManageFastFlags", json!(false));
        assert!(s.save());
        assert_eq!(reread(&p), json!({"allowManageFastFlags": false}));
        fs::remove_file(&p).ok();
    }

    #[test]
    fn nested_fields_and_bom() {
        let p = tmp("nested");
        fs::write(&p, b"\xEF\xBB\xBF{\"renderingSettings\":{\"msaaQuality\":\"4x\",\"x\":1}}").unwrap();
        let s = Settings::open(p.clone());
        assert_eq!(s.get_field("renderingSettings", "msaaQuality").as_deref(), Some("4x"));
        s.set_field("renderingSettings", "disablePlayerShadows", json!(true));
        assert!(s.save());
        let v = reread(&p);
        assert_eq!(v["renderingSettings"]["x"], 1);
        assert_eq!(v["renderingSettings"]["disablePlayerShadows"], true);
        fs::remove_file(&p).ok();
    }

    #[test]
    fn fps_limit_rules() {
        let p = tmp("fps");
        let s = Settings::open(p.clone());
        s.set("unlock240GlobalFpsRequested", json!(60));
        assert_eq!(fps_limit(&s), 3000, "ignored until explicitly saved");
        set_fps_limit(&s, 0);
        assert_eq!(fps_limit(&s), 1);
        set_fps_limit(&s, 20000);
        assert_eq!(fps_limit(&s), 9999);
        fs::remove_file(&p).ok();
    }
}
