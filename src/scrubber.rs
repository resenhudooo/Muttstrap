//! Log and diagnostics scrubber: masks Windows profile paths, usernames (>= 3 chars),
//! launch tickets, private server codes, and Roblox session cookies before logging or display.

use std::borrow::Cow;

pub const USERNAME_PLACEHOLDER: &str = "%USERNAME%";
pub const PROFILE_PLACEHOLDER: &str = "%UserProfile%";

/// Scrubs personal paths, usernames (>= 3 chars), launch tickets, private server codes,
/// and `.ROBLOSECURITY` cookies using the current process environment.
pub fn scrub(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let profile = env_user_profile();
    let username = env_username();
    scrub_with(text, profile.as_deref(), username.as_deref())
}

/// Scrubs a launch command line; empty input returns `"(empty)"`.
#[allow(dead_code)]
pub fn scrub_launch_args(command_line: &str) -> String {
    if command_line.is_empty() {
        return "(empty)".into();
    }
    scrub(command_line)
}

/// Deterministic scrubber with explicit `user_profile` and `username` (used directly in tests).
pub fn scrub_with(text: &str, user_profile: Option<&str>, username: Option<&str>) -> String {
    if text.is_empty() {
        return String::new();
    }

    let mut out = redact_secrets(text);

    if let Some(profile) = user_profile.map(str::trim).filter(|s| !s.is_empty()) {
        let trimmed = profile.trim_end_matches(['\\', '/']);
        if !trimmed.is_empty() {
            let escaped = trimmed.replace('\\', "\\\\");
            let slashed = trimmed.replace('\\', "/");
            // Replace longest/escaped variants first so `C:\\Users\\Alice` doesn't leave stray slashes
            let mut variants: Vec<Cow<'_, str>> = Vec::with_capacity(3);
            if escaped != trimmed {
                variants.push(Cow::Owned(escaped));
            }
            if slashed != trimmed {
                variants.push(Cow::Owned(slashed));
            }
            variants.push(Cow::Borrowed(trimmed));
            for pat in variants {
                out = replace_ci_bounded(&out, &pat, PROFILE_PLACEHOLDER);
            }
        }
    }

    // Names shorter than 3 chars (e.g. "Al") are too collision-prone to blind-replace globally;
    // their full `%USERPROFILE%` path above was already normalized.
    if let Some(user) = username.map(str::trim).filter(|s| s.chars().count() >= 3) {
        out = replace_ci_bounded(&out, user, USERNAME_PLACEHOLDER);
    }

    out
}

/// Deterministic launch-arg scrubber with explicit `user_profile` and `username`.
#[allow(dead_code)]
pub fn scrub_launch_args_with(
    command_line: &str,
    user_profile: Option<&str>,
    username: Option<&str>,
) -> String {
    if command_line.is_empty() {
        return "(empty)".into();
    }
    scrub_with(command_line, user_profile, username)
}

fn env_user_profile() -> Option<String> {
    std::env::var("USERPROFILE").ok().filter(|s| !s.trim().is_empty())
}

fn env_username() -> Option<String> {
    std::env::var("USERNAME").ok().filter(|s| !s.trim().is_empty())
}

/// Case-insensitive ASCII substring replacement requiring non-alphanumeric boundaries on both sides.
fn replace_ci_bounded(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() || haystack.len() < needle.len() {
        return haystack.to_owned();
    }

    let mut out = String::with_capacity(haystack.len());
    let mut last_copied = 0usize;
    let mut i = 0usize;

    while i < haystack.len() {
        if !haystack.is_char_boundary(i) {
            i += 1;
            continue;
        }
        let rest = &haystack[i..];
        if let Some(matched_len) = ci_prefix_len(rest, needle) {
            let prev_ok = haystack[..i]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
            let next_ok = haystack[i + matched_len..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
            if prev_ok && next_ok {
                out.push_str(&haystack[last_copied..i]);
                out.push_str(replacement);
                i += matched_len;
                last_copied = i;
                continue;
            }
        }
        let ch_len = rest.chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }

    if last_copied == 0 {
        return haystack.to_owned();
    }
    out.push_str(&haystack[last_copied..]);
    out
}

/// If `haystack` starts with a case-insensitive match for `needle`, returns the matched byte length in `haystack`.
fn ci_prefix_len(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_ascii() {
        let slice = haystack.get(..needle.len())?;
        return slice.eq_ignore_ascii_case(needle).then_some(needle.len());
    }
    let mut h_chars = haystack.char_indices();
    let mut end_idx = 0usize;
    for nc in needle.chars() {
        let (idx, hc) = h_chars.next()?;
        if !hc.to_lowercase().eq(nc.to_lowercase()) {
            return None;
        }
        end_idx = idx + hc.len_utf8();
    }
    Some(end_idx)
}

/// Redacts launch tickets, private server codes, share link codes, and Roblox cookies.
fn redact_secrets(input: &str) -> String {
    let mut out = input.to_owned();
    out = redact_keyed_token(
        &out,
        &[
            "gameinfo:",
            "gameinfo=",
            "privateserverlinkcode=",
            "accesscode=",
            "accesscode:",
            "linkcode=",
        ],
        &['+', '&', '"', '\'', '\r', '\n', ')', ';'],
        true,
    );
    out = redact_keyed_token(
        &out,
        &[".roblosecurity="],
        &[';', '"', '\'', '\r', '\n', '&'],
        true,
    );
    out = redact_json_field(&out, "accesscode");
    out = redact_json_field(&out, "privatekey");
    out = redact_warning_cookie(&out);
    out
}

fn redact_keyed_token(
    input: &str,
    prefixes: &[&str],
    extra_stops: &[char],
    stop_on_whitespace: bool,
) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last = 0usize;
    let mut i = 0usize;

    while i < input.len() {
        if !input.is_char_boundary(i) {
            i += 1;
            continue;
        }
        let rest = &input[i..];
        let matched = prefixes.iter().find_map(|p| {
            let head = rest.get(..p.len())?;
            head.eq_ignore_ascii_case(p).then_some(p.len())
        });
        if let Some(plen) = matched {
            // Ensure key boundary for alphanumeric-starting prefixes (like `linkcode=`)
            let starts_alnum = rest.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
            let prev_is_alnum = input[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
            if starts_alnum && prev_is_alnum {
                let ch_len = rest.chars().next().map_or(1, char::len_utf8);
                i += ch_len;
                continue;
            }
            let val_start = i + plen;
            let mut val_end = val_start;
            for (rel_idx, ch) in input[val_start..].char_indices() {
                if (stop_on_whitespace && ch.is_whitespace()) || extra_stops.contains(&ch) {
                    break;
                }
                val_end = val_start + rel_idx + ch.len_utf8();
            }
            if val_end > val_start {
                out.push_str(&input[last..val_start]);
                out.push_str("<redacted>");
                i = val_end;
                last = i;
                continue;
            }
        }
        let ch_len = rest.chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }

    if last == 0 {
        return input.to_owned();
    }
    out.push_str(&input[last..]);
    out
}

fn redact_json_field(input: &str, key: &str) -> String {
    let quoted_key = format!("\"{key}\"");
    let mut out = String::with_capacity(input.len());
    let mut last = 0usize;
    let mut i = 0usize;

    while i < input.len() {
        if !input.is_char_boundary(i) {
            i += 1;
            continue;
        }
        let rest = &input[i..];
        if let Some(klen) = ci_prefix_len(rest, &quoted_key) {
            let after_key = &input[i + klen..];
            let ws1 = after_key.len() - after_key.trim_start_matches([' ', '\t']).len();
            let after_ws1 = &after_key[ws1..];
            if let Some(after_colon) = after_ws1.strip_prefix(':') {
                let ws2 = after_colon.len() - after_colon.trim_start_matches([' ', '\t']).len();
                let after_ws2 = &after_colon[ws2..];
                if let Some(after_quote) = after_ws2.strip_prefix('"') {
                    if let Some(close_rel) = find_unescaped_quote(after_quote) {
                        let val_start = input.len() - after_quote.len();
                        let val_end = val_start + close_rel;
                        if val_end > val_start {
                            out.push_str(&input[last..val_start]);
                            out.push_str("<redacted>");
                            i = val_end;
                            last = i;
                            continue;
                        }
                    }
                }
            }
        }
        let ch_len = rest.chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }

    if last == 0 {
        return input.to_owned();
    }
    out.push_str(&input[last..]);
    out
}

fn find_unescaped_quote(s: &str) -> Option<usize> {
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            return Some(idx);
        }
    }
    None
}

fn redact_warning_cookie(input: &str) -> String {
    const PREFIX: &str = "_|WARNING:-DO-NOT-SHARE-THIS.";
    let mut out = String::with_capacity(input.len());
    let mut last = 0usize;
    let mut i = 0usize;

    while i < input.len() {
        if !input.is_char_boundary(i) {
            i += 1;
            continue;
        }
        let rest = &input[i..];
        if rest.starts_with(PREFIX) {
            let mut end = i + PREFIX.len();
            for (rel_idx, ch) in input[end..].char_indices() {
                if ch.is_whitespace() || matches!(ch, ';' | '"' | '\'' | '&' | '+') {
                    break;
                }
                end = i + PREFIX.len() + rel_idx + ch.len_utf8();
            }
            out.push_str(&input[last..i]);
            out.push_str("<redacted>");
            i = end;
            last = i;
            continue;
        }
        let ch_len = rest.chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }

    if last == 0 {
        return input.to_owned();
    }
    out.push_str(&input[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_raw_and_escaped_profile_paths_and_username() {
        let input = r#"Failed at C:\Users\Alice\AppData\Local\Roblox and JSON "C:\\Users\\Alice\\Desktop\\x.txt" for Alice!"#;
        let scrubbed = scrub_with(input, Some(r"C:\Users\Alice"), Some("Alice"));
        assert!(!scrubbed.contains("Alice"), "scrubbed: {scrubbed}");
        assert!(scrubbed.contains(r"%UserProfile%\AppData\Local\Roblox"), "{scrubbed}");
        assert!(scrubbed.contains(r"%UserProfile%\\Desktop\\x.txt"), "{scrubbed}");
        assert!(scrubbed.contains("for %USERNAME%!"), "{scrubbed}");
    }

    #[test]
    fn does_not_corrupt_two_letter_username() {
        let input = r#"Always allow C:\Users\Al\AppData\Local\Muttstrap and C:\\Users\\Al\\test for Al"#;
        let scrubbed = scrub_with(input, Some(r"C:\Users\Al"), Some("Al"));
        assert!(scrubbed.starts_with("Always allow "), "must not corrupt 'Always': {scrubbed}");
        assert!(scrubbed.contains(r"%UserProfile%\AppData\Local\Muttstrap"), "{scrubbed}");
        assert!(scrubbed.contains(r"%UserProfile%\\test"), "{scrubbed}");
        assert!(scrubbed.ends_with("for Al"), "2-letter bare username skipped: {scrubbed}");
    }

    #[test]
    fn respects_non_alnum_boundaries_for_username() {
        let input = "Alice2 is not Alice, and alice.txt is Alice's";
        let scrubbed = scrub_with(input, None, Some("Alice"));
        assert_eq!(scrubbed, "Alice2 is not %USERNAME%, and %USERNAME%.txt is %USERNAME%'s");
    }

    #[test]
    fn redacts_launch_secrets_and_cookies() {
        let cmd = r#"roblox-player:1+launchmode:play+gameinfo:secretTicket123+placelauncherurl:https://x?linkCode=priv99&accessCode=acc42&privateServerLinkCode=psl77"#;
        let s = scrub_launch_args_with(cmd, Some(r"C:\Users\Alice"), Some("Alice"));
        assert!(!s.contains("secretTicket123"), "{s}");
        assert!(!s.contains("priv99"), "{s}");
        assert!(!s.contains("acc42"), "{s}");
        assert!(!s.contains("psl77"), "{s}");
        assert!(s.contains("gameinfo:<redacted>"), "{s}");
        assert!(s.contains("linkCode=<redacted>"), "{s}");
        assert!(s.contains("accessCode=<redacted>"), "{s}");
        assert!(s.contains("privateServerLinkCode=<redacted>"), "{s}");

        let cookie_log = r#"Cookie: .ROBLOSECURITY=_|WARNING:-DO-NOT-SHARE-THIS.--abc123; path=/ and {"accessCode":"vip999"}"#;
        let cs = scrub_with(cookie_log, None, None);
        assert!(!cs.contains("abc123"), "{cs}");
        assert!(!cs.contains("vip999"), "{cs}");
        assert!(cs.contains(".ROBLOSECURITY=<redacted>"), "{cs}");
        assert!(cs.contains(r#""accessCode":"<redacted>""#), "{cs}");
        assert_eq!(scrub_launch_args(""), "(empty)");
        assert_eq!(scrub(""), "");
    }
}
