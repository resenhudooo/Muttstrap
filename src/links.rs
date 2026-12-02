//! Roblox links: spotting a `roblox://` / `roblox-player:` link in argv, turning it into Roblox's
//! argv, building Join Game URLs, the protocol handler registration, and the external web links.
//! Ported from Masterstrap (MIT, see THIRD_PARTY_NOTICES.md).
//! Everything except `register_handler`, `open_external` and `wire` is pure and unit-tested.
use crate::settings::{self, Settings};
use crate::{roblox, win, AppWindow};
use std::path::PathBuf;

/// Where each title-bar / About button goes.
/// Forks: override with `MUTTSTRAP_LINK_GITHUB` / `MUTTSTRAP_LINK_DISCORD` at compile time.
pub const EXTERNAL_LINKS: &[(&str, &str)] = &[
    ("github", match option_env!("MUTTSTRAP_LINK_GITHUB") { Some(v) => v, None => "https://github.com/4anti/Muttstrap" }),
    ("discord", match option_env!("MUTTSTRAP_LINK_DISCORD") { Some(v) => v, None => "https://discord.gg/CvYeehRCRE" }),
];

/// Footer error when Join Game gets something that is not a place id or roblox.com link.
pub const JOIN_INVALID: &str = "Please select or search for a game before playing.";

/// The two URL schemes Muttstrap registers as handler for.
pub const SCHEMES: [&str; 2] = ["roblox", "roblox-player"];
/// Shown by Windows as the protocol's name.
const HANDLER_DESCRIPTION: &str = "URL:Muttstrap Roblox Protocol Handler";

/// Startup flags that mean "launch Roblox now, no window".
const LAUNCH_FLAGS: [&str; 6] = [
    "--launch-and-inject",
    "/launch-and-inject",
    "--save-and-launch",
    "/save-and-launch",
    "--launch-and-apply-flags",
    "/launch-and-apply-flags",
];

/// Characters stripped from each argv entry before it is checked (browsers add quotes).
const ARG_TRIM: [char; 6] = [' ', '"', '\'', '\t', '\n', '\r'];

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len()).is_some_and(|h| h.eq_ignore_ascii_case(prefix))
}

/// True when argv asks for a headless launch (`--save-and-launch` and friends).
pub fn wants_headless_launch(args: &[String]) -> bool {
    args.iter().any(|a| LAUNCH_FLAGS.iter().any(|f| a.eq_ignore_ascii_case(f)))
}

/// A link Roblox (or a browser) handed us: `roblox://`, `roblox-player://`, or a website
/// `roblox-player:` link carrying `+launchmode:` / `+gameinfo:`.
fn is_roblox_link(t: &str) -> bool {
    if starts_with_ci(t, "roblox://") || starts_with_ci(t, "roblox-player://") {
        return true;
    }
    // contains() is case-sensitive, as in Masterstrap
    starts_with_ci(t, "roblox-player:") && (t.contains("+launchmode:") || t.contains("+gameinfo:"))
}

/// First argv entry that is a Roblox link, trimmed of quotes and whitespace.
/// Also accepts `--deeplink=<url>` in addition to `--deeplink <url>`.
pub fn find_link(args: &[String]) -> Option<String> {
    args.iter()
        .map(|a| {
            let t = a.trim_matches(&ARG_TRIM[..]);
            if starts_with_ci(t, "--deeplink=") {
                t["--deeplink=".len()..].trim_matches(&ARG_TRIM[..])
            } else {
                t
            }
        })
        .find(|t| is_roblox_link(t))
        .map(str::to_owned)
}

/// Roblox's argv for a link: `roblox://` goes behind `--deeplink`, anything else passes as-is.
/// The link always stays ONE argv entry, so quotes or spaces inside it cannot add arguments.
pub fn link_to_args(link: &str) -> Vec<String> {
    if starts_with_ci(link, "roblox://") {
        vec!["--deeplink".into(), link.into()]
    } else {
        vec![link.into()]
    }
}

/// RFC 3986 percent-encoding: keeps `A-Z a-z 0-9 - . _ ~`, encodes every other byte (space = %20).
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Undoes URL query encoding (`%XX` and `+` = space, like .NET's ParseQueryString).
fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        match (b[i], hex) {
            (b'%', Some(v)) => {
                out.push(v);
                i += 3;
                continue;
            }
            (b'+', _) => out.push(b' '),
            (c, _) => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `roblox://` URL that joins a place, optionally a private server (link code) and/or a server.
pub fn place_url(place_id: i64, link_code: Option<&str>, instance_id: Option<&str>) -> String {
    let mut url = format!("roblox://experiences/start?placeId={place_id}");
    if let Some(code) = link_code.filter(|c| !c.is_empty()) {
        url += &format!("&linkCode={}", encode(code));
    }
    if let Some(id) = instance_id.filter(|i| !i.is_empty()) {
        url += &format!("&gameInstanceId={}", encode(id));
    }
    url
}

/// `roblox://` URL for a roblox.com share link.
pub fn share_url(kind: &str, code: &str) -> String {
    format!("roblox://navigation/share_links?type={}&code={}", encode(kind), encode(code))
}

/// A `https://www.roblox.com/...` link split into its path and decoded query pairs.
struct WebLink {
    path: String,
    query: Vec<(String, String)>,
}

impl WebLink {
    /// First value of a query key (case-insensitive, like .NET's NameValueCollection), non-empty only.
    fn get(&self, key: &str) -> Option<&str> {
        self.query.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty())
    }

    /// Place id of a `/games/<id>/...` path.
    fn games_id(&self) -> Option<i64> {
        let mut seg = self.path.split('/').filter(|s| !s.is_empty());
        if !seg.next()?.eq_ignore_ascii_case("games") {
            return None;
        }
        seg.next()?.parse().ok().filter(|id| *id > 0)
    }
}

/// Splits a trimmed `https://www.roblox.com` link; any other scheme or host gives None.
fn split_web_link(input: &str) -> Option<WebLink> {
    let t = input.trim();
    if !starts_with_ci(t, "https://") {
        return None;
    }
    let rest = &t["https://".len()..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, rest) = rest.split_at(end);
    // user@host would otherwise let "https://www.roblox.com@evil.com" style tricks through
    let host = authority.strip_suffix(":443").unwrap_or(authority);
    if authority.contains('@') || !host.eq_ignore_ascii_case("www.roblox.com") {
        return None;
    }
    let rest = rest.split('#').next().unwrap_or_default();
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let query = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (decode(k), decode(v))
        })
        .collect();
    Some(WebLink { path: path.into(), query })
}

/// Converts a roblox.com share or private-server link into a `roblox://` URL.
/// Returns (url, is_private, place_id); place_id is 0 for share links.
/// A bare `/games/<id>` is rejected here (no server to join); Join Game handles that case itself.
pub fn parse_roblox_web_link(input: &str) -> Option<(String, bool, i64)> {
    let link = split_web_link(input)?;
    if link.path.trim_matches('/').eq_ignore_ascii_case("share") {
        return Some((share_url(link.get("type")?, link.get("code")?), false, 0));
    }
    let id = link.games_id()?;
    let code = link.get("privateServerLinkCode");
    let job = link.get("jobId").or_else(|| link.get("instanceId"));
    if code.is_none() && job.is_none() {
        return None;
    }
    Some((place_url(id, code, job), true, id))
}

/// The URL Home's "Join Game" launches, or None for input it cannot use.
/// `game` is a place id or a roblox.com link; `server` is an optional server instance id.
pub fn join_game_url(game: &str, server: &str) -> Option<String> {
    let game = game.trim();
    let server = Some(server.trim());
    if !game.is_empty() && game.bytes().all(|b| b.is_ascii_digit()) {
        let id = game.parse().ok().filter(|id: &i64| *id > 0)?;
        return Some(place_url(id, None, server));
    }
    if let Some((url, _, _)) = parse_roblox_web_link(game) {
        return Some(url); // the link already names its server
    }
    // shortcut: keyword search is resolved asynchronously by `roblox_api::resolve_game_query`
    split_web_link(game)?.games_id().map(|id| place_url(id, None, server))
}

/// Extracts `(link_type, code)` from a `https://www.roblox.com/share?code=...&type=...` URL.
pub fn parse_share_link(input: &str) -> Option<(String, String)> {
    let link = split_web_link(input)?;
    if !link.path.trim_matches('/').eq_ignore_ascii_case("share") {
        return None;
    }
    let code = link.get("code")?.to_owned();
    let kind = link.get("type").unwrap_or("Server").to_owned();
    Some((kind, code))
}

/// Parses a numeric place ID or `https://www.roblox.com/games/<id>...` link into
/// `(place_id, job_id, private_server_link_code)`.
pub fn parse_place_target(game: &str, server: &str) -> Option<(i64, Option<String>, Option<String>)> {
    let game = game.trim();
    let server_opt = Some(server.trim()).filter(|s| !s.is_empty()).map(str::to_owned);
    if !game.is_empty() && game.bytes().all(|b| b.is_ascii_digit()) {
        let id = game.parse::<i64>().ok().filter(|&id| id > 0)?;
        return Some((id, server_opt, None));
    }
    let link = split_web_link(game)?;
    let id = link.games_id()?;
    let code = link.get("privateServerLinkCode").map(str::to_owned);
    let job = link.get("jobId").or_else(|| link.get("instanceId")).map(str::to_owned);
    if code.is_some() {
        Some((id, None, code))
    } else if job.is_some() {
        Some((id, job, None))
    } else {
        Some((id, server_opt, None))
    }
}

/// Target resolved from `POST https://apis.roblox.com/sharelinks/v1/resolve-link`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedShareLink {
    pub place_id: i64,
    pub link_code: Option<String>,
    pub job_id: Option<String>,
}

/// Parses `apis.roblox.com/sharelinks/v1/resolve-link` JSON response.
pub fn parse_resolved_share_link_json(val: &serde_json::Value) -> Option<ResolvedShareLink> {
    let parse_id = |v: &serde_json::Value| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            .filter(|&id| id > 0)
    };
    if let Some(ps) = val.get("privateServerInviteData") {
        if let Some(place_id) = ps.get("placeId").and_then(parse_id) {
            let link_code = ps
                .get("linkCode")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            return Some(ResolvedShareLink { place_id, link_code, job_id: None });
        }
    }
    if let Some(exp) = val.get("experienceInviteData") {
        if let Some(place_id) = exp.get("placeId").and_then(parse_id) {
            let job_id = exp
                .get("instanceId")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            return Some(ResolvedShareLink { place_id, link_code: None, job_id });
        }
    }
    None
}

/// Resolves a `roblox.com/share` link using a saved account's cookie via
/// `POST https://apis.roblox.com/sharelinks/v1/resolve-link`.
pub fn resolve_share_link(code: &str, link_type: &str, cookie: &str) -> Result<ResolvedShareLink, String> {
    let kind = if link_type.trim().is_empty() { "Server" } else { link_type.trim() };
    let body = serde_json::json!({ "linkId": code.trim(), "linkType": kind }).to_string();
    let resp = crate::accounts::post_authed_roblox(
        "https://apis.roblox.com/sharelinks/v1/resolve-link",
        cookie,
        &body,
    )?;
    let val: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("Invalid share-link response: {e}"))?;
    parse_resolved_share_link_json(&val)
        .ok_or_else(|| "Share link did not resolve to a joinable Roblox server.".into())
}

/// URL for an external-link button id, or None when it is unknown or not filled in yet.
pub fn external_url(id: &str) -> Option<&'static str> {
    EXTERNAL_LINKS.iter().find(|(k, _)| *k == id).map(|(_, url)| *url).filter(|u| starts_with_ci(u, "https://"))
}

/// True when an external link id has a valid configured HTTPS URL.
pub fn has_external_url(id: &str) -> bool {
    external_url(id).is_some()
}

/// Idempotent protocol-scheme self-heal (matching FFM's `repair_scheme`):
/// If `HKCU\Software\Classes\<scheme>\shell\open\command` exists (owned by stock Roblox, Muttstrap,
/// or a third-party bootstrapper) but the base key lacks `"URL Protocol"`, browsers silently ignore
/// Play clicks. Repairs ONLY the base marker values without overwriting `shell\open\command`.
pub fn repair_schemes() -> bool {
    if cfg!(debug_assertions) && std::env::var_os(DEV_REGISTER_ENV).is_none() {
        return false;
    }
    let mut repaired = false;
    for scheme in SCHEMES {
        let base_key = format!(r"Software\Classes\{scheme}");
        let cmd_key = format!(r"{base_key}\shell\open\command");
        if win::reparse::query_hkcu_sz(&cmd_key, "").is_none() {
            continue;
        }
        if win::reparse::query_hkcu_sz(&base_key, "URL Protocol").is_some() {
            continue;
        }
        let ok_desc = win::set_user_reg_string(&base_key, "", "URL: Roblox Protocol");
        let ok_marker = win::set_user_reg_string(&base_key, "URL Protocol", "");
        if ok_desc && ok_marker {
            repaired = true;
            crate::log::line("Links", &format!("Repaired missing 'URL Protocol' marker on {scheme}: scheme."));
        }
    }
    repaired
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchemeAction {
    Write(PathBuf),
    DeleteOwned,
    PreserveExternal,
    SuppressConflict,
}

/// Decides how `register_handler` should touch a `roblox`/`roblox-player` scheme without ever
/// destroying FFM's or another bootstrapper's handler when interception is disabled or conflicted.
pub fn decide_scheme_action(
    intercept: bool,
    current_cmd: Option<&str>,
    ffm_claims_protocol: bool,
    own_exe: Option<PathBuf>,
    player: Option<PathBuf>,
) -> SchemeAction {
    let owned_by_us = crate::first_run::command_belongs_to_muttstrap(current_cmd);
    let has_external = current_cmd.is_some_and(|c| !c.trim().is_empty()) && !owned_by_us;

    if intercept {
        if ffm_claims_protocol && !owned_by_us {
            return SchemeAction::SuppressConflict;
        }
        return match own_exe {
            Some(exe) => SchemeAction::Write(exe),
            None => SchemeAction::PreserveExternal,
        };
    }

    // Interception OFF: never overwrite or delete a non-Muttstrap handler (e.g. FFM or Bloxstrap).
    if has_external {
        return SchemeAction::PreserveExternal;
    }
    match player {
        Some(p) => SchemeAction::Write(p),
        None if owned_by_us => SchemeAction::DeleteOwned,
        None => SchemeAction::PreserveExternal,
    }
}

/// The exe the `roblox` / `roblox-player` schemes should open:
/// Muttstrap itself when interception is on, else Roblox directly, else none (keys are removed).
#[cfg(test)]
fn handler_target(intercept: bool, own_exe: impl FnOnce() -> Option<PathBuf>, player: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    if intercept {
        own_exe()
    } else {
        player()
    }
}

/// Registry writes for one scheme: (key under HKCU, value name ("" = default), data).
pub fn handler_values(scheme: &str, target: &str) -> [(String, &'static str, String); 4] {
    let key = format!(r"Software\Classes\{scheme}");
    [
        (key.clone(), "", HANDLER_DESCRIPTION.into()),
        (key.clone(), "URL Protocol", String::new()),
        (format!(r"{key}\shell\open\command"), "", format!("\"{target}\" \"%1\"")),
        (format!(r"{key}\DefaultIcon"), "", format!("{target},0")),
    ]
}

/// Set this env var to let a debug build register the protocol handler for real.
const DEV_REGISTER_ENV: &str = "MUTTSTRAP_DEV_REGISTER";

/// Suppresses protocol claiming only when FFM is actively running and not overridden by explicit user takeover.
pub fn should_suppress_for_ffm(force_takeover: bool, ffm_cfg_claims: bool, ffm_running: bool) -> bool {
    !force_takeover && ffm_cfg_claims && ffm_running
}

/// Points `roblox://` and `roblox-player:` at the right exe while yielding only to an active FFM daemon.
/// Runs at startup and on every Save. Each scheme is tried separately.
pub fn register_handler(store: &Settings) {
    register_handler_impl(store, false);
}

/// Points `roblox://` and `roblox-player:` at Muttstrap on explicit user toggle ("Muttstrap opens Roblox links"),
/// claiming the schemes back even if an external FFM process/entry previously held them.
pub fn register_handler_takeover(store: &Settings) {
    register_handler_impl(store, true);
}

fn register_handler_impl(store: &Settings, force_takeover: bool) {
    // debug builds (cargo run from a worktree) must not repoint the real handler at a throwaway exe
    if cfg!(debug_assertions) && std::env::var_os(DEV_REGISTER_ENV).is_none() {
        return;
    }
    let intercept = store.switch(settings::PROTOCOL_INTERCEPTION);
    let ffm_companion = store.switch(settings::FFM_COMPANION);
    let ffm_st = crate::ffm_bridge::status(store);
    let ffm_cfg_claims = ffm_companion && crate::ffm_bridge::ffm_claims_protocol(&ffm_st);
    let own_exe = std::env::current_exe().ok();
    let player = roblox::find_player();

    for scheme in SCHEMES {
        let cmd_key = format!(r"Software\Classes\{scheme}\shell\open\command");
        let current_cmd = win::reparse::query_hkcu_sz(&cmd_key, "");
        let ffm_claims = should_suppress_for_ffm(force_takeover, ffm_cfg_claims, ffm_st.running);
        let action = decide_scheme_action(
            intercept,
            current_cmd.as_deref(),
            ffm_claims,
            own_exe.clone(),
            player.clone(),
        );
        match action {
            SchemeAction::Write(exe) => {
                let ok = handler_values(scheme, &exe.to_string_lossy())
                    .iter()
                    .all(|(k, n, v)| win::set_user_reg_string(k, n, v));
                if !ok {
                    eprintln!("could not update the {scheme}: protocol handler");
                }
            }
            SchemeAction::DeleteOwned => {
                if !win::delete_user_reg_tree(&format!(r"Software\Classes\{scheme}")) {
                    eprintln!("could not remove the {scheme}: protocol handler");
                }
            }
            SchemeAction::PreserveExternal => {}
            SchemeAction::SuppressConflict => {
                crate::log::line(
                    "Links",
                    &format!(
                        "FFM also claims {scheme}: protocol (auto_launch / bootstrapper mode) — skipping takeover to avoid registry conflict."
                    ),
                );
            }
        }
    }
}

/// Hooks the title-bar and About external-link buttons (Discord, GitHub, and MIT credit links)
/// and syncs `LinksState` configured flags while keeping Discord and GitHub visible.
pub fn wire(app: &AppWindow) {
    use slint::ComponentHandle;
    let ls = app.global::<crate::LinksState>();
    ls.set_has_github(has_external_url("github"));
    ls.set_has_discord(has_external_url("discord"));

    let weak = app.as_weak();
    app.on_open_link(move |id| match id.as_str() {
        "bloxstrap" => win::open_in_browser("https://github.com/bloxstraplabs/bloxstrap"),
        "exploitstrap" => win::open_in_browser("https://github.com/ExploitStrap/ExploitStrap"),
        "slint" => win::open_in_browser("https://slint.dev"),
        url if url.starts_with("https://") => win::open_in_browser(url),
        other => match external_url(other) {
            Some(url) => win::open_in_browser(url),
            None => {
                crate::log::line(
                    "Links",
                    &format!("Link '{other}' is not configured yet — set MUTTSTRAP_LINK_* or src/links.rs before release."),
                );
                if let Some(a) = weak.upgrade() {
                    a.set_status("Link not configured yet — coming soon".into());
                    a.set_status_error(false);
                }
            }
        },
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_disable_preserves_third_party_or_ffm_handler() {
        let ffm_cmd = Some(r#""C:\Program Files\Roblox FFlag Manager\FFM.exe" "%1""#);
        assert_eq!(
            decide_scheme_action(false, ffm_cmd, true, Some(PathBuf::from("Muttstrap.exe")), None),
            SchemeAction::PreserveExternal
        );
        assert_eq!(
            decide_scheme_action(true, ffm_cmd, true, Some(PathBuf::from("Muttstrap.exe")), None),
            SchemeAction::SuppressConflict
        );
        let own_cmd = Some(r#""C:\Users\x\AppData\Local\Muttstrap\Muttstrap.exe" "%1""#);
        assert_eq!(
            decide_scheme_action(false, own_cmd, false, Some(PathBuf::from("Muttstrap.exe")), None),
            SchemeAction::DeleteOwned
        );

        // Closed FFM never blocks Muttstrap from claiming protocol links; explicit user takeover always wins.
        assert!(!should_suppress_for_ffm(false, true, false));
        assert!(should_suppress_for_ffm(false, true, true));
        assert!(!should_suppress_for_ffm(true, true, true));
        assert!(!should_suppress_for_ffm(false, false, true));
    }

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn find_accepts_roblox_links() {
        for (input, want) in [
            ("roblox://experiences/start?placeId=1", "roblox://experiences/start?placeId=1"),
            ("\"roblox-player:1+launchmode:play+gameinfo:t\"", "roblox-player:1+launchmode:play+gameinfo:t"),
            ("roblox-player://x", "roblox-player://x"),
            ("ROBLOX://x", "ROBLOX://x"),
        ] {
            assert_eq!(find_link(&args(&[input])).as_deref(), Some(want), "{input}");
        }
    }

    #[test]
    fn find_rejects_other_text() {
        for input in ["https://www.roblox.com/games/1", "roblox-player:1", "notroblox://x", "", "roblox-player:1+LAUNCHMODE:play"] {
            assert_eq!(find_link(&args(&[input])), None, "{input}");
        }
    }

    #[test]
    fn find_trims_and_skips_flags() {
        let found = find_link(&args(&["--main", " \"roblox://a\" "])).unwrap();
        assert_eq!(found, "roblox://a");
        assert_eq!(found.len(), 10);
    }

    #[test]
    fn deeplink_stays_one_argument() {
        let link = "roblox://experiences/start?placeId=1&gameInstanceId=x\" --evil";
        assert_eq!(link_to_args(link), ["--deeplink", link]);
        let player = "roblox-player:1+launchmode:play+gameinfo:t";
        assert_eq!(link_to_args(player), [player]);
        assert_eq!(link_to_args("rob"), ["rob"], "short or non-ascii input must not panic");
        assert_eq!(link_to_args("röblox://"), ["röblox://"]);
    }

    #[test]
    fn headless_flags() {
        assert!(wants_headless_launch(&args(&["--save-and-launch"])));
        assert!(wants_headless_launch(&args(&["x", "/launch-and-inject"])));
        assert!(!wants_headless_launch(&args(&["--main"])));
    }

    #[test]
    fn encodes_rfc3986_unreserved() {
        assert_eq!(encode("aZ09-._~"), "aZ09-._~");
        assert_eq!(encode("ab c&=/?é"), "ab%20c%26%3D%2F%3F%C3%A9");
        assert_eq!(decode("ab%20c+d%zz%"), "ab c d%zz%");
    }

    #[test]
    fn url_builders() {
        assert_eq!(place_url(1, Some("ab c"), Some("g")), "roblox://experiences/start?placeId=1&linkCode=ab%20c&gameInstanceId=g");
        assert_eq!(place_url(55, None, Some("j-1")), "roblox://experiences/start?placeId=55&gameInstanceId=j-1");
        assert_eq!(place_url(7, Some(""), Some("")), "roblox://experiences/start?placeId=7");
        assert_eq!(share_url("Server", "x y"), "roblox://navigation/share_links?type=Server&code=x%20y");
    }

    #[test]
    fn parses_private_server_and_share_links() {
        assert_eq!(
            parse_roblox_web_link("https://www.roblox.com/games/123/Name?privateServerLinkCode=ab%20c"),
            Some(("roblox://experiences/start?placeId=123&linkCode=ab%20c".into(), true, 123))
        );
        assert_eq!(
            parse_roblox_web_link(" https://www.roblox.com/share?code=x&type=Server "),
            Some(("roblox://navigation/share_links?type=Server&code=x".into(), false, 0))
        );
        // jobId wins over instanceId
        assert_eq!(
            parse_roblox_web_link("HTTPS://WWW.ROBLOX.COM/games/9?instanceId=i&jobId=j#frag").map(|r| r.0),
            Some("roblox://experiences/start?placeId=9&gameInstanceId=j".into())
        );
    }

    #[test]
    fn rejects_bad_web_links() {
        for input in [
            "https://www.roblox.com/games/123",
            "http://www.roblox.com/share?code=x&type=Server",
            "https://evil.com/share?code=x&type=Server",
            "https://www.roblox.com/share?code=x",
            "roblox://a",
            "https://www.roblox.com@evil.com/share?code=x&type=Server",
            "https://www.roblox.com/games/0?jobId=j",
            "https://www.roblox.com/games/-5?jobId=j",
        ] {
            assert_eq!(parse_roblox_web_link(input), None, "{input}");
        }
    }

    #[test]
    fn join_game_inputs() {
        assert_eq!(join_game_url(" 3623096087 ", ""), Some("roblox://experiences/start?placeId=3623096087".into()));
        assert_eq!(join_game_url("1", " abc-1 "), Some("roblox://experiences/start?placeId=1&gameInstanceId=abc-1".into()));
        assert_eq!(join_game_url("https://www.roblox.com/games/42/Some-Game", "s"), Some("roblox://experiences/start?placeId=42&gameInstanceId=s".into()));
        assert_eq!(
            join_game_url("https://www.roblox.com/games/42?privateServerLinkCode=c", "ignored"),
            Some("roblox://experiences/start?placeId=42&linkCode=c".into())
        );
        for bad in ["", "  ", "0", "abc", "Blox Fruits", "99999999999999999999", "https://evil.com/games/1"] {
            assert_eq!(join_game_url(bad, ""), None, "{bad}");
        }
    }

    #[test]
    fn handler_registry_values() {
        let v = handler_values("roblox-player", r"C:\Apps\Muttstrap.exe");
        assert_eq!(v[0], (r"Software\Classes\roblox-player".into(), "", "URL:Muttstrap Roblox Protocol Handler".into()));
        assert_eq!(v[1], (r"Software\Classes\roblox-player".into(), "URL Protocol", String::new()));
        assert_eq!(v[2], (r"Software\Classes\roblox-player\shell\open\command".into(), "", r#""C:\Apps\Muttstrap.exe" "%1""#.into()));
        assert_eq!(v[3], (r"Software\Classes\roblox-player\DefaultIcon".into(), "", r"C:\Apps\Muttstrap.exe,0".into()));
    }

    #[test]
    fn handler_target_choice() {
        let own = || Some(PathBuf::from("own.exe"));
        let player = || Some(PathBuf::from("RobloxPlayerBeta.exe"));
        assert_eq!(handler_target(true, own, player), Some("own.exe".into()));
        assert_eq!(handler_target(false, own, player), Some("RobloxPlayerBeta.exe".into()));
        assert_eq!(handler_target(false, own, || None), None);
    }

    #[test]
    fn external_links_only_contains_discord_and_github_empty_or_https() {
        let keys: Vec<&str> = EXTERNAL_LINKS.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, vec!["github", "discord"]);
        for (id, url) in EXTERNAL_LINKS {
            assert!(url.is_empty() || url.starts_with("https://"), "{id}");
        }
        assert_eq!(external_url("tiktok"), None);
        assert_eq!(external_url("youtube"), None);
        assert_eq!(external_url("pricing"), None);
        assert_eq!(external_url("site"), None);
        assert_eq!(external_url("nope"), None);
    }

    #[test]
    fn parses_share_link_and_place_targets() {
        assert_eq!(
            parse_share_link("https://www.roblox.com/share?code=abc123&type=Server"),
            Some(("Server".into(), "abc123".into()))
        );
        assert_eq!(parse_share_link("https://evil.com/share?code=abc123&type=Server"), None);
        assert_eq!(
            parse_place_target("2753915549", "job-1"),
            Some((2753915549, Some("job-1".into()), None))
        );
        assert_eq!(
            parse_place_target("https://www.roblox.com/games/42/Name?privateServerLinkCode=priv", "ignored"),
            Some((42, None, Some("priv".into())))
        );
        let ps_json = serde_json::json!({
            "privateServerInviteData": { "placeId": 2753915549_i64, "linkCode": "998877" }
        });
        assert_eq!(
            parse_resolved_share_link_json(&ps_json),
            Some(ResolvedShareLink { place_id: 2753915549, link_code: Some("998877".into()), job_id: None })
        );
        let exp_json = serde_json::json!({
            "experienceInviteData": { "placeId": "12345", "instanceId": "job-xyz" }
        });
        assert_eq!(
            parse_resolved_share_link_json(&exp_json),
            Some(ResolvedShareLink { place_id: 12345, link_code: None, job_id: Some("job-xyz".into()) })
        );
    }
}
