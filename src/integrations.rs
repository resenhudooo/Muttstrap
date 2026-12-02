//! Integrations page <-> `%APPDATA%\Muttstrap\integrations.json`,
//! plus `Stream Mode` (`settings.json -> enableStreamMode`), Studio RPC plugin/bridge sync,
//! and Custom Integrations editing rows (`ui/pages/integrations.slint`).
use crate::settings::{self, Settings};
use crate::{
    custom_integrations, stream_mode, studio_rpc, AppWindow, CustomIntegrationRow, IntegrationPrefs,
    IntegrationsExtra,
};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::{fs, io};

/// Delegates to `activity::on_roblox_launch` so callers can enter via either module.
pub fn on_roblox_launch(store: &Arc<Settings>, launch_utc_secs: u64) {
    crate::activity::on_roblox_launch(store, launch_utc_secs);
}

/// Masterstrap treats anything bigger as corrupt and falls back to defaults.
const MAX_BYTES: u64 = 128 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Integrations {
    pub enable_activity_tracking: bool,
    pub show_server_details: bool,
    pub use_disable_app_patch: bool,
    pub enable_auto_rejoin: bool,
    pub auto_rejoin_delay_seconds: i32,
    pub auto_rejoin_same_server: bool,
    pub use_discord_rich_presence: bool,
    pub allow_activity_joining: bool,
    pub show_account_on_rich_presence: bool,
    pub enable_studio_discord_presence: bool,
    pub studio_show_script_details: bool,
    pub custom_integrations: Vec<CustomIntegration>,
}

impl Default for Integrations {
    fn default() -> Self {
        Self {
            enable_activity_tracking: true,
            show_server_details: false,
            use_disable_app_patch: false,
            enable_auto_rejoin: false,
            auto_rejoin_delay_seconds: 5,
            auto_rejoin_same_server: true,
            use_discord_rich_presence: true,
            allow_activity_joining: false,
            show_account_on_rich_presence: false,
            enable_studio_discord_presence: false,
            studio_show_script_details: true,
            custom_integrations: Vec::new(),
        }
    }
}

/// An app started alongside Roblox.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct CustomIntegration {
    pub name: String,
    pub location: String,
    pub launch_args: String,
    pub auto_close: bool,
}

/// Page rows: (struct field, IntegrationPrefs getter, setter).
macro_rules! each_row {
    ($m:ident) => {
        $m!(enable_activity_tracking, get_activity_tracking, set_activity_tracking);
        $m!(show_server_details, get_server_details, set_server_details);
        $m!(use_disable_app_patch, get_disable_app_patch, set_disable_app_patch);
        $m!(enable_auto_rejoin, get_auto_rejoin, set_auto_rejoin);
        $m!(auto_rejoin_same_server, get_rejoin_same_server, set_rejoin_same_server);
        $m!(use_discord_rich_presence, get_discord_presence, set_discord_presence);
        $m!(allow_activity_joining, get_activity_joining, set_activity_joining);
        $m!(show_account_on_rich_presence, get_show_account, set_show_account);
        $m!(enable_studio_discord_presence, get_studio_presence, set_studio_presence);
        $m!(studio_show_script_details, get_studio_script_details, set_studio_script_details);
    };
}

pub fn path() -> PathBuf {
    settings::app_dir().join("integrations.json")
}

/// Fills the Integrations page from disk and starts Studio RPC if enabled.
pub fn wire(app: &AppWindow, store: &Arc<Settings>) {
    let cfg = load(&path());
    wire_with_config(app, store, &cfg);
    if std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none() {
        studio_rpc::apply(&cfg, store);
    }
}

/// Pure UI wiring helper (separated from `studio_rpc::apply` so unit tests never touch `%LOCALAPPDATA%` or bind ports).
pub fn wire_with_config(app: &AppWindow, store: &Settings, cfg: &Integrations) {
    show(app, cfg);
    let extra = app.global::<IntegrationsExtra>();
    extra.set_stream_mode(stream_mode::is_active(store));
    extra.set_studio_plugin_installed(studio_rpc::is_plugin_installed());
    extra.set_studio_plugin_status(Default::default());
    extra.set_custom_integrations(to_model(&cfg.custom_integrations));

    let weak = app.as_weak();
    extra.on_stream_mode_toggled(move |on| {
        if let Some(a) = weak.upgrade() {
            a.global::<crate::SettingsBridge>().set_stream_mode(on);
        }
    });

    let weak = app.as_weak();
    extra.on_install_studio_plugin(move || {
        let Some(a) = weak.upgrade() else { return };
        let ex = a.global::<IntegrationsExtra>();
        match studio_rpc::install_plugin_default() {
            Ok(_) => {
                ex.set_studio_plugin_installed(true);
                ex.set_studio_plugin_status("Plugin installed to Roblox Studio Plugins.".into());
            }
            Err(msg) => {
                ex.set_studio_plugin_status(msg.into());
            }
        }
    });

    let weak = app.as_weak();
    extra.on_add_custom_integration(move || {
        let Some(a) = weak.upgrade() else { return };
        let ex = a.global::<IntegrationsExtra>();
        let mut items = rows_to_vec(&ex.get_custom_integrations());
        items.push(CustomIntegrationRow {
            name: "New Integration".into(),
            location: "".into(),
            launch_args: "".into(),
            auto_close: true,
        });
        ex.set_custom_integrations(ModelRc::from(Rc::new(VecModel::from(items))));
    });

    let weak = app.as_weak();
    extra.on_remove_custom_integration(move |idx| {
        let Some(a) = weak.upgrade() else { return };
        let ex = a.global::<IntegrationsExtra>();
        let mut items = rows_to_vec(&ex.get_custom_integrations());
        if let Ok(i) = usize::try_from(idx) {
            if i < items.len() {
                items.remove(i);
                ex.set_custom_integrations(ModelRc::from(Rc::new(VecModel::from(items))));
            }
        }
    });

    let weak = app.as_weak();
    extra.on_update_custom_integration(move |idx, name, location, launch_args, auto_close| {
        let Some(a) = weak.upgrade() else { return };
        let ex = a.global::<IntegrationsExtra>();
        let Ok(i) = usize::try_from(idx) else { return };
        let model = ex.get_custom_integrations();
        if i < model.row_count() {
            model.set_row_data(
                i,
                CustomIntegrationRow {
                    name,
                    location,
                    launch_args,
                    auto_close,
                },
            );
        }
    });

    let weak = app.as_weak();
    extra.on_browse_custom_integration(move |idx| {
        let Some(a) = weak.upgrade() else { return };
        let Ok(i) = usize::try_from(idx) else { return };
        let Some(picked) = custom_integrations::pick_executable() else { return };
        let ex = a.global::<IntegrationsExtra>();
        let model = ex.get_custom_integrations();
        if let Some(mut row) = model.row_data(i) {
            let cur_name = row.name.trim().to_owned();
            if cur_name.is_empty() || cur_name == "New Integration" {
                if let Some(stem) = Path::new(&picked).file_stem().map(|s| s.to_string_lossy().into_owned()) {
                    row.name = stem.into();
                }
            }
            row.location = picked.into();
            model.set_row_data(i, row);
        }
    });
}

/// Footer Save. False when the file exists but is unreadable (it is not overwritten) or the write failed.
pub fn save(app: &AppWindow) -> bool {
    let p = path();
    match save_file(&p, |v| {
        take(app, v);
        take_custom_integrations(app, v);
    }) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("{} not saved: {e}", p.display());
            false
        }
    }
}

/// Footer Save + StreamMode persistence + Studio RPC sync.
pub fn save_and_apply(app: &AppWindow, store: &Settings) -> bool {
    let stream_on = app.global::<IntegrationsExtra>().get_stream_mode();
    stream_mode::set_active(store, stream_on);
    let ok = save(app);
    let cfg = load(&path());
    studio_rpc::apply(&cfg, store);
    app.global::<IntegrationsExtra>()
        .set_studio_plugin_installed(studio_rpc::is_plugin_installed());
    ok
}

fn to_model(items: &[CustomIntegration]) -> ModelRc<CustomIntegrationRow> {
    let rows: Vec<CustomIntegrationRow> = items
        .iter()
        .map(|c| CustomIntegrationRow {
            name: c.name.as_str().into(),
            location: c.location.as_str().into(),
            launch_args: c.launch_args.as_str().into(),
            auto_close: c.auto_close,
        })
        .collect();
    ModelRc::from(Rc::new(VecModel::from(rows)))
}

fn rows_to_vec(model: &ModelRc<CustomIntegrationRow>) -> Vec<CustomIntegrationRow> {
    (0..model.row_count()).filter_map(|i| model.row_data(i)).collect()
}

fn show(app: &AppWindow, v: &Integrations) {
    let p = app.global::<IntegrationPrefs>();
    macro_rules! put {
        ($f:ident, $get:ident, $set:ident) => {
            p.$set(v.$f);
        };
    }
    each_row!(put);
}

fn take(app: &AppWindow, v: &mut Integrations) {
    let p = app.global::<IntegrationPrefs>();
    macro_rules! get {
        ($f:ident, $get:ident, $set:ident) => {
            v.$f = p.$get();
        };
    }
    each_row!(get);
}

fn take_custom_integrations(app: &AppWindow, v: &mut Integrations) {
    let ex = app.global::<IntegrationsExtra>();
    let model = ex.get_custom_integrations();
    v.custom_integrations = rows_to_vec(&model)
        .into_iter()
        .map(|r| CustomIntegration {
            name: r.name.into(),
            location: r.location.into(),
            launch_args: r.launch_args.into(),
            auto_close: r.auto_close,
        })
        .collect();
}

enum Disk {
    Missing,
    Read(Integrations),
    Unreadable,
}

fn read(path: &Path) -> Disk {
    let len = match fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Disk::Missing,
        Err(_) => return Disk::Unreadable,
    };
    // an empty file holds nothing worth keeping (Masterstrap: defaults)
    if len == 0 {
        return Disk::Missing;
    }
    if len > MAX_BYTES {
        return Disk::Unreadable;
    }
    let Ok(bytes) = fs::read(path) else { return Disk::Unreadable };
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    match serde_json::from_slice::<Option<Integrations>>(body) {
        Ok(Some(v)) => Disk::Read(v),
        Ok(None) => Disk::Missing, // `null`
        Err(_) => Disk::Unreadable,
    }
}

/// The saved settings, or defaults when the file is missing, empty, too big or broken.
pub fn load(path: &Path) -> Integrations {
    match read(path) {
        Disk::Read(v) => v,
        _ => Integrations::default(),
    }
}

/// Applies `change` to what is on disk and writes the result atomically if anything changed.
/// A file that exists but can't be read is never overwritten.
fn save_file(path: &Path, change: impl FnOnce(&mut Integrations)) -> Result<(), String> {
    let disk = read(path);
    let base = match &disk {
        Disk::Read(v) => v.clone(),
        _ => Integrations::default(),
    };
    let mut new = base.clone();
    change(&mut new);
    if new == base {
        return Ok(());
    }
    if matches!(disk, Disk::Unreadable) {
        return Err("the file is unreadable or over 128 KiB; left as is".into());
    }
    let bytes = serde_json::to_vec_pretty(&new).map_err(|e| e.to_string())?;
    settings::write_atomic(path, &bytes).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("muttstrap-int-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("integrations.json")
    }

    #[test]
    fn roundtrip_drops_unknown_keys_and_keeps_custom_integrations() {
        let p = tmp("roundtrip");
        fs::write(&p, br#"{"enableAutoRejoin":true,"autoRejoinDelaySeconds":9,"mystery":1,
            "customIntegrations":[{"name":"OBS","location":"C:\\obs.exe","launchArgs":"","autoClose":true}]}"#)
        .unwrap();
        let v = load(&p);
        assert!(v.enable_auto_rejoin && v.enable_activity_tracking, "missing keys take defaults");
        save_file(&p, |v| v.show_server_details = true).unwrap();
        let disk: Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
        assert!(disk.get("mystery").is_none());
        assert_eq!(disk["autoRejoinDelaySeconds"], 9);
        assert_eq!(disk["showServerDetails"], true);
        assert_eq!(disk["customIntegrations"][0]["name"], "OBS");
        assert_eq!(load(&p), Integrations { show_server_details: true, ..v });
        fs::remove_dir_all(p.parent().unwrap()).ok();
    }

    #[test]
    fn missing_file_is_created_only_when_something_changed() {
        let p = tmp("missing");
        save_file(&p, |_| {}).unwrap();
        assert!(!p.exists());
        save_file(&p, |v| v.use_discord_rich_presence = false).unwrap();
        assert!(!load(&p).use_discord_rich_presence);
        fs::remove_dir_all(p.parent().unwrap()).ok();
    }

    #[test]
    fn bad_or_oversized_files_give_defaults_and_are_not_overwritten() {
        let big = format!("{{\"x\":\"{}\"}}", "a".repeat(MAX_BYTES as usize));
        for (name, body) in [("broken", "{nope"), ("wrongtype", r#"{"enableAutoRejoin":"yes"}"#), ("big", big.as_str())] {
            let p = tmp(name);
            fs::write(&p, body).unwrap();
            assert_eq!(load(&p), Integrations::default(), "{name}");
            save_file(&p, |_| {}).unwrap(); // unchanged page: nothing to do
            assert!(save_file(&p, |v| v.enable_auto_rejoin = true).is_err(), "{name}");
            assert_eq!(fs::read_to_string(&p).unwrap(), body, "{name}");
            fs::remove_dir_all(p.parent().unwrap()).ok();
        }
        for (name, body) in [("empty", ""), ("null", "null")] {
            let p = tmp(name);
            fs::write(&p, body).unwrap();
            assert_eq!(load(&p), Integrations::default(), "{name}");
            save_file(&p, |v| v.enable_auto_rejoin = true).unwrap();
            assert!(load(&p).enable_auto_rejoin, "{name}");
            fs::remove_dir_all(p.parent().unwrap()).ok();
        }
    }

    #[test]
    fn page_rows_and_disabled_unless_rules() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let ui = app.global::<IntegrationPrefs>();
        let defaults = Integrations::default();
        show(&app, &defaults);
        assert!(!ui.get_rejoin_same_server_enabled(), "off while auto rejoin is off");
        assert!(!ui.get_studio_script_details_enabled(), "off while Studio presence is off");
        ui.set_auto_rejoin(true);
        ui.set_studio_presence(true);
        assert!(ui.get_rejoin_same_server_enabled());
        assert!(ui.get_studio_script_details_enabled());

        let mut v = defaults.clone();
        take(&app, &mut v);
        assert_eq!(v, Integrations { enable_auto_rejoin: true, enable_studio_discord_presence: true, ..defaults });
    }

    #[test]
    fn custom_integrations_ui_rows_and_stream_mode_roundtrip() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let sp = std::env::temp_dir().join(format!("muttstrap-int-s-{}.json", std::process::id()));
        let _ = fs::remove_file(&sp);
        let store = Settings::open(sp.clone());
        let cfg = Integrations {
            custom_integrations: vec![CustomIntegration {
                name: "OBS".into(),
                location: r"C:\obs.exe".into(),
                launch_args: "--start".into(),
                auto_close: false,
            }],
            ..Default::default()
        };
        wire_with_config(&app, &store, &cfg);
        let ex = app.global::<IntegrationsExtra>();
        assert!(!ex.get_stream_mode());
        ex.set_stream_mode(true);
        stream_mode::set_active(&store, ex.get_stream_mode());
        assert!(stream_mode::is_active(&store));

        assert_eq!(ex.get_custom_integrations().row_count(), 1);
        ex.invoke_add_custom_integration();
        assert_eq!(ex.get_custom_integrations().row_count(), 2);
        ex.invoke_update_custom_integration(
            1,
            "RTSS".into(),
            r"C:\rtss.exe".into(),
            "--tray".into(),
            true,
        );
        ex.invoke_remove_custom_integration(0);
        assert_eq!(ex.get_custom_integrations().row_count(), 1);

        let mut out = Integrations::default();
        take_custom_integrations(&app, &mut out);
        assert_eq!(
            out.custom_integrations,
            vec![CustomIntegration {
                name: "RTSS".into(),
                location: r"C:\rtss.exe".into(),
                launch_args: "--tray".into(),
                auto_close: true,
            }]
        );
        fs::remove_file(&sp).ok();
    }
}
