//! Native Discord Rich Presence over `\\.\pipe\discord-ipc-0`..`9`.
//! All pipe updates are serialized behind a `Mutex` so rapid teleport `Leave`+`Join`
//! transitions never interleave out of order.
use crate::links;
use crate::log;
use crate::win::pipe::{
    DiscordIpcPipe, OP_CLOSE, OP_FRAME, OP_HANDSHAKE, OP_PING, OP_PONG,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

/// Discord Application ID used for IPC Rich Presence handshakes.
/// Override at build time with `MUTTSTRAP_DISCORD_CLIENT_ID=<app_id>` to ship your own Discord app.
pub const DISCORD_CLIENT_ID: &str = match option_env!("MUTTSTRAP_DISCORD_CLIENT_ID") {
    Some(id) if !id.is_empty() => id,
    _ => "1576268075815407706", // Muttstrap's own Discord application
};
/// Hover text for the `roblox` art asset, which holds Muttstrap's emblem in the Discord app.
const APP_ICON_TEXT: &str = "Muttstrap";
/// Optional HTTPS redirector base for "Join server" RPC buttons (e.g. `https://example.com/join`).
/// When unset, uses Roblox's official HTTPS universal launch URL (`https://www.roblox.com/games/start?...`),
/// because Discord IPC strictly rejects non-`http(s)` schemes such as raw `roblox://` in `buttons[].url`.
const RPC_JOIN_BASE_URL: &str = match option_env!("MUTTSTRAP_RPC_JOIN_BASE") {
    Some(url) if !url.is_empty() => url,
    _ => "https://www.roblox.com/games/start",
};
pub const BRAILLE_PAD: &str = "\u{2800}\u{2800}\u{2800}";
const LOG_CAT: &str = "DiscordRPC";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ServerKind {
    #[default]
    Public,
    Private,
    Reserved,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcButton {
    pub label: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct PresencePayload {
    pub details: Option<String>,
    pub state: Option<String>,
    pub start_timestamp: Option<u64>,
    pub end_timestamp: Option<u64>,
    pub large_image: Option<String>,
    pub large_text: Option<String>,
    pub small_image: Option<String>,
    pub small_text: Option<String>,
    pub buttons: Vec<RpcButton>,
}

/// Pads strings shorter than 2 Unicode scalar values with 3 Braille blanks so Discord accepts them.
pub fn pad_discord_text(text: &str) -> String {
    if text.chars().count() < 2 {
        format!("{text}{BRAILLE_PAD}")
    } else {
        text.to_owned()
    }
}

#[derive(Clone, Debug, Default)]
pub struct PresenceBuildInput {
    pub place_id: i64,
    pub job_id: String,
    pub access_code: String,
    pub server_kind: ServerKind,
    pub rpc_launch_data: String,
    pub universe_name: String,
    pub creator_name: String,
    pub creator_verified: bool,
    pub universe_icon_url: Option<String>,
    pub start_unix_secs: u64,
    pub allow_activity_joining: bool,
    pub show_account: bool,
    pub account_name: Option<String>,
    pub account_display: Option<String>,
    pub account_avatar_url: Option<String>,
    pub stream_mode: bool,
}

/// Builds the raw `roblox://` invite deeplink (used locally for Rejoin / clipboard sharing).
#[allow(dead_code)]
pub fn build_invite_deeplink(
    place_id: i64,
    job_id: &str,
    server_kind: ServerKind,
    access_code: &str,
    launch_data: &str,
) -> String {
    let mut url = format!("roblox://experiences/start?placeId={place_id}");
    if server_kind == ServerKind::Private && !access_code.is_empty() {
        url.push_str("&accessCode=");
        url.push_str(&links::encode(access_code));
    } else if !job_id.is_empty() {
        url.push_str("&gameInstanceId=");
        url.push_str(&links::encode(job_id));
    }
    if !launch_data.is_empty() {
        url.push_str("&launchData=");
        url.push_str(&links::encode(launch_data));
    }
    url
}

/// Builds an HTTPS join URL accepted by Discord Rich Presence `buttons[].url`.
/// Discord rejects non-`http(s)` schemes (`roblox://`) and drops the activity if one is sent.
pub fn build_https_join_url(
    place_id: i64,
    job_id: &str,
    server_kind: ServerKind,
    access_code: &str,
    launch_data: &str,
) -> String {
    let base = RPC_JOIN_BASE_URL.trim_end_matches(['?', '&']);
    let mut url = format!("{base}?placeId={place_id}");
    if server_kind == ServerKind::Private && !access_code.is_empty() {
        url.push_str("&accessCode=");
        url.push_str(&links::encode(access_code));
    } else if !job_id.is_empty() {
        url.push_str("&gameInstanceId=");
        url.push_str(&links::encode(job_id));
    }
    if !launch_data.is_empty() {
        url.push_str("&launchData=");
        url.push_str(&links::encode(launch_data));
    }
    url
}

/// Builds the RPC buttons for a game session. Every emitted button URL is guaranteed `https://`.
pub fn build_buttons(input: &PresenceBuildInput) -> Vec<RpcButton> {
    if input.stream_mode {
        return Vec::new();
    }
    let mut buttons = Vec::new();
    let can_join = input.allow_activity_joining
        && (input.server_kind == ServerKind::Public
            || (input.server_kind == ServerKind::Reserved && !input.rpc_launch_data.is_empty()))
        && input.place_id > 0
        && !input.job_id.is_empty();
    if can_join {
        let join_url = build_https_join_url(
            input.place_id,
            &input.job_id,
            input.server_kind,
            &input.access_code,
            &input.rpc_launch_data,
        );
        if join_url.starts_with("https://") {
            buttons.push(RpcButton {
                label: "Join server".into(),
                url: join_url,
            });
        }
    }
    if input.place_id > 0 {
        buttons.push(RpcButton {
            label: "See game page".into(),
            url: format!("https://www.roblox.com/games/{}", input.place_id),
        });
    }
    buttons
}

/// Constructs a complete Discord Rich Presence payload for a Roblox game session.
pub fn build_game_presence(input: &PresenceBuildInput) -> PresencePayload {
    if input.stream_mode {
        return PresencePayload {
            details: Some("Playing Roblox".into()),
            state: Some("In an experience".into()),
            start_timestamp: Some(input.start_unix_secs),
            end_timestamp: None,
            large_image: Some("roblox".into()),
            large_text: Some(APP_ICON_TEXT.into()),
            small_image: Some("roblox".into()),
            small_text: Some(APP_ICON_TEXT.into()),
            buttons: Vec::new(),
        };
    }

    let universe_title = if input.universe_name.is_empty() {
        "Roblox Game".to_owned()
    } else {
        input.universe_name.clone()
    };
    let details = pad_discord_text(&universe_title);

    let state = match input.server_kind {
        ServerKind::Private => "In a private server".to_owned(),
        ServerKind::Reserved => "In a reserved server".to_owned(),
        ServerKind::Public => {
            if input.creator_name.is_empty() {
                "Roblox".to_owned()
            } else {
                let badge = if input.creator_verified { " \u{2611}\u{fe0f}" } else { "" };
                pad_discord_text(&format!("by {}{badge}", input.creator_name))
            }
        }
    };

    let (small_image, small_text) = if input.show_account {
        if let (Some(display), Some(name)) = (&input.account_display, &input.account_name) {
            (
                input.account_avatar_url.clone().unwrap_or_else(|| "roblox".into()),
                format!("Playing on {display} (@{name})"),
            )
        } else {
            ("roblox".into(), APP_ICON_TEXT.into())
        }
    } else {
        ("roblox".into(), APP_ICON_TEXT.into())
    };

    PresencePayload {
        details: Some(details),
        state: Some(state),
        start_timestamp: Some(input.start_unix_secs),
        end_timestamp: None,
        large_image: Some(input.universe_icon_url.clone().unwrap_or_else(|| "roblox".into())),
        large_text: Some(universe_title),
        small_image: Some(small_image),
        small_text: Some(small_text),
        buttons: build_buttons(input),
    }
}

pub fn handshake_payload() -> Value {
    json!({
        "v": 1,
        "client_id": DISCORD_CLIENT_ID,
    })
}

pub fn set_activity_payload(pid: u32, activity: Option<&PresencePayload>, nonce: &str) -> Value {
    let act_val = match activity {
        None => Value::Null,
        Some(p) => {
            let mut obj = serde_json::Map::new();
            if let Some(d) = p.details.as_deref().filter(|s| !s.is_empty()) {
                obj.insert("details".into(), Value::String(pad_discord_text(d)));
            }
            if let Some(s) = p.state.as_deref().filter(|s| !s.is_empty()) {
                obj.insert("state".into(), Value::String(pad_discord_text(s)));
            }
            if p.start_timestamp.is_some() || p.end_timestamp.is_some() {
                let mut ts = serde_json::Map::new();
                if let Some(st) = p.start_timestamp {
                    ts.insert("start".into(), json!(st));
                }
                if let Some(en) = p.end_timestamp {
                    ts.insert("end".into(), json!(en));
                }
                obj.insert("timestamps".into(), Value::Object(ts));
            }
            let mut assets = serde_json::Map::new();
            if let Some(li) = p.large_image.as_deref().filter(|s| !s.is_empty()) {
                assets.insert("large_image".into(), Value::String(li.to_owned()));
            }
            if let Some(lt) = p.large_text.as_deref().filter(|s| !s.is_empty()) {
                assets.insert("large_text".into(), Value::String(lt.to_owned()));
            }
            if let Some(si) = p.small_image.as_deref().filter(|s| !s.is_empty()) {
                assets.insert("small_image".into(), Value::String(si.to_owned()));
            }
            if let Some(st) = p.small_text.as_deref().filter(|s| !s.is_empty()) {
                assets.insert("small_text".into(), Value::String(st.to_owned()));
            }
            if !assets.is_empty() {
                obj.insert("assets".into(), Value::Object(assets));
            }
            if !p.buttons.is_empty() {
                let btns: Vec<Value> = p
                    .buttons
                    .iter()
                    .take(2)
                    .map(|b| json!({ "label": b.label, "url": b.url }))
                    .collect();
                obj.insert("buttons".into(), Value::Array(btns));
            }
            Value::Object(obj)
        }
    };

    json!({
        "cmd": "SET_ACTIVITY",
        "args": {
            "pid": pid,
            "activity": act_val,
        },
        "nonce": nonce,
    })
}

#[derive(Default)]
struct RpcConn {
    pipe: Option<DiscordIpcPipe>,
    handshaken: bool,
    nonce: u64,
}

impl RpcConn {
    fn next_nonce(&mut self) -> String {
        self.nonce += 1;
        format!("muttstrap-{}", self.nonce)
    }

    fn reset(&mut self) {
        self.pipe = None;
        self.handshaken = false;
    }

    fn drain_incoming(pipe: &mut DiscordIpcPipe, wait_first: bool) -> io::Result<()> {
        let attempts = if wait_first { 10 } else { 1 };
        for i in 0..attempts {
            let avail = pipe.bytes_available()?;
            if avail > 0 {
                let (op, body) = pipe.read_frame()?;
                if op == OP_PING {
                    pipe.write_frame(OP_PONG, &body)?;
                } else if op == OP_CLOSE {
                    return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "Discord closed IPC"));
                }
            } else if wait_first && i + 1 < attempts {
                thread::sleep(Duration::from_millis(25));
            } else {
                break;
            }
        }
        Ok(())
    }

    fn ensure_connected(&mut self) -> bool {
        if self.pipe.is_some() && self.handshaken {
            return true;
        }
        if self.pipe.is_none() {
            let Some(p) = DiscordIpcPipe::connect_first() else {
                // once per run: a silent miss here cost a long debug (Vesktop without arRPC has no pipe)
                static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    log::line(
                        LOG_CAT,
                        "Discord not found (no discord-ipc pipe). Open the Discord desktop app, or enable Rich Presence (arRPC) in Vesktop/Legcord.",
                    );
                }
                return false;
            };
            log::line(LOG_CAT, &format!("Connected to Discord IPC slot {}", p.slot));
            self.pipe = Some(p);
        }
        let Some(p) = self.pipe.as_mut() else {
            return false;
        };
        let hs = serde_json::to_vec(&handshake_payload()).unwrap_or_default();
        if p.write_frame(OP_HANDSHAKE, &hs).is_err() || Self::drain_incoming(p, true).is_err() {
            self.reset();
            return false;
        }
        self.handshaken = true;
        true
    }

    fn send_activity(&mut self, pid: u32, activity: Option<&PresencePayload>) -> bool {
        if !self.ensure_connected() {
            return false;
        }
        let nonce = self.next_nonce();
        let body = serde_json::to_vec(&set_activity_payload(pid, activity, &nonce)).unwrap_or_default();
        let res = {
            let Some(p) = self.pipe.as_mut() else {
                return false;
            };
            p.write_frame(OP_FRAME, &body)
                .and_then(|()| Self::drain_incoming(p, false))
        };
        if res.is_err() {
            // One reconnect retry in case Discord restarted between updates.
            self.reset();
            if !self.ensure_connected() {
                return false;
            }
            let retry_nonce = self.next_nonce();
            let retry_body = serde_json::to_vec(&set_activity_payload(pid, activity, &retry_nonce)).unwrap_or_default();
            let retry = {
                let Some(p) = self.pipe.as_mut() else {
                    return false;
                };
                p.write_frame(OP_FRAME, &retry_body)
                    .and_then(|()| Self::drain_incoming(p, false))
            };
            if retry.is_err() {
                self.reset();
                return false;
            }
        }
        true
    }

    fn shutdown(&mut self) {
        if let Some(mut p) = self.pipe.take() {
            let nonce = self.next_nonce();
            let clear = serde_json::to_vec(&set_activity_payload(std::process::id(), None, &nonce))
                .unwrap_or_default();
            let _ = p.write_frame(OP_FRAME, &clear);
            p.close();
        }
        self.handshaken = false;
    }
}

fn conn() -> &'static Mutex<RpcConn> {
    static CONN: OnceLock<Mutex<RpcConn>> = OnceLock::new();
    CONN.get_or_init(|| Mutex::new(RpcConn::default()))
}

/// Global serialization lock for higher-level presence updates (e.g., ActivityWatcher teleport transitions).
pub fn presence_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Sets or updates Discord Rich Presence atomically.
pub fn set_presence(activity: &PresencePayload) -> bool {
    let mut guard = conn().lock().unwrap();
    guard.send_activity(std::process::id(), Some(activity))
}

/// Clears the current Discord Rich Presence if connected.
pub fn clear_presence() {
    let mut guard = conn().lock().unwrap();
    if guard.pipe.is_some() {
        let _ = guard.send_activity(std::process::id(), None);
    }
}

/// Clears presence and closes the Discord IPC pipe cleanly.
pub fn shutdown() {
    let mut guard = conn().lock().unwrap();
    guard.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::pipe;
    use std::io::Cursor;

    #[test]
    fn pads_short_universe_names_with_braille_blanks() {
        assert_eq!(pad_discord_text(""), "\u{2800}\u{2800}\u{2800}");
        assert_eq!(pad_discord_text("A"), "A\u{2800}\u{2800}\u{2800}");
        assert_eq!(pad_discord_text("AB"), "AB");
        assert_eq!(pad_discord_text("Blox Fruits"), "Blox Fruits");
    }

    #[test]
    fn builds_buttons_and_stream_mode_masking() {
        let mut input = PresenceBuildInput {
            place_id: 2753915549,
            job_id: "job-123".into(),
            server_kind: ServerKind::Public,
            universe_name: "X".into(),
            creator_name: "Gamer".into(),
            creator_verified: true,
            universe_icon_url: Some("https://tr.rbxcdn.com/icon.png".into()),
            start_unix_secs: 1_700_000_000,
            allow_activity_joining: true,
            show_account: true,
            account_name: Some("alice".into()),
            account_display: Some("Alice".into()),
            account_avatar_url: Some("https://tr.rbxcdn.com/avatar.png".into()),
            stream_mode: false,
            ..Default::default()
        };

        let p = build_game_presence(&input);
        assert_eq!(p.details.as_deref(), Some("X\u{2800}\u{2800}\u{2800}"));
        assert_eq!(p.small_image.as_deref(), Some("https://tr.rbxcdn.com/avatar.png"));
        assert_eq!(p.small_text.as_deref(), Some("Playing on Alice (@alice)"));
        assert_eq!(p.buttons.len(), 2);
        assert_eq!(p.buttons[0].label, "Join server");
        assert!(p.buttons[0].url.starts_with("https://"), "Discord rejects non-HTTPS button URLs");
        assert!(!p.buttons[0].url.starts_with("roblox://"));
        assert_eq!(p.buttons[1].label, "See game page");
        assert!(p.buttons[1].url.starts_with("https://"));

        // Private server must not expose "Join server" button.
        input.server_kind = ServerKind::Private;
        let priv_p = build_game_presence(&input);
        assert_eq!(priv_p.buttons.len(), 1);
        assert_eq!(priv_p.buttons[0].label, "See game page");

        // Reserved server exposes "Join server" only when launchData is present.
        input.server_kind = ServerKind::Reserved;
        assert_eq!(build_buttons(&input).len(), 1);
        input.rpc_launch_data = "party=42".into();
        let res_btns = build_buttons(&input);
        assert_eq!(res_btns.len(), 2);
        assert!(res_btns[0].url.contains("launchData=party%3D42"));

        // StreamMode suppresses account avatar/name and masks place/buttons.
        input.server_kind = ServerKind::Public;
        input.stream_mode = true;
        let masked = build_game_presence(&input);
        assert_eq!(masked.details.as_deref(), Some("Playing Roblox"));
        assert_eq!(masked.small_image.as_deref(), Some("roblox"));
        assert_eq!(masked.small_text.as_deref(), Some(APP_ICON_TEXT));
        assert!(masked.buttons.is_empty());
    }

    #[test]
    fn discord_ipc_frame_json_roundtrip() {
        let input = PresenceBuildInput {
            place_id: 12345,
            job_id: "job-abc".into(),
            universe_name: "Test Game".into(),
            creator_name: "Dev".into(),
            start_unix_secs: 1_700_000_123,
            allow_activity_joining: true,
            ..Default::default()
        };
        let presence = build_game_presence(&input);
        let hs_bytes = serde_json::to_vec(&handshake_payload()).unwrap();
        let act_bytes = serde_json::to_vec(&set_activity_payload(999, Some(&presence), "n1")).unwrap();
        let clear_bytes = serde_json::to_vec(&set_activity_payload(999, None, "n2")).unwrap();

        let mut buf = Vec::new();
        pipe::write_frame(&mut buf, OP_HANDSHAKE, &hs_bytes).unwrap();
        pipe::write_frame(&mut buf, OP_FRAME, &act_bytes).unwrap();
        pipe::write_frame(&mut buf, OP_FRAME, &clear_bytes).unwrap();

        let mut cur = Cursor::new(buf);
        let (op0, p0) = pipe::read_frame(&mut cur).unwrap();
        assert_eq!(op0, OP_HANDSHAKE);
        let v0: Value = serde_json::from_slice(&p0).unwrap();
        assert_eq!(v0["v"], 1);
        assert_eq!(v0["client_id"], DISCORD_CLIENT_ID);

        let (op1, p1) = pipe::read_frame(&mut cur).unwrap();
        assert_eq!(op1, OP_FRAME);
        let v1: Value = serde_json::from_slice(&p1).unwrap();
        assert_eq!(v1["cmd"], "SET_ACTIVITY");
        assert_eq!(v1["args"]["pid"], 999);
        assert_eq!(v1["args"]["activity"]["details"], "Test Game");
        assert_eq!(v1["args"]["activity"]["buttons"][0]["label"], "Join server");

        let (op2, p2) = pipe::read_frame(&mut cur).unwrap();
        assert_eq!(op2, OP_FRAME);
        let v2: Value = serde_json::from_slice(&p2).unwrap();
        assert!(v2["args"]["activity"].is_null());
    }
}
