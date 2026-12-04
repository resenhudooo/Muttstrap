//! Reads, repairs, and troubleshoots FastFlags out of whatever people share or paste:
//! - Roblox / Bloxstrap style JSON maps: `{"FFlagX": "True", "DFIntY": 5}`
//! - FFM exports, every format: flags-only map, "with binds" (`{name, flags: [{name, value, type,
//!   enabled, bind, ...}]}`), base64 (zlib-compressed preset JSON), KEY=VALUE text, the "Export flags"
//!   array, and a whole presets.json bundle
//! - JSON arrays of `{name, value}` objects or `[name, value]` pairs, base64 of any of these
//! - Broken JSON (BOM, `//` & `/* */` comments, single quotes, unquoted keys/values, missing `:`,
//!   missing commas, trailing commas) and loose `Name=Value` / `Name: Value` text
//!
//! Binds, unapply binds and cycle states are ignored: Muttstrap only sets flags when Roblox starts.
use crate::fastflags::{self, CatalogLookup, PrefixChange};
use base64::Engine;
use serde_json::{Map, Value};
use std::collections::HashMap;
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
        self.flags
            .iter()
            .filter(|(n, _)| !self.disabled.iter().any(|d| d.eq_ignore_ascii_case(n)))
            .cloned()
            .collect()
    }

    /// `guess`: a bare name may get a prefix from `kind` / `value` (or catalog lookup always resolves known bare flags).
    fn add(&mut self, raw_name: &str, value: String, kind: &str, enabled: bool, guess: bool) {
        let stripped = raw_name.trim().trim_matches(|c| c == '"' || c == '\'');
        let value = value.trim().trim_matches('"').to_owned();
        if stripped.is_empty() || value.is_empty() || crate::flag_editor::validate_name(stripped).is_err() {
            self.skipped += 1;
            return;
        }
        let mut name = fastflags::normalize_flag_name(stripped);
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

/// `name` with a canonical FFlag/DFInt/... prefix: normalized when it has one, resolved from catalog
/// when known, else added from `kind` / `value`.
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
    fastflags::infer_prefix_from_value(value)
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
    [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD]
        .iter()
        .find_map(|e| e.decode(compact.as_bytes()).ok())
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

// ============================================================================
// Smart Format Troubleshooter, Auto-Repair & Diff Preview Engine
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    Error,
    TypeMismatch,
    RendererHazard,
    #[allow(dead_code)]
    Warning,
}

impl DiagnosticSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Error => "Syntax Error",
            Self::TypeMismatch => "Type Mismatch",
            Self::RendererHazard => "White-Screen Risk",
            Self::Warning => "Warning",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportFix {
    /// 1-based line number in the user's input (0 for whole-payload actions like base64 decode).
    pub line: usize,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportDiagnostic {
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number.
    pub col: usize,
    pub severity: DiagnosticSeverity,
    pub message: String,
    pub snippet: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffKind {
    New,
    Updated,
    Unchanged,
    Quarantined,
}

impl DiffKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::New => "NEW",
            Self::Updated => "UPDATED",
            Self::Unchanged => "SAME",
            Self::Quarantined => "QUARANTINED",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportDiffEntry {
    pub kind: DiffKind,
    pub name: String,
    pub old_value: Option<String>,
    pub new_value: String,
    pub note: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub format: String,
    /// Valid, canonicalized active flags ready to import.
    pub flags: Vec<(String, String)>,
    /// Disabled entries from FFM sources.
    pub disabled: Vec<String>,
    /// Quarantined/stripped entries: `(name, value, reason)`.
    pub quarantined: Vec<(String, String, String)>,
    /// Automatic safe syntax / prefix repairs applied.
    pub fixes: Vec<ImportFix>,
    /// Unfixable syntax errors and type/value mismatches.
    pub errors: Vec<ImportDiagnostic>,
    /// Blank white-screen boot renderer hazards.
    pub renderer_warnings: Vec<ImportDiagnostic>,
    /// Clean pretty-printed JSON of all valid repaired flags.
    pub repaired_json: String,
    /// Number of bare flags whose prefix was inferred from value or resolved from catalog.
    pub inferred_prefixes: usize,
}

impl ImportReport {
    /// True when at least one valid flag was recovered and there are no blocking syntax errors.
    pub fn has_blocking_errors(&self) -> bool {
        self.errors.iter().any(|e| matches!(e.severity, DiagnosticSeverity::Error | DiagnosticSeverity::TypeMismatch))
    }

    pub fn summary_line(&self) -> String {
        let mut parts = Vec::new();
        parts.push(format!("{} flag(s) ready", self.flags.len()));
        if !self.fixes.is_empty() {
            parts.push(format!("{} auto-fix(es)", self.fixes.len()));
        }
        if !self.errors.is_empty() {
            parts.push(format!("{} error(s)", self.errors.len()));
        }
        if !self.renderer_warnings.is_empty() {
            parts.push(format!("{} renderer warning(s)", self.renderer_warnings.len()));
        }
        if !self.quarantined.is_empty() {
            parts.push(format!("{} quarantined", self.quarantined.len()));
        }
        parts.join(" • ")
    }
}

/// Computes a New / Updated / Quarantined preview diff against the current editor list.
pub fn compute_import_diff(current: &[(String, String)], report: &ImportReport) -> Vec<ImportDiffEntry> {
    let mut out = Vec::new();
    for (name, val) in &report.flags {
        match current.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
            None => out.push(ImportDiffEntry {
                kind: DiffKind::New,
                name: name.clone(),
                old_value: None,
                new_value: val.clone(),
                note: String::new(),
            }),
            Some((_, old)) if old.trim().eq_ignore_ascii_case(val.trim()) => out.push(ImportDiffEntry {
                kind: DiffKind::Unchanged,
                name: name.clone(),
                old_value: Some(old.clone()),
                new_value: val.clone(),
                note: "Already set".into(),
            }),
            Some((_, old)) => out.push(ImportDiffEntry {
                kind: DiffKind::Updated,
                name: name.clone(),
                old_value: Some(old.clone()),
                new_value: val.clone(),
                note: format!("{old} -> {val}"),
            }),
        }
    }
    for (name, val, reason) in &report.quarantined {
        out.push(ImportDiffEntry {
            kind: DiffKind::Quarantined,
            name: name.clone(),
            old_value: None,
            new_value: val.clone(),
            note: reason.clone(),
        });
    }
    out
}

fn line_snippet(lines: &[&str], line_1based: usize) -> String {
    if line_1based == 0 || line_1based > lines.len() {
        return String::new();
    }
    let s = lines[line_1based - 1].trim();
    if s.len() > 110 {
        format!("{}...", &s[..s.floor_char_boundary(107)])
    } else {
        s.to_owned()
    }
}

fn is_metadata_key(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "installed" | "latest" | "ts" | "schema_version" | "note" | "updated_at" | "description" | "version"
    )
}

#[derive(Clone, Debug)]
enum TokKind {
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Colon,
    Comma,
    Equals,
    Str(String),
    Bare(String),
}

#[derive(Clone, Debug)]
struct Tok {
    kind: TokKind,
    line: usize,
    col: usize,
}

/// Line-preserving lexical pass: strips `//` and `/* */` comments, converts `'...'` single-quoted
/// strings to double-quoted strings, and catches unclosed strings / block comments with exact line+col.
fn tokenize_relaxed(
    src: &str,
    orig_lines: &[&str],
    fixes: &mut Vec<ImportFix>,
    errors: &mut Vec<ImportDiagnostic>,
) -> Vec<Tok> {
    let chars: Vec<char> = src.chars().collect();
    let len = chars.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut col = 1usize;
    let mut toks = Vec::new();
    let mut single_quote_fixed_lines = std::collections::HashSet::new();

    while i < len {
        let ch = chars[i];
        if ch == '\r' {
            i += 1;
            continue;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
            i += 1;
            continue;
        }
        if ch.is_whitespace() {
            col += 1;
            i += 1;
            continue;
        }
        // `//` line comment
        if ch == '/' && i + 1 < len && chars[i + 1] == '/' {
            fixes.push(ImportFix {
                line,
                message: format!("Removed // comment on line {line}"),
            });
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        // `#` full-line comment (common in plain-text pastes)
        if ch == '#' && col == 1 {
            fixes.push(ImportFix {
                line,
                message: format!("Removed # comment on line {line}"),
            });
            while i < len && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        // `/* ... */` block comment
        if ch == '/' && i + 1 < len && chars[i + 1] == '*' {
            let start_line = line;
            let start_col = col;
            i += 2;
            col += 2;
            let mut closed = false;
            while i < len {
                if chars[i] == '*' && i + 1 < len && chars[i + 1] == '/' {
                    i += 2;
                    col += 2;
                    closed = true;
                    break;
                }
                if chars[i] == '\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
                i += 1;
            }
            if closed {
                fixes.push(ImportFix {
                    line: start_line,
                    message: format!("Removed /* ... */ block comment on line {start_line}"),
                });
            } else {
                errors.push(ImportDiagnostic {
                    line: start_line,
                    col: start_col,
                    severity: DiagnosticSeverity::Error,
                    message: "Unclosed /* block comment".into(),
                    snippet: line_snippet(orig_lines, start_line),
                });
            }
            continue;
        }
        // Quoted strings (`"` or `'`)
        if ch == '"' || ch == '\'' {
            let quote = ch;
            let start_line = line;
            let start_col = col;
            i += 1;
            col += 1;
            let mut buf = String::new();
            let mut closed = false;
            while i < len {
                let c = chars[i];
                if c == '\n' {
                    break;
                }
                if c == '\\' && i + 1 < len {
                    let next = chars[i + 1];
                    match next {
                        'n' => buf.push('\n'),
                        'r' => buf.push('\r'),
                        't' => buf.push('\t'),
                        '"' => buf.push('"'),
                        '\'' => buf.push('\''),
                        '\\' => buf.push('\\'),
                        '/' => buf.push('/'),
                        'u' if i + 5 < len => {
                            let hex: String = chars[i + 2..i + 6].iter().collect();
                            if let Ok(cp) = u32::from_str_radix(&hex, 16) {
                                if let Some(uc) = char::from_u32(cp) {
                                    buf.push(uc);
                                    i += 6;
                                    col += 6;
                                    continue;
                                }
                            }
                            buf.push('\\');
                            buf.push('u');
                        }
                        other => {
                            buf.push('\\');
                            buf.push(other);
                        }
                    }
                    i += 2;
                    col += 2;
                    continue;
                }
                if c == quote {
                    i += 1;
                    col += 1;
                    closed = true;
                    break;
                }
                buf.push(c);
                i += 1;
                col += 1;
            }
            if !closed {
                errors.push(ImportDiagnostic {
                    line: start_line,
                    col: start_col,
                    severity: DiagnosticSeverity::Error,
                    message: format!("Unclosed string literal (missing closing {quote})"),
                    snippet: line_snippet(orig_lines, start_line),
                });
                continue;
            }
            if quote == '\'' && single_quote_fixed_lines.insert(start_line) {
                fixes.push(ImportFix {
                    line: start_line,
                    message: format!("Converted single quotes to double quotes on line {start_line}"),
                });
            }
            toks.push(Tok { kind: TokKind::Str(buf), line: start_line, col: start_col });
            continue;
        }
        // Single-char structural punctuation
        let punct = match ch {
            '{' => Some(TokKind::LBrace),
            '}' => Some(TokKind::RBrace),
            '[' => Some(TokKind::LBracket),
            ']' => Some(TokKind::RBracket),
            ':' => Some(TokKind::Colon),
            ',' => Some(TokKind::Comma),
            '=' => Some(TokKind::Equals),
            _ => None,
        };
        if let Some(kind) = punct {
            toks.push(Tok { kind, line, col });
            i += 1;
            col += 1;
            continue;
        }
        // Bare token (identifier, number, boolean, IP/path, etc.)
        let start_line = line;
        let start_col = col;
        let mut buf = String::new();
        while i < len {
            let c = chars[i];
            if c.is_whitespace() || matches!(c, '{' | '}' | '[' | ']' | ':' | ',' | '=' | '"' | '\'') {
                break;
            }
            if c == '/' && i + 1 < len && (chars[i + 1] == '/' || chars[i + 1] == '*') {
                break;
            }
            buf.push(c);
            i += 1;
            col += 1;
        }
        if !buf.is_empty() {
            toks.push(Tok { kind: TokKind::Bare(buf), line: start_line, col: start_col });
        }
    }
    toks
}

fn is_valid_json_bare_scalar(s: &str) -> bool {
    matches!(s, "true" | "false" | "null") || serde_json::from_str::<Value>(s).is_ok_and(|v| v.is_number())
}

fn json_string_escaped(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

/// Repairs a tokenized JSON object/array stream into strict JSON while tracking exact fix line numbers
/// and recording key -> (line, col) positions for semantic diagnostics.
fn repair_json_tokens(
    toks: &[Tok],
    orig_lines: &[&str],
    fixes: &mut Vec<ImportFix>,
    errors: &mut Vec<ImportDiagnostic>,
    key_positions: &mut HashMap<String, (usize, usize)>,
) -> Option<Value> {
    if toks.is_empty() {
        return None;
    }
    let first = &toks[0].kind;
    if !matches!(first, TokKind::LBrace | TokKind::LBracket) {
        return None;
    }

    // Check simple flat object vs nested JSON; rebuild strict JSON text from tokens cleanly.
    let mut out = String::with_capacity(toks.len() * 8);
    // Stack tracks whether current container is Object (`true`) or Array (`false`) and state within it.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Ctx {
        ObjExpectKeyOrEnd,
        ObjExpectColon,
        ObjExpectVal,
        ObjExpectCommaOrEnd,
        ArrExpectValOrEnd,
        ArrExpectCommaOrEnd,
    }
    let mut stack: Vec<Ctx> = Vec::new();
    let mut last_val_line = 1usize;
    let mut idx = 0usize;

    while idx < toks.len() {
        let t = &toks[idx];
        let top = stack.last().copied();
        match (top, &t.kind) {
            (None, TokKind::LBrace) => {
                out.push('{');
                stack.push(Ctx::ObjExpectKeyOrEnd);
                idx += 1;
            }
            (None, TokKind::LBracket) => {
                out.push('[');
                stack.push(Ctx::ArrExpectValOrEnd);
                idx += 1;
            }
            // ---- Object: expecting key or `}` ----
            (Some(Ctx::ObjExpectKeyOrEnd), TokKind::RBrace) => {
                out.push('}');
                stack.pop();
                last_val_line = t.line;
                if let Some(parent) = stack.last_mut() {
                    *parent = match *parent {
                        Ctx::ObjExpectVal => Ctx::ObjExpectCommaOrEnd,
                        Ctx::ArrExpectValOrEnd => Ctx::ArrExpectCommaOrEnd,
                        other => other,
                    };
                }
                idx += 1;
            }
            (Some(Ctx::ObjExpectKeyOrEnd), TokKind::Str(k)) => {
                key_positions.insert(k.to_ascii_uppercase(), (t.line, t.col));
                out.push_str(&json_string_escaped(k));
                *stack.last_mut().unwrap() = Ctx::ObjExpectColon;
                idx += 1;
            }
            (Some(Ctx::ObjExpectKeyOrEnd), TokKind::Bare(k)) => {
                fixes.push(ImportFix {
                    line: t.line,
                    message: format!("Quoted unquoted key '{k}' on line {}", t.line),
                });
                key_positions.insert(k.to_ascii_uppercase(), (t.line, t.col));
                out.push_str(&json_string_escaped(k));
                *stack.last_mut().unwrap() = Ctx::ObjExpectColon;
                idx += 1;
            }
            (Some(Ctx::ObjExpectKeyOrEnd), TokKind::Comma) => {
                fixes.push(ImportFix {
                    line: t.line,
                    message: format!("Removed stray comma on line {}", t.line),
                });
                idx += 1;
            }
            // ---- Object: expecting `:` ----
            (Some(Ctx::ObjExpectColon), TokKind::Colon) => {
                out.push(':');
                *stack.last_mut().unwrap() = Ctx::ObjExpectVal;
                idx += 1;
            }
            (Some(Ctx::ObjExpectColon), TokKind::Equals) => {
                fixes.push(ImportFix {
                    line: t.line,
                    message: format!("Replaced '=' with ':' on line {}", t.line),
                });
                out.push(':');
                *stack.last_mut().unwrap() = Ctx::ObjExpectVal;
                idx += 1;
            }
            (Some(Ctx::ObjExpectColon), TokKind::Str(_) | TokKind::Bare(_) | TokKind::LBrace | TokKind::LBracket) => {
                fixes.push(ImportFix {
                    line: t.line,
                    message: format!("Inserted missing ':' before value on line {}", t.line),
                });
                out.push(':');
                *stack.last_mut().unwrap() = Ctx::ObjExpectVal;
                // do NOT advance idx — parse this token as the value
            }
            // ---- Object or Array: expecting value ----
            (Some(Ctx::ObjExpectVal), TokKind::Str(v)) | (Some(Ctx::ArrExpectValOrEnd), TokKind::Str(v)) => {
                out.push_str(&json_string_escaped(v));
                last_val_line = t.line;
                let s = stack.last_mut().unwrap();
                *s = if *s == Ctx::ObjExpectVal { Ctx::ObjExpectCommaOrEnd } else { Ctx::ArrExpectCommaOrEnd };
                idx += 1;
            }
            (Some(Ctx::ObjExpectVal), TokKind::Bare(v)) | (Some(Ctx::ArrExpectValOrEnd), TokKind::Bare(v)) => {
                if is_valid_json_bare_scalar(v) {
                    out.push_str(v);
                } else if v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("false") {
                    fixes.push(ImportFix {
                        line: t.line,
                        message: format!("Normalized boolean literal '{v}' on line {}", t.line),
                    });
                    out.push_str(&json_string_escaped(if v.eq_ignore_ascii_case("true") { "True" } else { "False" }));
                } else {
                    fixes.push(ImportFix {
                        line: t.line,
                        message: format!("Quoted unquoted value '{v}' on line {}", t.line),
                    });
                    out.push_str(&json_string_escaped(v));
                }
                last_val_line = t.line;
                let s = stack.last_mut().unwrap();
                *s = if *s == Ctx::ObjExpectVal { Ctx::ObjExpectCommaOrEnd } else { Ctx::ArrExpectCommaOrEnd };
                idx += 1;
            }
            (Some(Ctx::ObjExpectVal), TokKind::LBrace) | (Some(Ctx::ArrExpectValOrEnd), TokKind::LBrace) => {
                out.push('{');
                stack.push(Ctx::ObjExpectKeyOrEnd);
                idx += 1;
            }
            (Some(Ctx::ObjExpectVal), TokKind::LBracket) | (Some(Ctx::ArrExpectValOrEnd), TokKind::LBracket) => {
                out.push('[');
                stack.push(Ctx::ArrExpectValOrEnd);
                idx += 1;
            }
            (Some(Ctx::ArrExpectValOrEnd), TokKind::RBracket) => {
                out.push(']');
                stack.pop();
                last_val_line = t.line;
                if let Some(parent) = stack.last_mut() {
                    *parent = match *parent {
                        Ctx::ObjExpectVal => Ctx::ObjExpectCommaOrEnd,
                        Ctx::ArrExpectValOrEnd => Ctx::ArrExpectCommaOrEnd,
                        other => other,
                    };
                }
                idx += 1;
            }
            // ---- Object: expecting `,` or `}` ----
            (Some(Ctx::ObjExpectCommaOrEnd), TokKind::Comma) => {
                let next_is_close = toks.get(idx + 1).is_some_and(|n| matches!(n.kind, TokKind::RBrace));
                if next_is_close {
                    fixes.push(ImportFix {
                        line: t.line,
                        message: format!("Removed trailing comma on line {}", t.line),
                    });
                } else {
                    out.push(',');
                    *stack.last_mut().unwrap() = Ctx::ObjExpectKeyOrEnd;
                }
                idx += 1;
            }
            (Some(Ctx::ObjExpectCommaOrEnd), TokKind::RBrace) => {
                out.push('}');
                stack.pop();
                last_val_line = t.line;
                if let Some(parent) = stack.last_mut() {
                    *parent = match *parent {
                        Ctx::ObjExpectVal => Ctx::ObjExpectCommaOrEnd,
                        Ctx::ArrExpectValOrEnd => Ctx::ArrExpectCommaOrEnd,
                        other => other,
                    };
                }
                idx += 1;
            }
            (Some(Ctx::ObjExpectCommaOrEnd), TokKind::Str(_) | TokKind::Bare(_)) => {
                fixes.push(ImportFix {
                    line: last_val_line,
                    message: format!("Inserted missing comma ',' after line {last_val_line}"),
                });
                out.push(',');
                *stack.last_mut().unwrap() = Ctx::ObjExpectKeyOrEnd;
                // reprocess current token as next key
            }
            // ---- Array: expecting `,` or `]` ----
            (Some(Ctx::ArrExpectCommaOrEnd), TokKind::Comma) => {
                let next_is_close = toks.get(idx + 1).is_some_and(|n| matches!(n.kind, TokKind::RBracket));
                if next_is_close {
                    fixes.push(ImportFix {
                        line: t.line,
                        message: format!("Removed trailing comma on line {}", t.line),
                    });
                } else {
                    out.push(',');
                    *stack.last_mut().unwrap() = Ctx::ArrExpectValOrEnd;
                }
                idx += 1;
            }
            (Some(Ctx::ArrExpectCommaOrEnd), TokKind::RBracket) => {
                out.push(']');
                stack.pop();
                last_val_line = t.line;
                if let Some(parent) = stack.last_mut() {
                    *parent = match *parent {
                        Ctx::ObjExpectVal => Ctx::ObjExpectCommaOrEnd,
                        Ctx::ArrExpectValOrEnd => Ctx::ArrExpectCommaOrEnd,
                        other => other,
                    };
                }
                idx += 1;
            }
            (Some(Ctx::ArrExpectCommaOrEnd), TokKind::Str(_) | TokKind::Bare(_) | TokKind::LBrace | TokKind::LBracket) => {
                fixes.push(ImportFix {
                    line: last_val_line,
                    message: format!("Inserted missing comma ',' in array after line {last_val_line}"),
                });
                out.push(',');
                *stack.last_mut().unwrap() = Ctx::ArrExpectValOrEnd;
            }
            // ---- Unexpected token ----
            _ => {
                errors.push(ImportDiagnostic {
                    line: t.line,
                    col: t.col,
                    severity: DiagnosticSeverity::Error,
                    message: format!("Unexpected token on line {}, col {}", t.line, t.col),
                    snippet: line_snippet(orig_lines, t.line),
                });
                return None;
            }
        }
    }

    if !stack.is_empty() {
        let end_line = toks.last().map_or(1, |t| t.line);
        let end_col = toks.last().map_or(1, |t| t.col);
        errors.push(ImportDiagnostic {
            line: end_line,
            col: end_col,
            severity: DiagnosticSeverity::Error,
            message: "Unclosed JSON object or array (missing closing '}' or ']')".into(),
            snippet: line_snippet(orig_lines, end_line),
        });
        return None;
    }

    match serde_json::from_str::<Value>(&out) {
        Ok(v) => Some(v),
        Err(e) => {
            errors.push(ImportDiagnostic {
                line: e.line().max(1),
                col: e.column().max(1),
                severity: DiagnosticSeverity::Error,
                message: format!("JSON syntax error: {e}"),
                snippet: line_snippet(orig_lines, e.line().max(1)),
            });
            None
        }
    }
}

struct ExtractedEntry {
    raw_name: String,
    value: String,
    kind: String,
    enabled: bool,
    line: usize,
    col: usize,
}

fn collect_entries_from_json(
    v: &Value,
    key_positions: &HashMap<String, (usize, usize)>,
    out: &mut Vec<ExtractedEntry>,
    format: &mut String,
) {
    match v {
        Value::Object(map) => {
            if let Some(flags) = map.get("flags").or_else(|| map.get("fastFlags")).or_else(|| map.get("FastFlags")) {
                if map.contains_key("bind")
                    || flags
                        .as_array()
                        .is_some_and(|a| a.iter().any(|f| f.get("bind").is_some() || f.get("cycle_states").is_some()))
                {
                    *format = "FFM export (binds ignored)".into();
                } else if format.is_empty() {
                    *format = "FFM JSON".into();
                }
                collect_entries_from_json(flags, key_positions, out, format);
                return;
            }
            if let Some(presets) = map.get("presets").and_then(Value::as_array) {
                *format = "presets bundle".into();
                for p in presets {
                    collect_entries_from_json(p, key_positions, out, format);
                }
                return;
            }
            if format.is_empty() {
                *format = "JSON".into();
            }
            for (k, val) in map {
                let (line, col) = key_positions.get(&k.to_ascii_uppercase()).copied().unwrap_or((1, 1));
                match val {
                    Value::Object(inner) => {
                        if let Some(value) = inner.get("value").and_then(scalar) {
                            let kind = inner.get("type").and_then(Value::as_str).unwrap_or("").to_owned();
                            let enabled = inner.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                            out.push(ExtractedEntry { raw_name: k.clone(), value, kind, enabled, line, col });
                        }
                    }
                    other => {
                        if let Some(value) = scalar(other) {
                            out.push(ExtractedEntry {
                                raw_name: k.clone(),
                                value,
                                kind: String::new(),
                                enabled: true,
                                line,
                                col,
                            });
                        }
                    }
                }
            }
        }
        Value::Array(items) => {
            if format.is_empty() {
                *format = "JSON array".into();
            }
            for item in items {
                match item {
                    Value::Object(obj) if obj.contains_key("flags") => {
                        *format = "presets bundle".into();
                        collect_entries_from_json(item, key_positions, out, format);
                    }
                    Value::Object(obj) => {
                        let name = obj
                            .get("name")
                            .or_else(|| obj.get("key"))
                            .or_else(|| obj.get("flag"))
                            .and_then(Value::as_str);
                        if let (Some(n), Some(value)) = (name, obj.get("value").and_then(scalar)) {
                            if obj.contains_key("bind") || obj.contains_key("cycle_states") || obj.contains_key("unapply_bind") {
                                *format = "FFM export (binds ignored)".into();
                            }
                            let kind = obj.get("type").and_then(Value::as_str).unwrap_or("").to_owned();
                            let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                            let (line, col) = key_positions.get(&n.to_ascii_uppercase()).copied().unwrap_or((1, 1));
                            out.push(ExtractedEntry { raw_name: n.to_owned(), value, kind, enabled, line, col });
                        }
                    }
                    Value::Array(pair) if pair.len() == 2 => {
                        if let (Some(n), Some(value)) = (pair[0].as_str(), scalar(&pair[1])) {
                            out.push(ExtractedEntry {
                                raw_name: n.to_owned(),
                                value,
                                kind: String::new(),
                                enabled: true,
                                line: 1,
                                col: 1,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// Line-by-line parser for `key=value`, `key: value`, `"key": "value",` or salvaging partially broken pastes.
fn collect_entries_from_lines(
    src: &str,
    orig_lines: &[&str],
    is_json_salvage: bool,
    fixes: &mut Vec<ImportFix>,
    errors: &mut Vec<ImportDiagnostic>,
    out: &mut Vec<ExtractedEntry>,
) {
    let mut converted_plain = false;
    for (idx, raw_line) in src.lines().enumerate() {
        let line_no = idx + 1;
        // Strip inline `//` comments outside quotes
        let stripped_comment = strip_line_comment_outside_quotes(raw_line);
        if stripped_comment.len() != raw_line.len() && !is_json_salvage {
            fixes.push(ImportFix {
                line: line_no,
                message: format!("Removed // comment on line {line_no}"),
            });
        }
        let trimmed = stripped_comment.trim().trim_end_matches(',').trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with(';')
            || matches!(trimmed, "{" | "}" | "[" | "]")
        {
            continue;
        }
        let split = split_key_value_line(trimmed);
        match split {
            Some((raw_k, raw_v, sep)) => {
                let k = raw_k.trim().trim_matches(|c| c == '"' || c == '\'').trim();
                let v = raw_v.trim().trim_matches(|c| c == '"' || c == '\'').trim();
                if k.is_empty() || v.is_empty() {
                    if !is_json_salvage {
                        errors.push(ImportDiagnostic {
                            line: line_no,
                            col: 1,
                            severity: DiagnosticSeverity::Error,
                            message: format!("Incomplete entry on line {line_no}"),
                            snippet: line_snippet(orig_lines, line_no),
                        });
                    }
                    continue;
                }
                if !is_json_salvage && !converted_plain && matches!(sep, '=' | '\t' | ' ') {
                    converted_plain = true;
                    fixes.push(ImportFix {
                        line: line_no,
                        message: "Converted plain key=value / text lines to JSON".into(),
                    });
                }
                out.push(ExtractedEntry {
                    raw_name: k.to_owned(),
                    value: v.to_owned(),
                    kind: String::new(),
                    enabled: true,
                    line: line_no,
                    col: 1,
                });
            }
            None => {
                if !is_json_salvage {
                    errors.push(ImportDiagnostic {
                        line: line_no,
                        col: 1,
                        severity: DiagnosticSeverity::Error,
                        message: format!("Could not parse line {line_no} as a FastFlag entry"),
                        snippet: line_snippet(orig_lines, line_no),
                    });
                }
            }
        }
    }
}

fn strip_line_comment_outside_quotes(line: &str) -> &str {
    let mut in_dq = false;
    let mut in_sq = false;
    let mut escaped = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if (in_dq || in_sq) && b == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if !in_sq && b == b'"' {
            in_dq = !in_dq;
        } else if !in_dq && b == b'\'' {
            in_sq = !in_sq;
        } else if !in_dq && !in_sq && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

fn split_key_value_line(line: &str) -> Option<(&str, &str, char)> {
    // Respect quoted key first (`"Key": "Val"`, `'Key' = 'Val'`, `"Key" "Val"`).
    if line.starts_with('"') || line.starts_with('\'') {
        let q = line.as_bytes()[0] as char;
        let mut escaped = false;
        let mut end = None;
        for (idx, ch) in line.char_indices().skip(1) {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == q {
                end = Some(idx);
                break;
            }
        }
        let end_idx = end?;
        let key = &line[1..end_idx];
        let rest = line[end_idx + 1..].trim();
        if let Some(after) = rest.strip_prefix(':') {
            return Some((key, after.trim(), ':'));
        }
        if let Some(after) = rest.strip_prefix('=') {
            return Some((key, after.trim(), '='));
        }
        if !rest.is_empty() {
            return Some((key, rest, ' '));
        }
        return None;
    }
    for sep in ['=', ':', '\t'] {
        if let Some((k, v)) = line.split_once(sep) {
            if !k.trim().is_empty() && !v.trim().is_empty() {
                return Some((k, v, sep));
            }
        }
    }
    if let Some((k, v)) = line.split_once(char::is_whitespace) {
        let kt = k.trim();
        let vt = v.trim();
        // Plain space-separated entries must have a flag-like key and a single-token (or quoted) value
        // so ordinary prose lines like "not a valid flag line" are flagged as syntax errors instead of flags.
        let single_or_quoted_val = !vt.is_empty()
            && (!vt.contains(char::is_whitespace)
                || (vt.starts_with('"') && vt.ends_with('"'))
                || (vt.starts_with('\'') && vt.ends_with('\'')));
        if !kt.is_empty() && fastflags::looks_like_flag_name(kt) && single_or_quoted_val {
            return Some((kt, vt, ' '));
        }
    }
    None
}

/// Analyzes, repairs, and validates raw pasted or loaded FastFlag text.
/// - Auto-fixes UTF-8 BOM, `//` and `/* */` comments, single quotes, unquoted keys/values,
///   missing `:`, missing commas, trailing commas, `key=value` / `key: value`, and prefix casing/missing prefixes.
/// - Reports clickable unfixable syntax errors & red type/value mismatches with exact 1-based `line` & `col`.
/// - Quarantines FPS & unsafe `*SenderRate*` flags and emits blank-white-screen renderer hazard warnings.
pub fn analyze_and_repair(raw: &str) -> ImportReport {
    let mut report = ImportReport::default();
    if raw.len() > MAX_INPUT {
        report.errors.push(ImportDiagnostic {
            line: 1,
            col: 1,
            severity: DiagnosticSeverity::Error,
            message: "Input exceeds 4 MB limit.".into(),
            snippet: String::new(),
        });
        return report;
    }
    let work_owned: String;
    let mut src = raw;
    if let Some(stripped) = src.strip_prefix('\u{feff}') {
        report.fixes.push(ImportFix {
            line: 1,
            message: "Stripped UTF-8 BOM".into(),
        });
        src = stripped;
    }
    let trimmed = src.trim();
    if trimmed.is_empty() {
        return report;
    }

    // Attempt base64 / zlib-compressed FFM export decode first when text is not JSON or obvious lines.
    if !trimmed.starts_with('{') && !trimmed.starts_with('[') && !trimmed.contains('=') && !trimmed.contains(':') {
        if let Some(decoded) = decode_base64(trimmed) {
            let inner = match inflate_zlib(&decoded) {
                Some(inflated) => {
                    report.format = "FFM base64 export".into();
                    report.fixes.push(ImportFix {
                        line: 0,
                        message: "Decoded zlib-compressed FFM base64 export".into(),
                    });
                    Some(inflated)
                }
                None => String::from_utf8(decoded).ok().inspect(|_s| {
                    report.format = "base64".into();
                    report.fixes.push(ImportFix {
                        line: 0,
                        message: "Decoded base64 payload".into(),
                    });
                }),
            };
            if let Some(s) = inner {
                work_owned = s;
                src = &work_owned;
            }
        }
    }

    let orig_lines: Vec<&str> = src.lines().collect();
    let mut extracted = Vec::new();
    let looks_json = src.trim_start().starts_with('{') || src.trim_start().starts_with('[');

    if looks_json {
        let mut key_positions = HashMap::new();
        let toks = tokenize_relaxed(src, &orig_lines, &mut report.fixes, &mut report.errors);
        let had_lex_errors = !report.errors.is_empty();
        if !had_lex_errors {
            if let Some(val) = repair_json_tokens(
                &toks,
                &orig_lines,
                &mut report.fixes,
                &mut report.errors,
                &mut key_positions,
            ) {
                collect_entries_from_json(&val, &key_positions, &mut extracted, &mut report.format);
            }
        }
        // If syntax errors prevented full JSON parse, salvage any well-formed lines so user still gets preview.
        if extracted.is_empty() {
            collect_entries_from_lines(src, &orig_lines, true, &mut report.fixes, &mut report.errors, &mut extracted);
        }
    } else {
        if report.format.is_empty() {
            report.format = "text".into();
        }
        collect_entries_from_lines(src, &orig_lines, false, &mut report.fixes, &mut report.errors, &mut extracted);
    }

    // Semantic pass: prefix canonicalization, metadata/unsafe quarantine, type validation.
    let catalog = CatalogLookup::current();
    let mut entry_lines: HashMap<String, (usize, usize)> = HashMap::new();

    for entry in extracted {
        let raw_name = entry.raw_name.trim();
        let val = entry.value.trim();
        if raw_name.is_empty() {
            continue;
        }
        if is_metadata_key(raw_name) {
            report.quarantined.push((
                raw_name.to_owned(),
                val.to_owned(),
                "Non-flag metadata key ignored".into(),
            ));
            continue;
        }
        if let Err(msg) = crate::flag_editor::validate_name(raw_name) {
            report.errors.push(ImportDiagnostic {
                line: entry.line,
                col: entry.col,
                severity: DiagnosticSeverity::Error,
                message: format!("{raw_name}: {msg}"),
                snippet: line_snippet(&orig_lines, entry.line),
            });
            continue;
        }
        if !fastflags::looks_like_flag_name(raw_name) {
            report.errors.push(ImportDiagnostic {
                line: entry.line,
                col: entry.col,
                severity: DiagnosticSeverity::Error,
                message: format!("{raw_name}: Not a valid FastFlag name (missing prefix or uppercase name)"),
                snippet: line_snippet(&orig_lines, entry.line),
            });
            continue;
        }

        // Canonicalize prefix & casing via catalog lookup + value-type inference.
        let canon = if !entry.kind.is_empty() && !fastflags::has_valid_prefix_ci(raw_name) {
            // Respect explicit FFM `type` field when catalog doesn't already know the bare name.
            let cat = fastflags::canonicalize_flag_name(raw_name, None, Some(&|q| catalog.lookup(q)));
            if fastflags::has_valid_prefix(&cat.name) {
                cat
            } else {
                let p = prefix_for(&entry.kind, val);
                let name = format!("{p}{raw_name}");
                fastflags::CanonicalName {
                    name: name.clone(),
                    change: PrefixChange::InferredFromValue {
                        from: raw_name.to_owned(),
                        to: name,
                        prefix: p,
                    },
                }
            }
        } else {
            fastflags::canonicalize_flag_name(raw_name, Some(val), Some(&|q| catalog.lookup(q)))
        };

        match &canon.change {
            PrefixChange::Unchanged => {}
            PrefixChange::NormalizedPrefix { from, to } | PrefixChange::NormalizedCase { from, to } => {
                report.fixes.push(ImportFix {
                    line: entry.line,
                    message: format!("Normalized prefix/casing: {from} -> {to}"),
                });
            }
            PrefixChange::ResolvedFromCatalog { from, to } => {
                report.inferred_prefixes += 1;
                report.fixes.push(ImportFix {
                    line: entry.line,
                    message: format!("Resolved missing prefix from catalog: {from} -> {to}"),
                });
            }
            PrefixChange::InferredFromValue { from, to, prefix } => {
                report.inferred_prefixes += 1;
                report.fixes.push(ImportFix {
                    line: entry.line,
                    message: format!("Inferred missing prefix '{prefix}' from value: {from} -> {to}"),
                });
            }
        }

        let name = canon.name;
        entry_lines.insert(name.to_ascii_uppercase(), (entry.line, entry.col));

        // Quarantine FPS caps & unsafe *SenderRate* network flags.
        if fastflags::is_fps_flag(&name) {
            report.quarantined.push((
                name,
                val.to_owned(),
                "FPS cap is managed via FastFlag page FPS Limit (GlobalBasicSettings)".into(),
            ));
            continue;
        }
        if crate::presets::is_stripped_flag(&name) {
            report.quarantined.push((
                name,
                val.to_owned(),
                "Stripped unsafe network send-rate override".into(),
            ));
            continue;
        }

        // Validate value type against canonical prefix (red TypeMismatch diagnostic!).
        if let Err(msg) = crate::flag_editor::validate_value(&name, val) {
            report.errors.push(ImportDiagnostic {
                line: entry.line,
                col: entry.col,
                severity: DiagnosticSeverity::TypeMismatch,
                message: format!("{name}: {msg} (got \"{val}\")"),
                snippet: line_snippet(&orig_lines, entry.line),
            });
            continue;
        }

        if entry.enabled {
            crate::flag_editor::upsert(&mut report.flags, &name, val);
            report.disabled.retain(|d| !d.eq_ignore_ascii_case(&name));
        } else {
            report.disabled.retain(|d| !d.eq_ignore_ascii_case(&name));
            report.disabled.push(name);
        }
    }

    // Blank white-screen boot renderer hazard inspection.
    for conflict in fastflags::inspect_list_renderer_risk(&report.flags) {
        let (line, col) = conflict
            .flags
            .iter()
            .find_map(|f| entry_lines.get(&f.to_ascii_uppercase()).copied())
            .unwrap_or((1, 1));
        report.renderer_warnings.push(ImportDiagnostic {
            line,
            col,
            severity: DiagnosticSeverity::RendererHazard,
            message: format!("{} {}", conflict.message, conflict.auto_fix),
            snippet: line_snippet(&orig_lines, line),
        });
    }

    // Produce clean pretty JSON of all repaired flags.
    let m: Map<String, Value> = report
        .flags
        .iter()
        .map(|(n, v)| (n.clone(), Value::String(v.clone())))
        .collect();
    report.repaired_json = serde_json::to_string_pretty(&Value::Object(m)).unwrap_or_else(|_| "{}".into());

    report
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

    #[test]
    fn analyze_and_repair_fixes_bom_comments_commas_colons_quotes_and_prefixes() {
        let broken = "\u{feff}{\n\
            // gray sky without prefix\n\
            \"DebugSkyGray\": \"True\"\n\
            /* block comment */\n\
            'fflagCustomFlag' 'True',\n\
            dfintScore: 42,\n\
            sfstringTag: hello,\n\
            CustomDecimal: 1.5,\n\
        }";
        let rep = analyze_and_repair(broken);
        assert!(rep.errors.is_empty(), "expected 0 errors, got: {:?}", rep.errors);
        assert_eq!(
            rep.flags,
            vec![
                ("FFlagDebugSkyGray".into(), "True".into()),
                ("FFlagCustomFlag".into(), "True".into()),
                ("DFIntScore".into(), "42".into()),
                ("SFStringTag".into(), "hello".into()),
                ("FFloatCustomDecimal".into(), "1.5".into()),
            ]
        );
        assert!(rep.fixes.iter().any(|f| f.message.contains("BOM")));
        assert!(rep.fixes.iter().any(|f| f.message.contains("// comment")));
        assert!(rep.fixes.iter().any(|f| f.message.contains("block comment")));
        assert!(rep.fixes.iter().any(|f| f.message.contains("missing comma")));
        assert!(rep.fixes.iter().any(|f| f.message.contains("missing ':'")));
        assert!(rep.fixes.iter().any(|f| f.message.contains("single quotes")));
        assert!(rep.fixes.iter().any(|f| f.message.contains("trailing comma")));
        assert!(rep.fixes.iter().any(|f| f.message.contains("DebugSkyGray -> FFlagDebugSkyGray")));
        assert!(rep.fixes.iter().any(|f| f.message.contains("FFloatCustomDecimal")));
    }

    #[test]
    fn analyze_and_repair_reports_exact_line_on_unclosed_quote_and_type_mismatch() {
        let bad_type = "{\n  \"FFlagOk\": \"True\",\n  \"FIntBroken\": \"abc\"\n}";
        let rep = analyze_and_repair(bad_type);
        assert_eq!(rep.flags, vec![("FFlagOk".into(), "True".into())]);
        assert_eq!(rep.errors.len(), 1);
        assert_eq!(rep.errors[0].severity, DiagnosticSeverity::TypeMismatch);
        assert_eq!(rep.errors[0].line, 3);
        assert!(rep.errors[0].message.contains("FIntBroken"));
        assert!(rep.errors[0].snippet.contains("FIntBroken"));

        let unclosed = "{\n  \"FFlagGood\": \"True\",\n  \"FFlagCut\": \"True\n}";
        let rep2 = analyze_and_repair(unclosed);
        assert!(rep2.errors.iter().any(|e| e.severity == DiagnosticSeverity::Error && e.line == 3 && e.message.contains("Unclosed string")));
    }

    #[test]
    fn analyze_and_repair_flags_renderer_hazard_and_quarantines_fps_and_sender_rate() {
        let sample = r#"{
            "DFIntTaskSchedulerTargetFps": "340",
            "DFIntS2PhysicsSenderRate": "217483647",
            "FFlagDebugGraphicsPreferD3D11": "False",
            "FFlagDebugGraphicsPreferVulkan": "False",
            "FFlagDebugGraphicsPreferOpenGL": "True",
            "FFlagDebugGraphicsDisableDirect3D11": "True",
            "FStringInstancesToPoolByName": "Part:650;Motor6D:650;"
        }"#;
        let rep = analyze_and_repair(sample);
        assert!(rep.errors.is_empty(), "valid JSON must have zero syntax errors: {:?}", rep.errors);
        assert_eq!(rep.quarantined.len(), 2);
        assert!(rep.quarantined.iter().any(|(n, _, _)| n == "DFIntTaskSchedulerTargetFps"));
        assert!(rep.quarantined.iter().any(|(n, _, _)| n == "DFIntS2PhysicsSenderRate"));
        assert_eq!(rep.renderer_warnings.len(), 1);
        assert_eq!(rep.renderer_warnings[0].severity, DiagnosticSeverity::RendererHazard);
        assert_eq!(rep.renderer_warnings[0].line, 6);
        assert!(rep.flags.iter().any(|(n, v)| n == "FStringInstancesToPoolByName" && v == "Part:650;Motor6D:650;"));

        let current = vec![("FFlagDebugGraphicsPreferD3D11".into(), "True".into())];
        let diff = compute_import_diff(&current, &rep);
        assert!(diff.iter().any(|d| d.kind == DiffKind::Updated && d.name == "FFlagDebugGraphicsPreferD3D11"));
        assert!(diff.iter().any(|d| d.kind == DiffKind::Quarantined && d.name == "DFIntS2PhysicsSenderRate"));
        assert!(diff.iter().any(|d| d.kind == DiffKind::New && d.name == "FStringInstancesToPoolByName"));
    }

    #[test]
    fn analyze_and_repair_handles_plain_key_value_text_with_bad_line() {
        let raw = "DebugSkyGray=True\nDFIntCustom: 15\nnot a valid flag line\n";
        let rep = analyze_and_repair(raw);
        assert_eq!(rep.flags, vec![("FFlagDebugSkyGray".into(), "True".into()), ("DFIntCustom".into(), "15".into())]);
        assert_eq!(rep.errors.len(), 1);
        assert_eq!(rep.errors[0].line, 3);
    }
}
