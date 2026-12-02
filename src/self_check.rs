//! Deterministic offline self-check (`muttstrap.exe --self-check`).
//! Exercises all 14 core v1.0 subsystems using temporary directories and in-memory mocks only:
//! zero network calls, zero real `SendInput`, zero HKLM/HKCU registry mutations.
use crate::accounts::{self, AccountStore, StoredAccount};
use crate::crash_analyzer::{self, AppLogSession, Fault};
use crate::datacenters;
use crate::discord_rpc::{self, PresenceBuildInput, ServerKind};
use crate::fastflags;
use crate::global_settings;
use crate::importer::{self, DpapiCodec, ImportMode, ImportSelection};
use crate::macro_engine::{self, AbortReason, InputSink, MacroRunner, PhysicalKeySource};
use crate::mods::{self, ModsSettings};
use crate::optimizer::{self, OptimizerBackend, TaskState, UsbDeviceSnapshot};
use crate::presets;
use crate::scrubber;
use crate::settings::{self, Settings};
use crate::version_profiles::{self, ProfilesState, VersionProfile};
use crate::win;
use crate::win::dpapi;
use crate::win::elevation::{RegKind, RegSnapshotValue, RegWriteValue};
use crate::win::pipe;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

/// RAII temporary directory removed automatically on drop (including early returns).
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, String> {
        static COUNTER: AtomicUsize = AtomicUsize::new(1);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("muttstrap-selfcheck-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).map_err(|e| format!("create temp dir {}: {e}", path.display()))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = clear_readonly_recursive(&self.path);
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn clear_readonly_recursive(path: &Path) -> std::io::Result<()> {
    if path.is_file() {
        let _ = win::set_read_only(path, false);
        return Ok(());
    }
    if path.is_dir() {
        for entry in fs::read_dir(path)?.flatten() {
            let _ = clear_readonly_recursive(&entry.path());
        }
    }
    Ok(())
}

type CheckFn = fn() -> Result<(), String>;

const SUBSYSTEM_CHECKS: [(&str, CheckFn); 20] = [
    ("settings", check_settings),
    ("fastflags", check_fastflags),
    ("global_xml", check_global_xml),
    ("versions_park_rename", check_versions_park_rename),
    ("dpapi_accounts", check_dpapi_accounts),
    ("datacenter_map", check_datacenter_map),
    ("optimizer_snapshot", check_optimizer_snapshot),
    ("macro_script", check_macro_script),
    ("discord_ipc_frame", check_discord_ipc_frame),
    ("mods_overlay", check_mods_overlay),
    ("bundled_presets", check_bundled_presets),
    ("importer_selective", check_importer_selective),
    ("crash_rules", check_crash_rules),
    ("log_scrubber", check_log_scrubber),
    ("i18n_26_cultures", check_i18n_26_cultures),
    ("hybrid_live_flags", check_hybrid_live_flags),
    ("win11_proxy_studio_history", check_win11_proxy_studio_history),
    ("ffm_companion_bridge", check_ffm_companion_bridge),
    ("user_presets_and_mods", check_user_presets_and_mods),
    ("game_profiles_live", check_game_profiles_live),
];

/// Runs all 14 offline subsystem checks, printing `<subsystem>: OK` (or `FAIL: ...`) and
/// `SELF-CHECK PASS` when every check succeeds. Returns `0` on full pass, `1` otherwise.
pub fn run() -> i32 {
    let mut all_ok = true;
    for (name, func) in SUBSYSTEM_CHECKS {
        match func() {
            Ok(()) => println!("{name}: OK"),
            Err(err) => {
                eprintln!("{name}: FAIL ({err})");
                all_ok = false;
            }
        }
    }
    if all_ok {
        println!("SELF-CHECK PASS");
        0
    } else {
        eprintln!("SELF-CHECK FAIL");
        1
    }
}

fn check_settings() -> Result<(), String> {
    let tmp = TempDir::new("settings")?;
    let cfg = tmp.path().join("settings.json");
    fs::write(&cfg, r#"{"unknownKeep":42,"allowManageFastFlags":true}"#).map_err(|e| e.to_string())?;

    let s = Settings::open(cfg.clone());
    s.set(settings::MULTI_INSTANCE.0, Value::Bool(true));
    settings::set_fps_limit(&s, 25_000);
    if !s.save() {
        return Err("settings.save() returned false".into());
    }

    let reloaded = Settings::open(cfg.clone());
    if !reloaded.switch(settings::MULTI_INSTANCE) {
        return Err("MULTI_INSTANCE did not persist".into());
    }
    if settings::fps_limit(&reloaded) != 9999 {
        return Err(format!("expected clamped fps 9999, got {}", settings::fps_limit(&reloaded)));
    }
    let raw: Value = serde_json::from_slice(&fs::read(&cfg).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    if raw.get("unknownKeep").and_then(Value::as_i64) != Some(42) {
        return Err("unknown JSON key was not preserved".into());
    }
    Ok(())
}

fn check_fastflags() -> Result<(), String> {
    let tmp = TempDir::new("fastflags")?;
    let cfg = tmp.path().join("settings.json");
    fs::write(
        &cfg,
        r#"{"allowManageFastFlags":true,"forceLiveClientChannelEnabled":true,"fpsCounter":true,"fastFlagSettings":{"FFSFasterSpeedPhysicsToggle":false}}"#,
    )
    .map_err(|e| e.to_string())?;
    let s = Settings::open(cfg);

    let user_json = r#"{"FFlagSelfCheckCustom":true,"DFIntTaskSchedulerTargetFps":144,"FFlagEnableDesktopApp":true}"#;
    let flags = fastflags::compute_with(&s, user_json, None);

    if flags.contains_key("DFINTTASKSCHEDULERTARGETFPS") {
        return Err("FPS flag must be stripped from ClientAppSettings".into());
    }
    if flags.get("FFLAGSELFCHECKCUSTOM").map(|(_, v)| v.as_str()) != Some("True") {
        return Err("user flag missing or wrong string normalization".into());
    }
    if flags.get("FFLAGDEBUGDISPLAYFPS").map(|(_, v)| v.as_str()) != Some("True") {
        return Err("overlay flag FFlagDebugDisplayFPS missing".into());
    }
    if flags.get("FFLAGENABLEDESKTOPAPP").map(|(_, v)| v.as_str()) != Some("False") {
        return Err("CHANNEL_PIN did not win over user flag".into());
    }

    let target = tmp.path().join("ClientSettings").join("ClientAppSettings.json");
    let bytes = fastflags::to_json(&flags);
    let written = fastflags::write_targets(std::slice::from_ref(&target), &bytes)?;
    if written != 1 || !target.is_file() {
        return Err("write_targets did not write target file".into());
    }
    let parsed: Value = serde_json::from_slice(&fs::read(&target).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    if !parsed.as_object().is_some_and(|m| m.values().all(Value::is_string)) {
        return Err("ClientAppSettings.json values must all be JSON strings".into());
    }
    Ok(())
}

fn check_global_xml() -> Result<(), String> {
    let tmp = TempDir::new("globalxml")?;
    let xml_path = tmp.path().join("GlobalBasicSettings_13.xml");
    let fixture = b"\xEF\xBB\xBF<roblox version=\"4\">\n  <Item class=\"UserGameSettings\">\n    <Properties>\n      <int name=\"FramerateCap\">60</int>\n      <token name=\"SavedQualityLevel\">5</token>\n      <string name=\"KeepMe\">untouched</string>\n    </Properties>\n  </Item>\n</roblox>\n";
    fs::write(&xml_path, fixture).map_err(|e| e.to_string())?;

    global_settings::update_file_for_self_check(&xml_path, 240, 8, true).map_err(|e| e.to_string())?;

    let out_bytes = fs::read(&xml_path).map_err(|e| e.to_string())?;
    if !out_bytes.starts_with(b"\xEF\xBB\xBF") {
        return Err("UTF-8 BOM was not preserved".into());
    }
    let out_str = String::from_utf8(out_bytes[3..].to_vec()).map_err(|e| e.to_string())?;
    if !out_str.contains("<int name=\"FramerateCap\">240</int>")
        || !out_str.contains("<token name=\"SavedQualityLevel\">8</token>")
        || !out_str.contains("<string name=\"KeepMe\">untouched</string>")
    {
        return Err("XML edits or untouched sibling nodes did not match".into());
    }
    let bak = PathBuf::from(format!("{}.muttstrap.bak", xml_path.display()));
    if !bak.is_file() {
        return Err("one-time .muttstrap.bak backup was not created".into());
    }
    if !fs::metadata(&xml_path).map_err(|e| e.to_string())?.permissions().readonly() {
        return Err("read-only attribute was not applied".into());
    }
    win::set_read_only(&xml_path, false).map_err(|e| e.to_string())?;
    Ok(())
}

fn check_versions_park_rename() -> Result<(), String> {
    let tmp = TempDir::new("versions")?;
    let versions = tmp.path().join("version");
    let parked = tmp.path().join("ParkedVersions");
    let state_file = tmp.path().join("version-profiles.json");

    let dir_a = versions.join("version-aaaa1111");
    let dir_b = parked.join("profile-profile-b");
    fs::create_dir_all(&dir_a).map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir_b).map_err(|e| e.to_string())?;
    fs::write(dir_a.join("marker.txt"), "build-A").map_err(|e| e.to_string())?;
    fs::write(dir_b.join("marker.txt"), "build-B").map_err(|e| e.to_string())?;

    let mut state = ProfilesState {
        active_profile_id: "profile-a".into(),
        active_install_profile_id: "profile-a".into(),
        active_install_version_guid: "version-aaaa1111".into(),
        profiles: vec![
            VersionProfile {
                id: "profile-a".into(),
                name: "Profile A".into(),
                pinned_version_guid: Some("version-aaaa1111".into()),
                installed_version_guid: Some("version-aaaa1111".into()),
                channel: "LIVE".into(),
            },
            VersionProfile {
                id: "profile-b".into(),
                name: "Profile B".into(),
                pinned_version_guid: Some("version-bbbb2222".into()),
                installed_version_guid: Some("version-bbbb2222".into()),
                channel: "LIVE".into(),
            },
        ],
    };

    let active_b = version_profiles::ensure_active_and_save(
        &mut state,
        &state_file,
        &versions,
        &parked,
        "profile-b",
        "version-bbbb2222",
    );
    if active_b != versions.join("version-bbbb2222") {
        return Err(format!("unexpected active path: {}", active_b.display()));
    }
    if win::reparse::is_reparse_point(&active_b) {
        return Err("active version directory must never be an NTFS junction".into());
    }
    if fs::read_to_string(active_b.join("marker.txt")).map_err(|e| e.to_string())? != "build-B" {
        return Err("incoming profile contents lost during unpark".into());
    }
    if fs::read_to_string(parked.join("profile-profile-a").join("marker.txt")).map_err(|e| e.to_string())? != "build-A" {
        return Err("outgoing profile contents lost during park".into());
    }

    version_profiles::save_profile_flags(tmp.path(), "profile-b", r#"{"FFlagProfileB":"True"}"#)
        .map_err(|e| e.to_string())?;
    let loaded = version_profiles::load_profile_flags(tmp.path(), "profile-b");
    if !loaded.contains("FFlagProfileB") {
        return Err("per-profile FastFlags did not round-trip".into());
    }
    Ok(())
}

fn check_dpapi_accounts() -> Result<(), String> {
    let tmp = TempDir::new("dpapi")?;
    let enc = dpapi::protect(b"self-check-secret-payload", Some(dpapi::ACCOUNT_ENTROPY))?;
    let dec = dpapi::unprotect(&enc, Some(dpapi::ACCOUNT_ENTROPY))?;
    if dec != b"self-check-secret-payload" {
        return Err("DPAPI round-trip mismatch".into());
    }
    if dpapi::unprotect(&enc, Some(b"Wrong.Entropy")).is_ok() {
        return Err("DPAPI unprotect unexpectedly succeeded with wrong entropy".into());
    }

    let store_path = tmp.path().join("accounts.json");
    let mut store = AccountStore::load(store_path.clone());
    store.upsert_account(
        StoredAccount {
            id: 1234567,
            name: "testuser".into(),
            display: "Test User".into(),
            cookie: "_|WARNING:-DO-NOT-SHARE-THIS.|_SELFCHECKTOKEN".into(),
            version_profile_id: Some("profile-b".into()),
            note: "offline".into(),
        },
        false,
    )?;

    let reloaded = AccountStore::load(store_path);
    let current = reloaded.current().ok_or("reloaded account store is empty")?;
    if current.id != 1234567 || current.version_profile_id.as_deref() != Some("profile-b") {
        return Err("reloaded account fields mismatch".into());
    }
    if !accounts::is_allowed_cookie_url("https://auth.roblox.com/v1/authentication-ticket")
        || accounts::is_allowed_cookie_url("https://evil.example/v1/auth")
        || accounts::is_allowed_cookie_url("http://auth.roblox.com/v1/auth")
    {
        return Err("cookie host allowlist check failed".into());
    }
    let cli = accounts::parse_launch_cli(&[
        "roblox://experiences/start?placeId=42".into(),
        "-multiinstance".into(),
        "-versionprofile".into(),
        "profile-b".into(),
    ]);
    if !cli.multi_instance || cli.version_profile.as_deref() != Some("profile-b") || cli.link.is_none() {
        return Err("CLI launch flags parser failed".into());
    }
    Ok(())
}

fn check_datacenter_map() -> Result<(), String> {
    let tmp = TempDir::new("dc")?;
    let cache = tmp.path().join("ipinfo-cache.json");

    if datacenters::lookup_datacenter("128.116.101.5") != Some("Chicago, US") {
        return Err("expected 128.116.101.5 -> Chicago, US in offline datacenter map".into());
    }
    if !datacenters::is_public_ipv4("128.116.101.5") {
        return Err("128.116.101.5 must be public IPv4".into());
    }
    for private in ["127.0.0.1", "10.0.0.1", "192.168.1.1", "100.64.0.1", "169.254.10.20"] {
        if datacenters::is_public_ipv4(private) {
            return Err(format!("{private} must be rejected as non-public IPv4"));
        }
    }
    let mut fetched = false;
    let region = datacenters::resolve_region_with_fetcher("128.116.101.5", false, &cache, |_| {
        fetched = true;
        None
    });
    if region.is_none() || fetched {
        return Err("offline datacenter hit should resolve without invoking network fetcher".into());
    }
    Ok(())
}

#[derive(Default)]
struct MockOptBackend {
    regs: Mutex<BTreeMap<(String, String), RegSnapshotValue>>,
}

impl MockOptBackend {
    fn seed_dword(&self, path: &str, name: &str, v: u32) {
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

    fn current_dword(&self, path: &str, name: &str) -> Option<u32> {
        self.regs
            .lock()
            .unwrap()
            .get(&(path.to_ascii_lowercase(), name.to_ascii_lowercase()))
            .and_then(|s| if s.existed { s.dword } else { None })
    }
}

impl OptimizerBackend for MockOptBackend {
    fn read_reg(&self, path: &str, name: &str) -> Result<RegSnapshotValue, String> {
        let key = (path.to_ascii_lowercase(), name.to_ascii_lowercase());
        Ok(self.regs.lock().unwrap().get(&key).cloned().unwrap_or(RegSnapshotValue {
            path: path.into(),
            name: name.into(),
            existed: false,
            kind: None,
            dword: None,
            text: None,
            bytes: None,
        }))
    }

    fn write_reg(&self, path: &str, name: &str, val: &RegWriteValue) -> Result<(), String> {
        let snap = match val {
            RegWriteValue::Dword(v) => RegSnapshotValue {
                path: path.into(),
                name: name.into(),
                existed: true,
                kind: Some(RegKind::Dword),
                dword: Some(*v),
                text: None,
                bytes: None,
            },
            RegWriteValue::Sz(s) | RegWriteValue::ExpandSz(s) => RegSnapshotValue {
                path: path.into(),
                name: name.into(),
                existed: true,
                kind: Some(val.kind()),
                dword: None,
                text: Some(s.clone()),
                bytes: None,
            },
            RegWriteValue::Binary(b) | RegWriteValue::MultiSz(b) => RegSnapshotValue {
                path: path.into(),
                name: name.into(),
                existed: true,
                kind: Some(val.kind()),
                dword: None,
                text: None,
                bytes: Some(b.clone()),
            },
            RegWriteValue::Qword(q) => RegSnapshotValue {
                path: path.into(),
                name: name.into(),
                existed: true,
                kind: Some(RegKind::Qword),
                dword: None,
                text: None,
                bytes: Some(q.to_le_bytes().to_vec()),
            },
        };
        self.regs
            .lock()
            .unwrap()
            .insert((path.to_ascii_lowercase(), name.to_ascii_lowercase()), snap);
        Ok(())
    }

    fn restore_reg(&self, snap: &RegSnapshotValue) -> Result<(), String> {
        let key = (snap.path.to_ascii_lowercase(), snap.name.to_ascii_lowercase());
        if snap.existed {
            self.regs.lock().unwrap().insert(key, snap.clone());
        } else {
            self.regs.lock().unwrap().remove(&key);
        }
        Ok(())
    }

    fn read_service_start(&self, _service: &str) -> Result<Option<u32>, String> {
        Ok(Some(3))
    }
    fn set_service_start(&self, _service: &str, _start_mode: &str) -> Result<(), String> {
        Ok(())
    }
    fn query_task(&self, _task_path: &str) -> Result<TaskState, String> {
        Ok(TaskState::Enabled)
    }
    fn set_task_enabled(&self, _task_path: &str, _enabled: bool) -> Result<(), String> {
        Ok(())
    }
    fn create_restore_point(&self) -> Result<(), String> {
        Ok(())
    }
    fn get_active_power_plan(&self) -> Result<String, String> {
        Ok("381b4222-f694-41f0-9685-ff5bb260df2e".into())
    }
    fn activate_performance_plan(&self) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn restore_power_plan(&self, _prev_plan: &str, _new_plan: Option<&str>) -> Result<(), String> {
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
        Ok("{00000000-0000-0000-0000-000000000000}".into())
    }
    fn set_qos_policy(&self, _on: bool) -> Result<(), String> {
        Ok(())
    }
}

fn check_optimizer_snapshot() -> Result<(), String> {
    let tmp = TempDir::new("optimizer")?;
    let state_file = tmp.path().join("optimizer-state.json");
    let backend = MockOptBackend::default();
    let reg_path = r"HKCU\Software\Microsoft\GameBar";
    backend.seed_dword(reg_path, "AllowAutoGameMode", 0);

    optimizer::apply_tweak_with(&state_file, &backend, "GameMode", false)?;
    if backend.current_dword(reg_path, "AllowAutoGameMode") != Some(1) {
        return Err("GameMode tweak did not write expected value".into());
    }
    // Re-applying must preserve the original snapshot-once baseline (0)
    optimizer::apply_tweak_with(&state_file, &backend, "GameMode", false)?;
    let snap = optimizer::load_state(&state_file)?;
    if !snap.features.contains_key("GameMode") {
        return Err("snapshot missing GameMode entry".into());
    }

    let reverted = optimizer::revert_all_with(&state_file, &backend)?;
    if reverted != 1 || backend.current_dword(reg_path, "AllowAutoGameMode") != Some(0) {
        return Err("revert_all_with did not restore original value 0".into());
    }
    Ok(())
}

struct MockSink {
    foreground: AtomicBool,
    events: Mutex<Vec<String>>,
}

impl InputSink for MockSink {
    fn send_key(&self, vk: u16, _scan: u16, _extended: bool, key_up: bool) {
        self.events
            .lock()
            .unwrap()
            .push(format!("k:{vk}:{}", if key_up { "up" } else { "dn" }));
    }
    fn send_mouse_click_step(&self, down: bool) {
        self.events.lock().unwrap().push(format!("m:{}", if down { "dn" } else { "up" }));
    }
    fn send_mouse_move_rel(&self, dx: i32, dy: i32) {
        self.events.lock().unwrap().push(format!("mv:{dx},{dy}"));
    }
    fn is_roblox_foreground(&self) -> bool {
        self.foreground.load(Ordering::Relaxed)
    }
}

struct MockPhys;
impl PhysicalKeySource for MockPhys {
    fn is_physically_held(&self, _vk: u16) -> bool {
        false
    }
}

fn check_macro_script() -> Result<(), String> {
    let ops = macro_engine::parse_script("dw w2 uw c m5,-3")?;
    if ops.len() != 5 {
        return Err(format!("expected 5 parsed ops, got {}", ops.len()));
    }
    let sink = MockSink { foreground: AtomicBool::new(true), events: Mutex::new(Vec::new()) };
    let stop = AtomicBool::new(false);
    let runner = MacroRunner::new(&sink, &MockPhys, &stop);
    macro_engine::run_script(&runner, "dw w2 uw c m5,-3").map_err(|r| format!("unexpected abort: {r:?}"))?;
    let events = sink.events.lock().unwrap().clone();
    if !events.iter().any(|e| e == "mv:5,-3") || !events.iter().any(|e| e == "m:dn") {
        return Err(format!("expected click and move events, got {events:?}"));
    }

    // Focus-loss abort safety check
    let sink_unfocused = MockSink { foreground: AtomicBool::new(false), events: Mutex::new(Vec::new()) };
    let runner2 = MacroRunner::new(&sink_unfocused, &MockPhys, &stop);
    match macro_engine::run_script(&runner2, "dw w10 uw") {
        Err(AbortReason::FocusLost) => Ok(()),
        other => Err(format!("expected FocusLost abort when unfocused, got {other:?}")),
    }
}

fn check_discord_ipc_frame() -> Result<(), String> {
    let hs = serde_json::to_vec(&discord_rpc::handshake_payload()).map_err(|e| e.to_string())?;
    let framed = pipe::encode_frame(pipe::OP_HANDSHAKE, &hs).map_err(|e| e.to_string())?;
    let mut cursor = Cursor::new(framed);
    let (op, body) = pipe::read_frame(&mut cursor).map_err(|e| e.to_string())?;
    if op != pipe::OP_HANDSHAKE || body != hs {
        return Err("handshake IPC frame round-trip failed".into());
    }

    let presence = discord_rpc::build_game_presence(&PresenceBuildInput {
        place_id: 2753915549,
        universe_name: "A".into(),
        job_id: "job-123".into(),
        server_kind: ServerKind::Public,
        allow_activity_joining: true,
        stream_mode: true,
        ..Default::default()
    });
    if !presence.buttons.is_empty() {
        return Err("StreamMode must suppress Discord RPC join buttons".into());
    }
    if discord_rpc::pad_discord_text("A").chars().count() < 2 {
        return Err("short Discord text must be padded to >= 2 chars".into());
    }
    let act_bytes = serde_json::to_vec(&discord_rpc::set_activity_payload(42, Some(&presence), "nonce-1"))
        .map_err(|e| e.to_string())?;
    let act_frame = pipe::encode_frame(pipe::OP_FRAME, &act_bytes).map_err(|e| e.to_string())?;
    let mut c2 = Cursor::new(act_frame);
    let (op2, body2) = pipe::read_frame(&mut c2).map_err(|e| e.to_string())?;
    if op2 != pipe::OP_FRAME || body2 != act_bytes {
        return Err("SET_ACTIVITY IPC frame round-trip failed".into());
    }
    Ok(())
}

fn check_mods_overlay() -> Result<(), String> {
    if !mods::is_forbidden_mod_target("ClientSettings/ClientAppSettings.json")
        || !mods::is_forbidden_mod_target("evil.dll")
        || !mods::is_forbidden_mod_target("../escape.png")
    {
        return Err("forbidden mod target guard failed".into());
    }

    let tmp = TempDir::new("mods")?;
    let build = tmp.path().join("build");
    let mods_root = tmp.path().join("Mods");
    let cursors = tmp.path().join("Cursors");
    fs::create_dir_all(build.join("content").join("textures")).map_err(|e| e.to_string())?;
    fs::create_dir_all(mods_root.join("content").join("textures")).map_err(|e| e.to_string())?;
    fs::create_dir_all(&cursors).map_err(|e| e.to_string())?;

    let target_file = build.join("content").join("textures").join("sample.png");
    fs::write(&target_file, b"ORIGINAL_BYTES").map_err(|e| e.to_string())?;
    fs::write(mods_root.join("content").join("textures").join("sample.png"), b"MODDED_BYTES")
        .map_err(|e| e.to_string())?;
    fs::write(mods_root.join("blocked.dll"), b"MZ").map_err(|e| e.to_string())?;

    let report = mods::sync_mods(&build, &mods_root, &cursors, &ModsSettings::default())?;
    if report.skipped_forbidden.is_empty() {
        return Err("blocked .dll was not counted as skipped".into());
    }
    if fs::read(&target_file).map_err(|e| e.to_string())? != b"MODDED_BYTES" {
        return Err("mod file was not copied into build".into());
    }
    if build.join("blocked.dll").exists() {
        return Err("forbidden .dll leaked into build".into());
    }

    let restored = mods::restore_mods(&build)?;
    if restored < 1 || fs::read(&target_file).map_err(|e| e.to_string())? != b"ORIGINAL_BYTES" {
        return Err("restore_mods did not restore original file byte-for-byte".into());
    }
    Ok(())
}

fn check_bundled_presets() -> Result<(), String> {
    if presets::all_bundled_count() != 56 {
        return Err(format!("expected 56 bundled public presets, got {}", presets::all_bundled_count()));
    }
    let cleaned = presets::sanitize_preset(
        r#"{"DFIntPhysicsSenderRate":60,"DFIntTaskSchedulerTargetFps":999,"FFlagGoodFlag":"True"}"#,
    )?;
    if cleaned.len() != 1 || cleaned[0].0 != "FFlagGoodFlag" {
        return Err(format!("preset sanitizer did not strip forbidden flags: {cleaned:?}"));
    }
    Ok(())
}

struct MockDpapiCodec;
impl DpapiCodec for MockDpapiCodec {
    fn protect(&self, plaintext: &[u8], _entropy: Option<&[u8]>) -> Result<String, String> {
        Ok(format!("mock:{}", String::from_utf8_lossy(plaintext)))
    }
    fn unprotect(&self, encoded: &str, _entropy: Option<&[u8]>) -> Result<Vec<u8>, String> {
        encoded
            .strip_prefix("mock:")
            .map(|s| s.as_bytes().to_vec())
            .ok_or_else(|| "invalid mock dpapi blob".into())
    }
}

fn check_importer_selective() -> Result<(), String> {
    let tmp = TempDir::new("importer")?;
    let local = tmp.path().join("Local");
    let roaming = tmp.path().join("Roaming");
    let dest = tmp.path().join("MuttstrapDest");

    let bs = local.join("Bloxstrap");
    let bs_cs = bs.join("Modifications").join("ClientSettings");
    let bs_tex = bs.join("Modifications").join("content").join("textures");
    fs::create_dir_all(&bs_cs).map_err(|e| e.to_string())?;
    fs::create_dir_all(&bs_tex).map_err(|e| e.to_string())?;
    fs::write(bs.join("Settings.json"), r#"{"UseFastFlagManager":true}"#).map_err(|e| e.to_string())?;
    fs::write(
        bs_cs.join("ClientAppSettings.json"),
        r#"{"FFlagImportedOk":"True","DFIntPhysicsSenderRate":"999","DFIntTaskSchedulerTargetFps":"144"}"#,
    )
    .map_err(|e| e.to_string())?;
    fs::write(bs_tex.join("ok.png"), b"PNGDATA").map_err(|e| e.to_string())?;
    fs::write(bs.join("Modifications").join("bad.dll"), b"MZ").map_err(|e| e.to_string())?;

    let sources = importer::detect_sources_in(&local, &roaming);
    let src = sources.first().ok_or("failed to detect Bloxstrap source")?;
    let defaults = ImportSelection::safe_defaults(&src.available);
    if defaults.accounts {
        return Err("ImportSelection::safe_defaults must default accounts to false".into());
    }

    let sel = ImportSelection {
        fast_flags: true,
        mods: true,
        settings_and_fps: false,
        integrations: false,
        version_profiles: false,
        accounts: false,
    };
    let report = importer::execute_import_with_codec(src, &sel, ImportMode::Merge, &dest, &MockDpapiCodec)?;
    if report.imported_flags != 1 || report.stripped_flags < 2 || report.imported_mods != 1 {
        return Err(format!("unexpected import report: {report:?}"));
    }
    if dest.join("Mods").join("bad.dll").exists() {
        return Err("importer copied forbidden .dll into Mods".into());
    }
    Ok(())
}

fn check_crash_rules() -> Result<(), String> {
    let our_session = AppLogSession {
        name: "muttstrap.log".into(),
        is_background_updater: false,
        text: "[Launch] Closed 1 running Roblox process(es).".into(),
    };
    let their_log = "2026-03-01T12:00:05.000Z,0.1,1,6 [FLog::Error] OS_ERRNO: 10013
WSAEACCES".to_owned();

    // Ours rules must always take priority over Theirs rules
    let v_ours = crash_analyzer::evaluate(&[our_session], std::slice::from_ref(&their_log));
    if v_ours.fault != Fault::Ours {
        return Err(format!("expected Fault::Ours priority, got {:?}", v_ours.fault));
    }

    let v_theirs = crash_analyzer::evaluate(&[], &[their_log]);
    if v_theirs.fault != Fault::Theirs {
        return Err(format!("expected Fault::Theirs on socket 10013, got {:?}", v_theirs.fault));
    }

    let window_log = "2026-03-01T10:00:00.000Z old\n2026-03-01T12:00:10.000Z inside\n2026-03-01T14:00:00.000Z future\n";
    let start_ms = crash_analyzer::parse_timestamp_utc_ms("2026-03-01T12:00:00.000Z").ok_or("ts parse failed")?;
    let end_ms = crash_analyzer::parse_timestamp_utc_ms("2026-03-01T12:00:20.000Z").ok_or("ts parse failed")?;
    let narrowed = crash_analyzer::narrow_to_window(window_log, start_ms, end_ms);
    if !narrowed.contains("inside") || narrowed.contains("old") || narrowed.contains("future") {
        return Err(format!("narrow_to_window failed: {narrowed}"));
    }
    Ok(())
}

fn check_log_scrubber() -> Result<(), String> {
    let raw = r#"Loaded C:\Users\Alice\AppData\Local\Muttstrap and JSON C:\\Users\\Alice\\file for user Alice"#;
    let scrubbed = scrubber::scrub_with(raw, Some(r"C:\Users\Alice"), Some("Alice"));
    if scrubbed.contains("Alice") || !scrubbed.contains(scrubber::PROFILE_PLACEHOLDER) || !scrubbed.contains(scrubber::USERNAME_PLACEHOLDER) {
        return Err(format!("profile/username scrub failed: {scrubbed}"));
    }

    // 2-char username must not corrupt ordinary words
    let short_ok = scrubber::scrub_with("Allow all calls", None, Some("Al"));
    if short_ok != "Allow all calls" {
        return Err(format!("2-char username corrupted text: {short_ok}"));
    }

    let launch = "roblox-player:1+launchmode:play+gameinfo:SECRET_TICKET+placelauncherurl:https%3A%2F%2Fexample%2F?accessCode=ABC&linkCode=DEF&privateServerLinkCode=GHI .ROBLOSECURITY=TOPSECRET";
    let scrubbed_launch = scrubber::scrub_launch_args_with(launch, Some(r"C:\Users\Alice"), Some("Alice"));
    for leak in ["SECRET_TICKET", "ABC", "DEF", "GHI", "TOPSECRET"] {
        if scrubbed_launch.contains(leak) {
            return Err(format!("launch scrubber leaked '{leak}': {scrubbed_launch}"));
        }
    }
    Ok(())
}

fn check_i18n_26_cultures() -> Result<(), String> {
    if crate::i18n::CULTURES.len() != 26 {
        return Err("expected 26 cultures".into());
    }
    for c in crate::i18n::CULTURES {
        if crate::i18n::t(c.code, "nav_settings").is_empty() {
            return Err(format!("missing nav_settings for {}", c.code));
        }
    }
    if crate::i18n::t("tr", "nav_settings") != "Ayarlar" {
        return Err("Turkish localization lookup mismatch".into());
    }
    Ok(())
}

fn check_hybrid_live_flags() -> Result<(), String> {
    if fastflags::normalize_flag_name("DFlagDisableDPIScale") != "DFFlagDisableDPIScale" {
        return Err("DFlag normalization failed".into());
    }
    if crate::live_flags::builds_align(Some("version-11111111"), Some("version-22222222")) {
        return Err("build mismatch guard failed to block mismatched builds".into());
    }
    if !crate::live_flags::builds_align(Some("version-11111111"), Some("VERSION-11111111")) {
        return Err("build alignment guard rejected matching builds".into());
    }
    if crate::live_flags::encode_flag_value(crate::offset_discovery::FlagValueType::String, "sixteen_byte_str").is_ok() {
        return Err("SSO 15-byte string cap was bypassed".into());
    }
    Ok(())
}

fn check_win11_proxy_studio_history() -> Result<(), String> {
    if win::proxy::pick_proxy_entry("http=10.0.0.1:8080;https=10.0.0.2:8443", true).as_deref()
        != Some("http://10.0.0.2:8443")
    {
        return Err("WinHTTP proxy string parsing failed".into());
    }
    if crate::studio::studio_package_folder("RobloxStudio.zip").as_deref() != Some("") {
        return Err("Studio package mapping failed".into());
    }
    let tmp = TempDir::new("history")?;
    let hp = tmp.path().join("history.json");
    crate::playtime::record_visit_at(
        &hp,
        12345,
        67890,
        "SelfCheck Game",
        "job-abc",
        ServerKind::Public,
        "Ashburn, US",
        1_700_000_000,
        90,
    );
    let loaded = crate::playtime::load(&hp);
    if loaded.recent.len() != 1 || loaded.playtime["u:67890"].total_secs != 90 {
        return Err("playtime history persistence failed".into());
    }
    Ok(())
}

fn check_ffm_companion_bridge() -> Result<(), String> {
    let tmp = TempDir::new("ffm-companion")?;
    let ffm_dir = tmp.path().join(".FFlagManager");
    fs::create_dir_all(&ffm_dir).map_err(|e| e.to_string())?;
    let raw_settings = br#"{"enforcement_mode":"turbo","fps_unlocker_enabled":true,"scheduled_apply_delay":3,"auto_launch_enabled":true}"#;
    let raw_flags = br#"[{"name":"DFlagDebugSkyGray","value":"True","type":"bool","enabled":true},{"name":"DFIntDataSenderRate","value":"1","type":"int","enabled":true}]"#;
    let raw_presets = br##"[{"id":"ffm1","name":"FFM Comp","color":"#00d4aa","added_at":1700000000,"flags":[{"name":"FFlagTestA","value":"True","type":"bool"}]}]"##;
    fs::write(ffm_dir.join("settings.json"), raw_settings).map_err(|e| e.to_string())?;
    fs::write(ffm_dir.join("user_flags.json"), raw_flags).map_err(|e| e.to_string())?;
    fs::write(ffm_dir.join("presets.json"), raw_presets).map_err(|e| e.to_string())?;

    let store = Settings::open(tmp.path().join("settings.json"));
    let st = crate::ffm_bridge::probe_status_in(Some(ffm_dir.clone()), true, &store);
    if !st.installed || !st.running || st.enabled_flag_count != 1 || st.preset_count != 1 {
        return Err(format!("unexpected FFM probe status: {st:?}"));
    }
    if !crate::ffm_bridge::should_yield_live_memory(&store, &st)
        || !crate::ffm_bridge::should_skip_startup_json(&store, &st)
        || !crate::ffm_bridge::should_yield_gbs(&store, &st)
        || !crate::ffm_bridge::has_protocol_conflict(&store, &st)
    {
        return Err("FFM companion yield/conflict guards did not engage".into());
    }
    let ffm_entries = crate::ffm_bridge::parse_user_flags(raw_flags);
    let merged = fastflags::compute_with_ffm(
        &store,
        r#"{"DFFlagDebugSkyGray":"False"}"#,
        None,
        &ffm_entries,
        crate::ffm_bridge::FlagMergeMode::FfmWins,
    );
    if merged.get("DFFLAGDEBUGSKYGRAY").map(|(_, v)| v.as_str()) != Some("True") {
        return Err("FFM Wins merge failed".into());
    }
    // Verify FFM's settings.json stayed completely untouched (read-only invariant)
    if fs::read(ffm_dir.join("settings.json")).map_err(|e| e.to_string())? != raw_settings {
        return Err("FFM settings.json was mutated".into());
    }
    let peer_dir = tmp.path().join("bridge");
    let live_peer = crate::ffm_bridge::PeerHeartbeat {
        schema_version: 1,
        app: "ffm".into(),
        pid: std::process::id(),
        running: true,
        ..Default::default()
    };
    crate::ffm_bridge::write_peer_file(&peer_dir.join("ffm.json"), &live_peer).map_err(|e| e.to_string())?;
    if crate::ffm_bridge::read_peer_ffm_from(&peer_dir).is_none() {
        return Err("live peer heartbeat read failed".into());
    }
    let up_path = tmp.path().join("user-presets.json");
    presets::save_user_preset(
        &up_path,
        presets::UserPreset {
            id: "self-p1".into(),
            name: "SelfCheck".into(),
            color: "#00d4aa".into(),
            source: "user".into(),
            created_at: 1,
            flags: vec![("FFlagDebugDisplayFPS".into(), "True".into())],
            ..Default::default()
        },
    )?;
    if presets::load_user_presets(&up_path).len() != 1 {
        return Err("user-presets.json persistence failed".into());
    }
    Ok(())
}

fn check_user_presets_and_mods() -> Result<(), String> {
    let tmp = TempDir::new("upresets-mods")?;
    let builtin = tmp.path().join("BuiltInMods");
    let written = mods::materialize_bundled_assets(&builtin).map_err(|e| e.to_string())?;
    if written != mods::BUNDLED_ASSET_COUNT {
        return Err(format!("expected {} materialized bundled mod assets, got {written}", mods::BUNDLED_ASSET_COUNT));
    }
    let build = tmp.path().join("build");
    let mods_dir = tmp.path().join("Mods");
    let pack_dir = tmp.path().join("CursorPack");
    fs::create_dir_all(build.join("content").join("sounds")).map_err(|e| e.to_string())?;
    fs::write(build.join("content").join("sounds").join("ouch.ogg"), b"STOCK").map_err(|e| e.to_string())?;
    let cfg = ModsSettings { classic_death_sound: true, ..Default::default() };
    let rep = mods::sync_mods(&build, &mods_dir, &pack_dir, &cfg)?;
    if rep.applied == 0 || !fs::read(build.join("content/sounds/ouch.ogg")).map_err(|e| e.to_string())?.starts_with(b"OggS") {
        return Err("classic_death_sound overlay failed".into());
    }
    mods::restore_mods(&build)?;
    if fs::read(build.join("content/sounds/ouch.ogg")).map_err(|e| e.to_string())? != b"STOCK" {
        return Err("classic_death_sound restore failed".into());
    }
    let up = tmp.path().join("user-presets.json");
    presets::save_user_preset(
        &up,
        presets::UserPreset {
            id: "sc-u1".into(),
            name: "SC User Preset".into(),
            color: "#00d4aa".into(),
            source: "user".into(),
            created_at: 1,
            flags: vec![("FFlagDebugSkyGray".into(), "True".into())],
            ..Default::default()
        },
    )?;
    if presets::resolve_preset_flags_with("sc-u1", &up).is_none() {
        return Err("user preset resolution failed".into());
    }
    presets::delete_user_preset(&up, "sc-u1")?;
    if !presets::load_user_presets(&up).is_empty() {
        return Err("user preset deletion failed".into());
    }
    Ok(())
}

fn check_game_profiles_live() -> Result<(), String> {
    let tmp = TempDir::new("gprof-live")?;
    let path = tmp.path().join("game-profiles.json");
    let prof = crate::game_profiles::GameProfile {
        place_id: 6872265039,
        label: "BedWars".into(),
        preset_id: Some("BedWars v2".into()),
        macro_profile: Some("tsb".into()),
        fps_cap: Some(240),
    };
    crate::game_profiles::upsert(&path, prof)?;
    let loaded = crate::game_profiles::load(&path);
    let (_, out_on) = crate::game_profiles::decide_join_outcome(&loaded, 6872265039, true, false);
    let (_, out_off) = crate::game_profiles::decide_join_outcome(&loaded, 6872265039, false, false);
    let (_, out_ffm) = crate::game_profiles::decide_join_outcome(&loaded, 6872265039, true, true);
    if !matches!(out_on, crate::game_profiles::JoinOutcome::Applied { live_applied: true, .. })
        || !matches!(out_off, crate::game_profiles::JoinOutcome::SkippedLiveDisabled { .. })
        || !matches!(out_ffm, crate::game_profiles::JoinOutcome::YieldedToFfm { .. })
    {
        return Err("game_profiles decision matrix mismatch".into());
    }
    let mut flags = std::collections::HashMap::new();
    flags.insert(
        "DebugSkyGray".into(),
        crate::offset_discovery::DiscoveredFlag {
            rva: 0x1234,
            flag_type: crate::offset_discovery::FlagValueType::Bool,
            full_name: "FFlagDebugSkyGray".into(),
            value: None,
        },
    );
    let dummy = crate::offset_loader::LoadedOffsets {
        source_id: "selfcheck".into(),
        target_build: Some("version-test".into()),
        generated_at: 0,
        structs: crate::offset_discovery::StructOffsets::default(),
        flags,
    };
    if !crate::offset_loader::export_offsets(&dummy, "hpp")?.contains("0x1234")
        || !crate::offset_loader::export_offsets(&dummy, "json")?.contains("DebugSkyGray")
        || !crate::offset_loader::export_offsets(&dummy, "txt")?.contains("0x1234")
    {
        return Err("offset_loader::export_offsets format check failed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_20_offline_self_checks_pass() {
        assert_eq!(SUBSYSTEM_CHECKS.len(), 20);
        for (name, check) in SUBSYSTEM_CHECKS {
            assert_eq!(check(), Ok(()), "self-check failed for subsystem '{name}'");
        }
        assert_eq!(run(), 0);
    }
}
