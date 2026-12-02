//! Roblox Studio Rich Presence bridge (`127.0.0.1:28929` + `%LOCALAPPDATA%\Roblox\Plugins\MuttstrapStudioPresence.luau`).
use crate::discord_rpc::{self, PresencePayload};
use crate::integrations::Integrations;
use crate::log;
use crate::settings::{self, Settings};
use crate::stream_mode;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const STUDIO_BIND_ADDR: &str = "127.0.0.1:28929";
pub const PLUGIN_FILENAME: &str = "MuttstrapStudioPresence.luau";
pub const MAX_BODY_BYTES: usize = 8 * 1024;
const MAX_HEADER_BYTES: usize = 4 * 1024;
pub const READ_TIMEOUT: Duration = Duration::from_secs(2);
const IDLE_CLEAR_AFTER: Duration = Duration::from_secs(25);
const LOG_CAT: &str = "StudioRPC";

const PLUGIN_LUAU: &str = r#"-- Muttstrap Studio Rich Presence Bridge Plugin
local HttpService = game:GetService("HttpService")
local RunService = game:GetService("RunService")
local StudioService = game:GetService("StudioService")
local ScriptEditorService = game:GetService("ScriptEditorService")

if not RunService:IsEdit() then
    return
end

local ENDPOINT = "http://127.0.0.1:28929/studio/"

local function countLines(src)
    if type(src) ~= "string" or src == "" then
        return 0
    end
    local _, count = string.gsub(src, "\n", "\n")
    return count + 1
end

local function readScriptLines(scriptObj)
    local ok, src = pcall(function()
        return ScriptEditorService:GetEditorSource(scriptObj)
    end)
    if ok and type(src) == "string" then
        return countLines(src)
    end
    local okProp, propSrc = pcall(function()
        return scriptObj.Source
    end)
    if okProp and type(propSrc) == "string" then
        return countLines(propSrc)
    end
    return 0
end

local function sendPresence()
    local active = StudioService.ActiveScript
    local payload = {
        placeName = game.Name,
        scriptName = active and active.Name or "",
        scriptType = active and active.ClassName or "",
        lineCount = active and readScriptLines(active) or 0,
    }
    pcall(function()
        HttpService:PostAsync(ENDPOINT, HttpService:JSONEncode(payload), Enum.HttpContentType.ApplicationJson)
    end)
end

StudioService:GetPropertyChangedSignal("ActiveScript"):Connect(sendPresence)

task.spawn(function()
    while true do
        sendPresence()
        task.wait(3)
    end
end)
"#;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct StudioPresencePayload {
    pub place_name: Option<String>,
    pub script_name: Option<String>,
    pub script_type: Option<String>,
    pub line_count: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HttpParseResult {
    Ok(StudioPresencePayload),
    BadRequest(&'static str),
    NotFound,
    MethodNotAllowed,
    PayloadTooLarge,
}

pub fn plugins_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join("Roblox").join("Plugins"))
}

pub fn is_plugin_installed_in(dir: &Path) -> bool {
    dir.join(PLUGIN_FILENAME).is_file()
}

pub fn is_plugin_installed() -> bool {
    plugins_dir().is_some_and(|d| is_plugin_installed_in(&d))
}

/// Writes `MuttstrapStudioPresence.luau` into `dir` if missing or outdated.
pub fn install_plugin_in(dir: &Path) -> io::Result<PathBuf> {
    let path = dir.join(PLUGIN_FILENAME);
    let desired = PLUGIN_LUAU.as_bytes();
    if fs::read(&path).is_ok_and(|cur| cur == desired) {
        return Ok(path);
    }
    settings::write_atomic(&path, desired)?;
    Ok(path)
}

/// Removes `MuttstrapStudioPresence.luau` from `dir` if present.
pub fn remove_plugin_in(dir: &Path) -> io::Result<()> {
    match fs::remove_file(dir.join(PLUGIN_FILENAME)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Installs or removes `MuttstrapStudioPresence.luau` in `dir` according to `enabled`.
pub fn sync_plugin_in(dir: &Path, enabled: bool) -> io::Result<bool> {
    if enabled {
        install_plugin_in(dir)?;
        Ok(true)
    } else {
        remove_plugin_in(dir)?;
        Ok(false)
    }
}

/// Installs the Studio plugin into `%LOCALAPPDATA%\Roblox\Plugins` (used by the UI button).
pub fn install_plugin_default() -> Result<PathBuf, String> {
    let dir = plugins_dir().ok_or_else(|| "LOCALAPPDATA is not set".to_owned())?;
    let p = install_plugin_in(&dir).map_err(|e| format!("Could not install Studio plugin: {e}"))?;
    log::line(LOG_CAT, "Installed MuttstrapStudioPresence.luau");
    Ok(p)
}

/// Parses an HTTP/1.x request from `reader`, accepting only `POST /studio/` (or `/studio`)
/// with a JSON body of at most [`MAX_BODY_BYTES`] (8 KiB).
pub fn parse_http_request<R: Read>(reader: R) -> HttpParseResult {
    let mut buf = BufReader::new(reader);
    let mut request_line = String::new();
    let mut header_bytes = 0usize;

    match buf.read_line(&mut request_line) {
        Ok(0) | Err(_) => return HttpParseResult::BadRequest("Empty or unreadable request"),
        Ok(n) => header_bytes += n,
    }
    if header_bytes > MAX_HEADER_BYTES {
        return HttpParseResult::PayloadTooLarge;
    }

    let mut parts = request_line.trim_end_matches(['\r', '\n']).split_whitespace();
    let Some(method) = parts.next() else {
        return HttpParseResult::BadRequest("Missing HTTP method");
    };
    let Some(target) = parts.next() else {
        return HttpParseResult::BadRequest("Missing HTTP target");
    };
    let Some(version) = parts.next() else {
        return HttpParseResult::BadRequest("Missing HTTP version");
    };
    if !version.starts_with("HTTP/1.") {
        return HttpParseResult::BadRequest("Unsupported HTTP version");
    }

    let path = target.split('?').next().unwrap_or(target);
    if path != "/studio/" && path != "/studio" {
        return HttpParseResult::NotFound;
    }
    if method != "POST" {
        return HttpParseResult::MethodNotAllowed;
    }

    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        match buf.read_line(&mut line) {
            Ok(0) => break,
            Ok(n) => {
                header_bytes += n;
                if header_bytes > MAX_HEADER_BYTES {
                    return HttpParseResult::PayloadTooLarge;
                }
            }
            Err(_) => return HttpParseResult::BadRequest("Failed reading headers"),
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                match val.trim().parse::<usize>() {
                    Ok(len) => content_length = Some(len),
                    Err(_) => return HttpParseResult::BadRequest("Invalid Content-Length"),
                }
            }
        }
    }

    let Some(len) = content_length else {
        return HttpParseResult::BadRequest("Missing Content-Length");
    };
    if len > MAX_BODY_BYTES {
        return HttpParseResult::PayloadTooLarge;
    }

    let mut body = Vec::with_capacity(len);
    if buf.take(len as u64).read_to_end(&mut body).is_err() || body.len() != len {
        return HttpParseResult::BadRequest("Truncated request body");
    }

    match serde_json::from_slice::<StudioPresencePayload>(&body) {
        Ok(payload) => HttpParseResult::Ok(payload),
        Err(_) => HttpParseResult::BadRequest("Invalid JSON payload"),
    }
}

/// Converts a Studio heartbeat payload into a Discord Rich Presence update.
pub fn build_studio_presence(
    payload: &StudioPresencePayload,
    show_script_details: bool,
    stream_mode_active: bool,
    session_start_secs: u64,
) -> PresencePayload {
    if stream_mode_active {
        return PresencePayload {
            details: Some("Using Roblox Studio".into()),
            state: Some("Working on a project".into()),
            start_timestamp: Some(session_start_secs),
            end_timestamp: None,
            large_image: Some("roblox".into()),
            large_text: Some("Roblox Studio".into()),
            small_image: Some("roblox".into()),
            small_text: Some("Roblox".into()),
            buttons: Vec::new(),
        };
    }

    let place = payload
        .place_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Untitled Place");

    let script_name = payload
        .script_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let script_type = payload
        .script_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (details, state) = if show_script_details {
        if let Some(sname) = script_name {
            let det = match script_type {
                Some(stype) => format!("Editing {sname} ({stype})"),
                None => format!("Editing {sname}"),
            };
            let st = match payload.line_count {
                Some(lines) => format!("{place} ({lines} lines)"),
                None => place.to_owned(),
            };
            (det, st)
        } else {
            ("Editing in Roblox Studio".to_owned(), place.to_owned())
        }
    } else {
        ("Editing in Roblox Studio".to_owned(), place.to_owned())
    };

    PresencePayload {
        details: Some(discord_rpc::pad_discord_text(&details)),
        state: Some(discord_rpc::pad_discord_text(&state)),
        start_timestamp: Some(session_start_secs),
        end_timestamp: None,
        large_image: Some("roblox".into()),
        large_text: Some("Roblox Studio".into()),
        small_image: Some("roblox".into()),
        small_text: Some("Roblox Studio".into()),
        buttons: Vec::new(),
    }
}

#[derive(Default)]
struct StudioSession {
    current_place: String,
    started_unix_secs: u64,
    last_heartbeat: Option<Instant>,
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn write_http_response(stream: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

/// Processes a single incoming loopback connection on `127.0.0.1:28929`.
fn handle_connection(
    mut stream: TcpStream,
    session: &Mutex<StudioSession>,
    show_script_details: bool,
    stream_mode_active: bool,
) -> Option<PresencePayload> {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(READ_TIMEOUT));

    let parsed = parse_http_request(&stream);
    match parsed {
        HttpParseResult::Ok(payload) => {
            write_http_response(&mut stream, "200 OK", r#"{"ok":true}"#);
            let place_key = payload
                .place_name
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            let started = {
                let mut g = session.lock().unwrap();
                if g.last_heartbeat.is_none() || g.current_place != place_key {
                    g.current_place = place_key;
                    g.started_unix_secs = unix_now_secs();
                }
                g.last_heartbeat = Some(Instant::now());
                g.started_unix_secs
            };
            Some(build_studio_presence(
                &payload,
                show_script_details,
                stream_mode_active,
                started,
            ))
        }
        HttpParseResult::BadRequest(msg) => {
            write_http_response(&mut stream, "400 Bad Request", &format!(r#"{{"error":"{msg}"}}"#));
            None
        }
        HttpParseResult::NotFound => {
            write_http_response(&mut stream, "404 Not Found", r#"{"error":"not found"}"#);
            None
        }
        HttpParseResult::MethodNotAllowed => {
            write_http_response(&mut stream, "405 Method Not Allowed", r#"{"error":"method not allowed"}"#);
            None
        }
        HttpParseResult::PayloadTooLarge => {
            write_http_response(&mut stream, "413 Payload Too Large", r#"{"error":"payload too large"}"#);
            None
        }
    }
}

struct ListenerHandle {
    stop: Arc<AtomicBool>,
    show_script_details: Arc<AtomicBool>,
    stream_mode: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

fn state() -> &'static Mutex<Option<ListenerHandle>> {
    static STATE: OnceLock<Mutex<Option<ListenerHandle>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(None))
}

/// Syncs `MuttstrapStudioPresence.luau` on disk and starts/stops the `127.0.0.1:28929` HTTP bridge.
pub fn apply(cfg: &Integrations, store: &Settings) {
    if let Some(dir) = plugins_dir() {
        if let Err(e) = sync_plugin_in(&dir, cfg.enable_studio_discord_presence) {
            log::line(LOG_CAT, &format!("Studio plugin sync failed: {e}"));
        }
    }
    let stream = stream_mode::is_active(store);
    if cfg.enable_studio_discord_presence {
        ensure_running(cfg.studio_show_script_details, stream);
    } else {
        stop();
    }
}

fn ensure_running(show_script_details: bool, stream_mode_active: bool) {
    let mut guard = state().lock().unwrap();
    if let Some(handle) = guard.as_ref() {
        handle.show_script_details.store(show_script_details, Ordering::Relaxed);
        handle.stream_mode.store(stream_mode_active, Ordering::Relaxed);
        return;
    }

    let listener = match TcpListener::bind(STUDIO_BIND_ADDR) {
        Ok(l) => l,
        Err(e) => {
            log::line(LOG_CAT, &format!("Could not bind {STUDIO_BIND_ADDR}: {e}"));
            return;
        }
    };
    if let Err(e) = listener.set_nonblocking(true) {
        log::line(LOG_CAT, &format!("Studio RPC nonblocking setup failed: {e}"));
        return;
    }

    let stop = Arc::new(AtomicBool::new(false));
    let details_flag = Arc::new(AtomicBool::new(show_script_details));
    let stream_flag = Arc::new(AtomicBool::new(stream_mode_active));

    let stop_c = stop.clone();
    let details_c = details_flag.clone();
    let stream_c = stream_flag.clone();
    let thread = thread::spawn(move || {
        log::line(LOG_CAT, &format!("Studio RPC listening on http://{STUDIO_BIND_ADDR}/studio/"));
        let session = Mutex::new(StudioSession::default());
        while !stop_c.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let show = details_c.load(Ordering::Relaxed);
                    let mask = stream_c.load(Ordering::Relaxed);
                    if let Some(presence) = handle_connection(stream, &session, show, mask) {
                        let _lock = discord_rpc::presence_mutex().lock().unwrap();
                        discord_rpc::set_presence(&presence);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let expired = {
                        let mut g = session.lock().unwrap();
                        if g.last_heartbeat.is_some_and(|t| t.elapsed() >= IDLE_CLEAR_AFTER) {
                            g.last_heartbeat = None;
                            g.current_place.clear();
                            true
                        } else {
                            false
                        }
                    };
                    if expired {
                        let _lock = discord_rpc::presence_mutex().lock().unwrap();
                        discord_rpc::clear_presence();
                    }
                    thread::sleep(Duration::from_millis(200));
                }
                Err(e) => {
                    log::line(LOG_CAT, &format!("Studio RPC accept error: {e}"));
                    thread::sleep(Duration::from_millis(500));
                }
            }
        }
    });

    *guard = Some(ListenerHandle {
        stop,
        show_script_details: details_flag,
        stream_mode: stream_flag,
        thread: Some(thread),
    });
}

/// Stops the `127.0.0.1:28929` Studio RPC listener if running.
pub fn stop() {
    let handle = state().lock().unwrap().take();
    if let Some(mut h) = handle {
        h.stop.store(true, Ordering::Relaxed);
        if let Some(t) = h.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parses_valid_studio_post_and_rejects_bad_requests() {
        let json = r#"{"placeName":"Obby","scriptName":"Main","scriptType":"Script","lineCount":42}"#;
        let req = format!(
            "POST /studio/ HTTP/1.1\r\nHost: 127.0.0.1:28929\r\nContent-Length: {}\r\n\r\n{}",
            json.len(),
            json
        );
        assert_eq!(
            parse_http_request(Cursor::new(req)),
            HttpParseResult::Ok(StudioPresencePayload {
                place_name: Some("Obby".into()),
                script_name: Some("Main".into()),
                script_type: Some("Script".into()),
                line_count: Some(42),
            })
        );

        let wrong_method = "GET /studio/ HTTP/1.1\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(parse_http_request(Cursor::new(wrong_method)), HttpParseResult::MethodNotAllowed);

        let wrong_path = "POST /other HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}";
        assert_eq!(parse_http_request(Cursor::new(wrong_path)), HttpParseResult::NotFound);

        let too_big = format!(
            "POST /studio/ HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        assert_eq!(parse_http_request(Cursor::new(too_big)), HttpParseResult::PayloadTooLarge);

        let bad_json = "POST /studio/ HTTP/1.1\r\nContent-Length: 3\r\n\r\n{no";
        assert!(matches!(
            parse_http_request(Cursor::new(bad_json)),
            HttpParseResult::BadRequest(_)
        ));
    }

    #[test]
    fn loopback_listener_handles_studio_http_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let session = Mutex::new(StudioSession::default());
            handle_connection(stream, &session, true, false)
        });

        let mut client = TcpStream::connect(addr).unwrap();
        let body = r#"{"placeName":"Arena","scriptName":"Combat","scriptType":"ModuleScript","lineCount":180}"#;
        let raw = format!(
            "POST /studio/ HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        client.write_all(raw.as_bytes()).unwrap();
        let mut resp = String::new();
        client.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
        assert!(resp.contains(r#"{"ok":true}"#), "{resp}");

        let presence = server.join().unwrap().expect("presence built");
        assert_eq!(presence.details.as_deref(), Some("Editing Combat (ModuleScript)"));
        assert_eq!(presence.state.as_deref(), Some("Arena (180 lines)"));
    }

    #[test]
    fn studio_presence_respects_script_details_and_stream_mode() {
        let payload = StudioPresencePayload {
            place_name: Some("SecretProject".into()),
            script_name: Some("AntiCheat".into()),
            script_type: Some("Script".into()),
            line_count: Some(99),
        };
        let hidden_script = build_studio_presence(&payload, false, false, 100);
        assert_eq!(hidden_script.details.as_deref(), Some("Editing in Roblox Studio"));
        assert_eq!(hidden_script.state.as_deref(), Some("SecretProject"));

        let masked = build_studio_presence(&payload, true, true, 100);
        assert_eq!(masked.details.as_deref(), Some("Using Roblox Studio"));
        assert_eq!(masked.state.as_deref(), Some("Working on a project"));
    }

    #[test]
    fn sync_plugin_writes_and_removes_luau_file() {
        let dir = std::env::temp_dir().join(format!("muttstrap-studio-plug-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(sync_plugin_in(&dir, true).unwrap());
        let file = dir.join(PLUGIN_FILENAME);
        assert!(is_plugin_installed_in(&dir));
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("127.0.0.1:28929/studio/"));
        assert!(!sync_plugin_in(&dir, false).unwrap());
        assert!(!file.exists());
        fs::remove_dir_all(&dir).ok();
    }
}
