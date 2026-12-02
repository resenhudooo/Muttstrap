//! Reads FastFlags out of whatever people share or paste:
//! - Roblox / Bloxstrap style JSON maps: `{"FFlagX": "True", "DFIntY": 5}`
//! - FFM exports, every format: flags-only map, "with binds" (`{name, flags: [{name, value, type,
//!   enabled, bind, ...}]}`), base64 (zlib-compressed preset JSON), KEY=VALUE text, the "Export flags"
//!   array, and a whole presets.json bundle
//! - JSON arrays of `{name, value}` objects or `[name, value]` pairs, base64 of any of these
//! - loose text: `Name=Value`, `Name: Value`, `"Name": "Value",`, tab / comma / space separated
//!
//! Binds, unapply binds and cycle states are ignored: Muttstrap only sets flags when Roblox starts.
use crate::fastflags;
use base64::Engine;
use serde_json::Value;
use std::io::Read;

const MAX_INPUT: usize = 4 * 1024 * 1024;
const MAX_INFLATED: u64 = 8 * 1024 * 1024;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Imported {
    /// every flag found, in order (duplicates: the last one wins)
    pub flags: Vec<(String, String)>,
    /// names that were switched off in the source (FFM `enabled: false`)
    pub disabled: Vec<String>,
    /// preset name, when the source carried one
    pub name: Option<String>,
    /// what the input turned out to be, for the status message
    pub format: String,
    /// bare names (no FFlag/DFInt/... prefix) that got a prefix from their type or value
    pub guessed_prefix: usize,
    /// lines / entries that could not be read as a flag
    pub skipped: usize,
}

impl Imported {
    /// The flags that are switched on.
    pub fn active(&self) -> Vec<(String, String)> {
        self.flags.iter().filter(|(n, _)| !self.disabled.iter().any(|d| d.eq_ignore_ascii_case(n))).cloned().collect()
    }

    /// `guess`: a bare name may get a prefix (only for structured FFM-style entries; loose text and
    /// plain maps need a real FFlag/DFInt/... prefix, so random words never become flags).
    fn add(&mut self, raw_name: &str, value: String, kind: &str, enabled: bool, guess: bool) {
        let mut name = fastflags::normalize_flag_name(raw_name.trim().trim_matches(|c| c == '"' || c == '\''));
        let value = value.trim().trim_matches('"').to_owned();
        if name.is_empty() || value.is_empty() || crate::flag_editor::validate_name(&name).is_err() {
            self.skipped += 1;
            return;
        }
        if !fastflags::has_valid_prefix(&name) {
            if !guess {
                self.skipped += 1;
                return;
            }
            name = format!("{}{name}", prefix_for(kind, &value));
            self.guessed_prefix += 1;
        }
        crate::flag_editor::upsert(&mut self.flags, &name, &value);
        self.disabled.retain(|d| !d.eq_ignore_ascii_case(&name));
        if !enabled {
            self.disabled.push(name);
        }
    }
}

/// `name` with an FFlag/FInt/... prefix: kept as is when it has one, else added from `kind` / `value`.
pub fn prefixed(name: &str, kind: &str, value: &str) -> String {
    let n = fastflags::normalize_flag_name(name);
    if fastflags::has_valid_prefix(&n) {
        n
    } else {
        format!("{}{n}", prefix_for(kind, value))
    }
}

/// Prefix for a bare FFM-style name, from its declared type or else from its value.
fn prefix_for(kind: &str, value: &str) -> &'static str {
    match kind.trim().to_ascii_lowercase().as_str() {
        "bool" | "boolean" | "flag" => return "FFlag",
        "int" | "integer" | "number" => return "FInt",
        "float" | "double" => return "FFloat",
        "string" | "str" | "text" => return "FString",
        _ => {}
    }
    let v = value.trim();
    if v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("false") {
        "FFlag"
    } else if v.parse::<i64>().is_ok() {
        "FInt"
    } else if v.parse::<f64>().is_ok() {
        "FFloat"
    } else {
        "FString"
    }
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Bool(true) => Some("True".into()),
        Value::Bool(false) => Some("False".into()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Reads flags from any supported format. Errors only when nothing usable is found.
pub fn parse_any(text: &str) -> Result<Imported, String> {
    let mut out = Imported::default();
    parse_into(text, &mut out, 0)?;
    if out.flags.is_empty() {
        return Err("No flags found. Supported: JSON (Roblox, Bloxstrap, FFM), FFM base64 exports, base64 JSON, and Name=Value text.".into());
    }
    Ok(out)
}

fn parse_into(text: &str, out: &mut Imported, depth: u8) -> Result<(), String> {
    if text.len() > MAX_INPUT {
        return Err("That file is too big to be a flag list (over 4 MB).".into());
    }
    let t = text.trim().trim_start_matches('\u{feff}').trim();
    if t.is_empty() {
        return Err("Nothing to import: the file or text is empty.".into());
    }
    if t.starts_with('{') || t.starts_with('[') {
        if let Ok(v) = serde_json::from_str::<Value>(t) {
            if out.format.is_empty() {
                out.format = "JSON".into();
            }
            from_json(&v, out);
            return Ok(());
        }
    }
    if depth < 2 {
        if let Some(decoded) = decode_base64(t) {
            let (inner, label) = match inflate_zlib(&decoded) {
                Some(inflated) => (Some(inflated), "FFM base64 export"),
                None => (String::from_utf8(decoded).ok(), "base64"),
            };
            // text that merely looks like base64 falls through to the text reader below
            let mut tmp = Imported::default();
            if inner.is_some_and(|s| parse_into(&s, &mut tmp, depth + 1).is_ok()) && !tmp.flags.is_empty() {
                for (n, v) in tmp.flags {
                    crate::flag_editor::upsert(&mut out.flags, &n, &v);
                }
                out.disabled.extend(tmp.disabled);
                out.name = out.name.take().or(tmp.name);
                out.guessed_prefix += tmp.guessed_prefix;
                out.skipped += tmp.skipped;
                out.format = label.into();
                return Ok(());
            }
        }
    }
    if out.format.is_empty() {
        out.format = "text".into();
    }
    from_lines(t, out);
    Ok(())
}

fn decode_base64(t: &str) -> Option<Vec<u8>> {
    let compact: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.len() < 8 || !compact.chars().all(|c| c.is_ascii_alphanumeric() || "+/=-_".contains(c)) {
        return None;
    }
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
    [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD].iter().find_map(|e| e.decode(compact.as_bytes()).ok())
}

fn inflate_zlib(bytes: &[u8]) -> Option<String> {
    let mut s = String::new();
    flate2::read::ZlibDecoder::new(bytes).take(MAX_INFLATED).read_to_string(&mut s).ok()?;
    Some(s)
}

fn from_json(v: &Value, out: &mut Imported) {
    match v {
        Value::Object(map) => {
            if let Some(flags) = map.get("flags").or_else(|| map.get("fastFlags")).or_else(|| map.get("FastFlags")) {
                if out.name.is_none() {
                    out.name = map.get("name").and_then(Value::as_str).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
                }
                if map.contains_key("bind") || flags.as_array().is_some_and(|a| a.iter().any(|f| f.get("bind").is_some() || f.get("cycle_states").is_some())) {
                    out.format = "FFM export (binds ignored)".into();
                }
                from_json(flags, out);
                return;
            }
            if let Some(presets) = map.get("presets").and_then(Value::as_array) {
                out.format = "presets bundle".into();
                presets.iter().for_each(|p| from_json(p, out));
                return;
            }
            for (k, val) in map {
                match val {
                    // {"FFlagX": {"value": "True", "enabled": true}}
                    Value::Object(inner) => match inner.get("value").and_then(scalar) {
                        Some(value) => {
                            let kind = inner.get("type").and_then(Value::as_str).unwrap_or("");
                            let enabled = inner.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                            out.add(k, value, kind, enabled, !kind.is_empty());
                        }
                        None => out.skipped += 1,
                    },
                    other => match scalar(other) {
                        Some(value) => out.add(k, value, "", true, false),
                        None => out.skipped += 1,
                    },
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::Object(obj) if obj.contains_key("flags") => {
                        if out.format == "JSON" {
                            out.format = "presets bundle".into();
                        }
                        from_json(item, out);
                    }
                    Value::Object(obj) => {
                        let name = obj.get("name").or_else(|| obj.get("key")).or_else(|| obj.get("flag")).and_then(Value::as_str);
                        match (name, obj.get("value").and_then(scalar)) {
                            (Some(n), Some(value)) => {
                                if obj.contains_key("bind") || obj.contains_key("cycle_states") || obj.contains_key("unapply_bind") {
                                    out.format = "FFM export (binds ignored)".into();
                                }
                                let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
                                let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                                out.add(n, value, kind, enabled, true);
                            }
                            _ => out.skipped += 1,
                        }
                    }
                    Value::Array(pair) if pair.len() == 2 => match (pair[0].as_str(), scalar(&pair[1])) {
                        (Some(n), Some(value)) => out.add(n, value, "", true, false),
                        _ => out.skipped += 1,
                    },
                    Value::String(line) => from_lines(line, out),
                    _ => out.skipped += 1,
                }
            }
        }
        _ => out.skipped += 1,
    }
}

/// `Name=Value`, `Name: Value`, `"Name": "Value",`, tab / comma / space separated; `#`, `//`, `;` comments.
fn from_lines(text: &str, out: &mut Imported) {
    for raw in text.lines() {
        let line = raw.trim().trim_end_matches(',').trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") || line.starts_with(';') || matches!(line, "{" | "}" | "[" | "]") {
            continue;
        }
        let split = ['=', ':', '\t', ',']
            .iter()
            .find_map(|sep| line.split_once(*sep))
            .or_else(|| line.split_once(char::is_whitespace));
        match split {
            Some((k, v)) if !k.trim().is_empty() && !v.trim().is_empty() => out.add(k, v.trim().to_owned(), "", true, false),
            _ => out.skipped += 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn names(i: &Imported) -> Vec<&str> {
        i.flags.iter().map(|(n, _)| n.as_str()).collect()
    }

    #[test]
    fn reads_roblox_map_and_ffm_with_binds_and_flag_arrays() {
        let map = parse_any(r#"{"FFlagA": true, "DFIntB": 5, "FStringC": "x"}"#).unwrap();
        assert_eq!(map.flags, vec![("FFlagA".into(), "True".into()), ("DFIntB".into(), "5".into()), ("FStringC".into(), "x".into())]);

        let ffm = parse_any(r#"{"name": "My FFM", "flags": [
            {"name": "FFlagA", "value": "True", "type": "bool", "enabled": true, "bind": "F5", "cycle_states": ["True", "False"]},
            {"name": "DFIntB", "value": 30, "type": "int", "enabled": false, "unapply_bind": "F6"}
        ]}"#).unwrap();
        assert_eq!(ffm.name.as_deref(), Some("My FFM"));
        assert_eq!(names(&ffm), vec!["FFlagA", "DFIntB"]);
        assert_eq!(ffm.disabled, vec!["DFIntB".to_string()]);
        assert_eq!(ffm.active().len(), 1);
        assert!(ffm.format.contains("binds ignored"));

        let arr = parse_any(r#"[{"name": "TaskSchedulerTargetFps", "value": "60", "type": "int"}, ["FFlagZ", false]]"#).unwrap();
        assert_eq!(names(&arr), vec!["FIntTaskSchedulerTargetFps", "FFlagZ"]);
        assert_eq!(arr.guessed_prefix, 1);
    }

    #[test]
    fn reads_ffm_base64_zlib_plain_base64_text_and_bundles() {
        let preset = r#"{"name": "B64", "flags": [{"name": "FFlagQ", "value": "True", "type": "bool"}]}"#;
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(preset.as_bytes()).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(z.finish().unwrap());
        let got = parse_any(&b64).unwrap();
        assert_eq!(got.format, "FFM base64 export");
        assert_eq!(got.flags, vec![("FFlagQ".into(), "True".into())]);

        let plain = base64::engine::general_purpose::STANDARD.encode(r#"{"DFIntW": 7}"#);
        assert_eq!(parse_any(&plain).unwrap().flags, vec![("DFIntW".into(), "7".into())]);

        let txt = "# Preset: x\nFFlagA=True\n\"DFIntB\": \"4\",\nFIntC\t9\n// note\nnot a flag line\n";
        let t = parse_any(txt).unwrap();
        assert_eq!(names(&t), vec!["FFlagA", "DFIntB", "FIntC"]);
        assert_eq!(t.skipped, 1);

        let bundle = parse_any(r#"[{"name": "P1", "flags": [{"name": "FFlagA", "value": "True"}]}, {"name": "P2", "flags": {"DFIntB": "2"}}]"#).unwrap();
        assert_eq!(names(&bundle), vec!["FFlagA", "DFIntB"]);

        assert!(parse_any("").is_err());
        assert!(parse_any("[1,2]").is_err());
        assert!(parse_any("hello world").is_err());
    }
}
