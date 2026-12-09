//! Local live FFlag offset discovery from a running `RobloxPlayerBeta.exe` process.
//!
//! Walks Roblox's static FFlag map doubly-linked list (marked by `0x3F800000` / `1.0f`), locates
//! `(ToFlag, ToValue)` via refreshable probes (`DEFAULT_PROBES` or `%APPDATA%\Muttstrap\probes.json`),
//! validates full chain integrity, recovers each flag's type + scope via descriptor tag or C++ vtable
//! grouping, and reads untouched shipped defaults on demand.
use crate::settings;
use crate::win::mem::{MemoryRegion, ProcessHandle};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MIN_ADDR: usize = 0x10000;
const MAX_ADDR: usize = 0x0000_7FFF_FFFF_FFFF;
const MAX_STRING_LEN: usize = 15_000;
const MAX_NODES: usize = 1 << 18;
const MAP_MARKER: u64 = 0x3F80_0000;
const NODE_NEXT: usize = 0x00;
const NODE_PREV: usize = 0x08;
const NODE_NAME: usize = 0x10;
const PAGE: usize = 0x1000;
const CHUNK: usize = 4 * 1024 * 1024;
const WALK_ATTEMPTS: usize = 3;
const MAX_TESTED: usize = 2_000_000;
const FALLBACK_MODULE_SIZE: usize = 300 * 1024 * 1024;
pub const RVA_MIN: usize = 0x10_0000;
pub const RVA_MAX: usize = 0x2000_0000;
const MIN_LABEL_VOTES: usize = 2;

/// Built-in probes whose published integer values locate `(ToFlag, ToValue)` without hardcoded offsets.
/// Refreshable without rebuilding by dropping `%APPDATA%\Muttstrap\probes.json` (`[["FlagName", 123], ...]`).
pub const DEFAULT_PROBES: [(&str, i32); 8] = [
    ("BatchThumbnailMinWaitMs", 15),
    ("VideoCaptureMaxLongSide", 9_999_999),
    ("MaxClients", 1023),
    ("SendGameServerDataMaxLen", 8092),
    ("MaxPlayers", 700),
    ("MaxParallelSchemaVersions", 100),
    ("LuaAppChatMaxMessageLength", 200),
    ("CacheMinTTLSeconds", 300),
];

/// Seed table of well-known bare flag names -> types used to validate descriptor tags and label C++ vtable groups.
const KNOWN_TYPES: [(&str, FlagValueType); 16] = [
    ("DebugDisplayFPS", FlagValueType::Bool),
    ("DisablePostFx", FlagValueType::Bool),
    ("DebugSkyGray", FlagValueType::Bool),
    ("DebugForceFutureIsBrightPhase3", FlagValueType::Bool),
    ("DisableDPIScale", FlagValueType::Bool),
    ("TaskSchedulerAvoidSleep", FlagValueType::Bool),
    ("BatchThumbnailMinWaitMs", FlagValueType::Int),
    ("VideoCaptureMaxLongSide", FlagValueType::Int),
    ("MaxClients", FlagValueType::Int),
    ("SendGameServerDataMaxLen", FlagValueType::Int),
    ("DebugForceMSAASamples", FlagValueType::Int),
    ("DebugFRMQualityLevelOverride", FlagValueType::Int),
    ("TerrainMaterialTable2022", FlagValueType::String),
    ("TerrainMaterialTablePre2022", FlagValueType::String),
    ("ReconnectDisabledReason", FlagValueType::String),
    ("TelemetryV2Url", FlagValueType::String),
];

/// Abstract external memory reader so discovery can be unit-tested offline against synthetic buffers.
pub trait MemoryReader {
    fn read_memory(&self, addr: usize, size: usize, allow_partial: bool) -> Option<Vec<u8>>;
    fn query_region(&self, addr: usize) -> Option<MemoryRegion>;
}

impl MemoryReader for ProcessHandle {
    fn read_memory(&self, addr: usize, size: usize, allow_partial: bool) -> Option<Vec<u8>> {
        self.read_bytes(addr, size, allow_partial)
    }

    fn query_region(&self, addr: usize) -> Option<MemoryRegion> {
        ProcessHandle::query_region(self, addr)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FlagValueType {
    Bool,
    Int,
    Float,
    String,
    Unknown,
}

impl FlagValueType {
    pub fn from_name(name: &str) -> Self {
        for p in ["SDFFlag", "DFFlag", "SFFlag", "FFlag"] {
            if name.starts_with(p) {
                return Self::Bool;
            }
        }
        for p in ["SDFInt", "DFInt", "SFInt", "FInt", "DFLog", "FLog"] {
            if name.starts_with(p) {
                return Self::Int;
            }
        }
        for p in ["DFFloat", "FFloat"] {
            if name.starts_with(p) {
                return Self::Float;
            }
        }
        for p in ["DFString", "FString"] {
            if name.starts_with(p) {
                return Self::String;
            }
        }
        Self::Unknown
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DiscoveredFlag {
    pub rva: usize,
    pub full_name: String,
    pub flag_type: FlagValueType,
    pub value: Option<Value>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StructOffsets {
    pub pointer: usize,
    pub to_flag: usize,
    pub to_value: usize,
}

fn is_valid_addr(addr: usize) -> bool {
    (MIN_ADDR..=MAX_ADDR).contains(&addr)
}

fn read_u64(reader: &dyn MemoryReader, addr: usize) -> Option<u64> {
    if !is_valid_addr(addr) {
        return None;
    }
    let raw = reader.read_memory(addr, 8, false)?;
    if raw.len() != 8 {
        return None;
    }
    Some(u64::from_le_bytes(raw.try_into().ok()?))
}

fn read_i32(reader: &dyn MemoryReader, addr: usize) -> Option<i32> {
    if !is_valid_addr(addr) {
        return None;
    }
    let raw = reader.read_memory(addr, 4, false)?;
    if raw.len() != 4 {
        return None;
    }
    Some(i32::from_le_bytes(raw.try_into().ok()?))
}

/// Decodes a 32-byte x64 MSVC `std::string` header, reading external heap storage only when capacity >= 16.
fn decode_std_string(reader: &dyn MemoryReader, raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() < 32 {
        return None;
    }
    let length = u64::from_le_bytes(raw[16..24].try_into().ok()?) as usize;
    let capacity = u64::from_le_bytes(raw[24..32].try_into().ok()?) as usize;
    if length > MAX_STRING_LEN || length > capacity {
        return None;
    }
    if capacity < 16 {
        if capacity != 15 || length >= 16 || raw[length] != 0 {
            return None;
        }
        return Some(raw[..length].to_vec());
    }
    let data_addr = u64::from_le_bytes(raw[0..8].try_into().ok()?) as usize;
    if !is_valid_addr(data_addr) {
        return None;
    }
    let buf = reader.read_memory(data_addr, length + 1, false)?;
    if buf.len() != length + 1 || buf[length] != 0 {
        return None;
    }
    Some(buf[..length].to_vec())
}

fn is_inline_bool_string_slice(raw: &[u8]) -> bool {
    if raw.len() < 32 {
        return false;
    }
    let length = u64::from_le_bytes(raw[16..24].try_into().unwrap_or([0; 8])) as usize;
    let capacity = u64::from_le_bytes(raw[24..32].try_into().unwrap_or([0; 8])) as usize;
    capacity == 15
        && length < 16
        && raw[length] == 0
        && matches!(&raw[..length], b"True" | b"False")
}

/// Reads an x64 MSVC `std::string` (`[16B inline or 8B ptr][8B length][8B capacity]`).
pub fn read_std_string(reader: &dyn MemoryReader, addr: usize) -> Option<Vec<u8>> {
    if !is_valid_addr(addr) {
        return None;
    }
    let raw = reader.read_memory(addr, 32, false)?;
    decode_std_string(reader, &raw)
}

/// Reads a typed live FastFlag value from `abs_addr`. Refuses `FlagValueType::Unknown`.
pub fn read_typed_value(reader: &dyn MemoryReader, abs_addr: usize, flag_type: FlagValueType) -> Option<Value> {
    match flag_type {
        FlagValueType::Bool => {
            let raw = reader.read_memory(abs_addr, 1, false)?;
            Some(Value::Bool(raw[0] != 0))
        }
        FlagValueType::Int => read_i32(reader, abs_addr).map(|v| Value::Number(v.into())),
        FlagValueType::Float => {
            let raw = reader.read_memory(abs_addr, 4, false)?;
            let f = f32::from_le_bytes(raw.try_into().ok()?);
            if !f.is_finite() {
                return None;
            }
            let rounded = (f64::from(f) * 1_000_000.0).round() / 1_000_000.0;
            serde_json::Number::from_f64(rounded).map(Value::Number)
        }
        FlagValueType::String => {
            let bytes = read_std_string(reader, abs_addr)?;
            Some(Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        }
        FlagValueType::Unknown => None,
    }
}

fn probes_file() -> PathBuf {
    settings::app_dir().join("probes.json")
}

/// Loads refreshable `%APPDATA%\Muttstrap\probes.json` if valid, otherwise falls back to `DEFAULT_PROBES`.
pub fn resolve_probes(override_probes: Option<&[(String, i32)]>) -> HashMap<Vec<u8>, i32> {
    if let Some(list) = override_probes {
        if !list.is_empty() {
            return list.iter().map(|(n, v)| (n.as_bytes().to_vec(), *v)).collect();
        }
    }
    if let Ok(bytes) = fs::read(probes_file()) {
        if let Ok(Value::Array(arr)) = serde_json::from_slice::<Value>(&bytes) {
            let mut parsed = HashMap::new();
            let mut valid = !arr.is_empty();
            for item in arr {
                let Some(pair) = item.as_array() else {
                    valid = false;
                    break;
                };
                if pair.len() != 2 {
                    valid = false;
                    break;
                }
                let Some(name) = pair[0].as_str() else {
                    valid = false;
                    break;
                };
                let Some(val) = pair[1].as_i64().and_then(|n| i32::try_from(n).ok()) else {
                    valid = false;
                    break;
                };
                if name.is_empty()
                    || name.len() > 128
                    || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    valid = false;
                    break;
                }
                parsed.insert(name.as_bytes().to_vec(), val);
            }
            if valid && !parsed.is_empty() {
                return parsed;
            }
        }
    }
    DEFAULT_PROBES.iter().map(|(n, v)| (n.as_bytes().to_vec(), *v)).collect()
}

fn timed_out(deadline: Instant, cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Relaxed) || Instant::now() > deadline
}

fn walk_regions(reader: &dyn MemoryReader, start: usize, end: usize, deadline: Instant, cancel: &AtomicBool) -> Vec<MemoryRegion> {
    let mut regions = Vec::new();
    let mut cursor = start;
    for _ in 0..10_000 {
        if cursor >= end || timed_out(deadline, cancel) {
            break;
        }
        let Some(r) = reader.query_region(cursor) else { break };
        let base = if r.base != 0 { r.base } else { cursor };
        let nxt = base.saturating_add(r.size).max(cursor.saturating_add(PAGE));
        regions.push(r);
        if nxt <= cursor {
            break;
        }
        cursor = nxt;
    }
    regions
}

fn readable_spans(reader: &dyn MemoryReader, deadline: Instant, cancel: &AtomicBool) -> Vec<(usize, usize)> {
    let mut spans: Vec<(usize, usize)> = walk_regions(reader, MIN_ADDR, MAX_ADDR, deadline, cancel)
        .into_iter()
        .filter(|r| r.is_readable() && r.size > 0)
        .map(|r| (r.base, r.base.saturating_add(r.size)))
        .collect();
    spans.sort_unstable_by_key(|(s, _)| *s);
    spans
}

fn span_contains(spans: &[(usize, usize)], addr: usize, size: usize) -> bool {
    let idx = spans.partition_point(|(s, _)| *s <= addr);
    if idx == 0 {
        return false;
    }
    let (start, end) = spans[idx - 1];
    addr >= start && addr.saturating_add(size) <= end
}

const SNAPSHOT_MAX_REGION: usize = 64 * 1024 * 1024;
const TYPE_TAG_STOP: usize = 0xC8;

fn read_cached_u64(reader: &dyn MemoryReader, getter: usize, off: usize, desc_cache: &HashMap<usize, Vec<u8>>) -> Option<u64> {
    if let Some(buf) = desc_cache.get(&getter) {
        if off + 8 <= buf.len() {
            return Some(u64::from_le_bytes(buf[off..off + 8].try_into().ok()?));
        }
    }
    read_u64(reader, getter + off)
}

fn candidate_layout_hits(
    reader: &dyn MemoryReader,
    node: usize,
    expected: i32,
    base_addr: usize,
    module_end: usize,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Vec<(usize, usize)> {
    let mut hits = Vec::new();
    let Some(node_slots) = reader.read_memory(node + 0x20, 0xE0, true) else {
        return hits;
    };
    for rel_g in (0..node_slots.len().saturating_sub(7)).step_by(8) {
        if timed_out(deadline, cancel) {
            return hits;
        }
        let Ok(slice) = node_slots[rel_g..rel_g + 8].try_into() else { continue };
        let getter = u64::from_le_bytes(slice) as usize;
        if !is_valid_addr(getter) {
            continue;
        }
        let Some(getter_buf) = reader.read_memory(getter, 0x300, true) else {
            continue;
        };
        for value_off in (0..getter_buf.len().saturating_sub(7)).step_by(8) {
            let Ok(vslice) = getter_buf[value_off..value_off + 8].try_into() else { continue };
            let val_ptr = u64::from_le_bytes(vslice) as usize;
            if val_ptr < base_addr || val_ptr.saturating_add(4) > module_end {
                continue;
            }
            if read_i32(reader, val_ptr) == Some(expected) {
                hits.push((0x20 + rel_g, value_off));
            }
        }
    }
    hits
}

fn best_layout_vote(votes: &HashMap<(usize, usize), usize>, min_votes: usize) -> Option<(usize, usize)> {
    votes
        .iter()
        .filter(|(_, &cnt)| cnt >= min_votes)
        .max_by_key(|(&(to_flag, value_off), &cnt)| {
            (cnt, value_off < 0x40, std::cmp::Reverse(value_off), std::cmp::Reverse(to_flag))
        })
        .map(|(&pair, _)| pair)
}

/// Probe-independent structural fallback: checks sample nodes from the FFlag list for a consistent
/// `(to_flag, to_value)` pair whose target points into a writable module region (skipping `.rdata` vtables & inline SSO bools).
fn probe_layout_structural(
    reader: &dyn MemoryReader,
    sample_nodes: &[usize],
    writable_spans: &[(usize, usize)],
    base_addr: usize,
    module_end: usize,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Option<(usize, usize)> {
    if sample_nodes.len() < 2 || writable_spans.is_empty() {
        return None;
    }
    let first = sample_nodes[0];
    let rest = &sample_nodes[1..];
    let first_slots = reader.read_memory(first + 0x20, 0xE0, true)?;
    let mut zero_fallback: Option<(usize, usize)> = None;
    for rel_g in (0..first_slots.len().saturating_sub(7)).step_by(8) {
        if timed_out(deadline, cancel) {
            return None;
        }
        let getter0 = u64::from_le_bytes(first_slots[rel_g..rel_g + 8].try_into().ok()?) as usize;
        if !is_valid_addr(getter0) {
            continue;
        }
        let Some(g0_buf) = reader.read_memory(getter0, 0x300, true) else {
            continue;
        };
        let to_flag = 0x20 + rel_g;
        for value_off in (0..g0_buf.len().saturating_sub(7)).step_by(8) {
            let ptr0 = u64::from_le_bytes(g0_buf[value_off..value_off + 8].try_into().ok()?) as usize;
            if ptr0 < base_addr
                || ptr0.saturating_add(4) > module_end
                || !span_contains(writable_spans, ptr0, 4)
                || is_inline_bool_string_slice(g0_buf.get(value_off..).unwrap_or(&[]))
            {
                continue;
            }
            let all_agree = rest.iter().all(|&n| {
                let Some(g) = read_u64(reader, n + to_flag).map(|v| v as usize) else {
                    return false;
                };
                if !is_valid_addr(g) {
                    return false;
                }
                let Some(vp_buf) = reader.read_memory(g + value_off, 32, true) else {
                    return false;
                };
                if vp_buf.len() < 8 || is_inline_bool_string_slice(&vp_buf) {
                    return false;
                }
                let vp = u64::from_le_bytes(vp_buf[..8].try_into().unwrap_or([0; 8])) as usize;
                vp >= base_addr && vp.saturating_add(4) <= module_end && span_contains(writable_spans, vp, 4)
            });
            if all_agree {
                if value_off > 0 {
                    return Some((to_flag, value_off));
                }
                zero_fallback.get_or_insert((to_flag, value_off));
            }
        }
    }
    zero_fallback
}

#[allow(clippy::too_many_arguments)]
fn discover_map(
    reader: &dyn MemoryReader,
    map_addr: usize,
    probes: &HashMap<Vec<u8>, i32>,
    writable_spans: &[(usize, usize)],
    base_addr: usize,
    module_end: usize,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Option<(usize, usize, usize)> {
    let hdr = reader.read_memory(map_addr, 16, false)?;
    if hdr.len() != 16 {
        return None;
    }
    if u32::from_le_bytes(hdr[0..4].try_into().ok()?) as u64 != MAP_MARKER {
        return None;
    }
    let head = u64::from_le_bytes(hdr[8..16].try_into().ok()?) as usize;
    if !is_valid_addr(head) {
        return None;
    }
    let head_links = reader.read_memory(head, 16, false)?;
    if head_links.len() != 16 {
        return None;
    }
    let mut node = u64::from_le_bytes(head_links[0..8].try_into().ok()?) as usize;
    let tail = u64::from_le_bytes(head_links[8..16].try_into().ok()?) as usize;
    if node == head || !is_valid_addr(node) || !is_valid_addr(tail) {
        return None;
    }
    // Validate backward link from first node to sentinel head immediately before walking.
    if read_u64(reader, node + NODE_PREV)? as usize != head {
        return None;
    }

    let known: HashSet<&[u8]> = KNOWN_TYPES.iter().map(|(k, _)| k.as_bytes()).collect();
    let mut structural_known = Vec::new();
    let mut structural_any = Vec::new();
    let mut visited = HashSet::new();
    let mut seen_probes: HashSet<Vec<u8>> = HashSet::new();
    let mut matched_probes: HashSet<Vec<u8>> = HashSet::new();
    let mut votes: HashMap<(usize, usize), usize> = HashMap::new();
    for _ in 0..MAX_NODES {
        if node == head || timed_out(deadline, cancel) || !is_valid_addr(node) || !visited.insert(node) {
            break;
        }
        let Some(nbuf) = reader.read_memory(node, NODE_NAME + 32, false) else {
            break;
        };
        if let Some(name) = decode_std_string(reader, &nbuf[NODE_NAME..NODE_NAME + 32]) {
            if let Some(&expected) = probes.get(&name) {
                if seen_probes.insert(name.clone()) {
                    let hits = candidate_layout_hits(reader, node, expected, base_addr, module_end, deadline, cancel);
                    if !hits.is_empty() {
                        matched_probes.insert(name.clone());
                        for pair in hits {
                            *votes.entry(pair).or_insert(0) += 1;
                        }
                        if matched_probes.len() >= 2 {
                            if let Some((to_flag, to_value)) = best_layout_vote(&votes, 2) {
                                return Some((to_flag, to_value, head));
                            }
                        }
                    }
                }
            }
            if structural_known.len() < 4 && known.contains(name.as_slice()) {
                structural_known.push(node);
            } else if structural_any.len() < 4 {
                structural_any.push(node);
            }
        }
        node = u64::from_le_bytes(nbuf[NODE_NEXT..NODE_NEXT + 8].try_into().ok()?) as usize;
    }
    if node == head {
        if !votes.is_empty() {
            let best = if matched_probes.len() >= 2 {
                best_layout_vote(&votes, 2).or_else(|| best_layout_vote(&votes, 1))
            } else {
                best_layout_vote(&votes, 1)
            };
            if let Some((to_flag, to_value)) = best {
                return Some((to_flag, to_value, head));
            }
        }
        let samples = if structural_known.len() >= 2 {
            &structural_known[..]
        } else {
            &structural_any[..]
        };
        if samples.len() >= 2 {
            if let Some((to_flag, to_value)) =
                probe_layout_structural(reader, samples, writable_spans, base_addr, module_end, deadline, cancel)
            {
                return Some((to_flag, to_value, head));
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn scan_region(
    reader: &dyn MemoryReader,
    region: MemoryRegion,
    base_addr: usize,
    module_end: usize,
    probes: &HashMap<Vec<u8>, i32>,
    spans: &[(usize, usize)],
    writable_spans: &[(usize, usize)],
    tested: &mut HashSet<usize>,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Option<(usize, usize, usize, usize)> {
    let r_end = region.base.saturating_add(region.size).min(module_end);
    if r_end <= region.base {
        return None;
    }
    let total = r_end - region.base;
    let mut off = 0usize;
    while off < total {
        if timed_out(deadline, cancel) {
            return None;
        }
        let want = CHUNK.min(total - off);
        let Some(data) = reader.read_memory(region.base + off, want, true) else {
            off = off.saturating_add(PAGE);
            continue;
        };
        let (chunks, _) = data.as_chunks::<8>();
        let chunk_addr = region.base + off;
        for (idx, chunk) in chunks.iter().enumerate() {
            let candidate = u64::from_le_bytes(*chunk) as usize;
            if !is_valid_addr(candidate) {
                continue;
            }
            if tested.len() >= MAX_TESTED {
                tested.clear();
            }
            if !tested.insert(candidate) {
                continue;
            }
            if !span_contains(spans, candidate, 16) {
                continue;
            }
            if let Some((to_flag, to_value, head)) = discover_map(
                reader,
                candidate,
                probes,
                writable_spans,
                base_addr,
                module_end,
                deadline,
                cancel,
            ) {
                let pointer_rva = chunk_addr + idx * 8 - base_addr;
                return Some((pointer_rva, to_flag, to_value, head));
            }
        }
        off = off.saturating_add(data.len().max(PAGE));
    }
    None
}

fn normalise_ident(raw: &[u8]) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(raw.len() + 1);
    for &b in raw {
        if b.is_ascii_alphanumeric() {
            out.push(b as char);
        } else {
            out.push('_');
        }
    }
    if out.as_bytes()[0].is_ascii_digit() {
        out.insert(0, '_');
    }
    Some(out)
}

#[allow(clippy::too_many_arguments)]
fn walk_list(
    reader: &dyn MemoryReader,
    head: usize,
    to_flag: usize,
    to_value: usize,
    base_addr: usize,
    module_end: usize,
    deadline: Instant,
    cancel: &AtomicBool,
    desc_cache: &mut HashMap<usize, Vec<u8>>,
) -> Option<Vec<(String, usize, usize)>> {
    let mut current = read_u64(reader, head)? as usize;
    let mut visited = HashSet::new();
    let mut idents = HashSet::new();
    let mut found = Vec::new();
    let mut previous = head;
    let node_read_size = (NODE_NAME + 32).max(to_flag + 8);
    let desc_read_size = (to_value + 32).max(TYPE_TAG_STOP);

    for _ in 0..=MAX_NODES {
        if current == head {
            if read_u64(reader, head + NODE_PREV)? as usize != previous {
                return None;
            }
            return (!found.is_empty()).then_some(found);
        }
        if timed_out(deadline, cancel) || !is_valid_addr(current) || !visited.insert(current) {
            return None;
        }
        let nbuf = reader.read_memory(current, node_read_size, false)?;
        let nxt = u64::from_le_bytes(nbuf[NODE_NEXT..NODE_NEXT + 8].try_into().ok()?) as usize;
        let prev = u64::from_le_bytes(nbuf[NODE_PREV..NODE_PREV + 8].try_into().ok()?) as usize;
        if prev != previous {
            return None;
        }
        // Best-effort node extraction using single batched node read + getter descriptor read (cached for type pass).
        if let Some(name) = decode_std_string(reader, &nbuf[NODE_NAME..NODE_NAME + 32]) {
            let getter = u64::from_le_bytes(nbuf[to_flag..to_flag + 8].try_into().ok()?) as usize;
            if is_valid_addr(getter) {
                if let Some(gbuf) = reader.read_memory(getter, desc_read_size, true) {
                    if let Some(val_hdr) = gbuf.get(to_value..) {
                        if val_hdr.len() >= 8 && !is_inline_bool_string_slice(val_hdr) {
                            let val_ptr = u64::from_le_bytes(val_hdr[0..8].try_into().ok()?) as usize;
                            if val_ptr >= base_addr && val_ptr < module_end {
                                if let Some(ident) = normalise_ident(&name) {
                                    if idents.insert(ident.clone()) {
                                        found.push((ident, val_ptr - base_addr, getter));
                                        desc_cache.insert(getter, gbuf);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        previous = current;
        current = nxt;
    }
    None
}

fn kind_to_type(kind: u64) -> Option<FlagValueType> {
    match kind {
        1 | 3 => Some(FlagValueType::Int),
        2 => Some(FlagValueType::String),
        4 => Some(FlagValueType::Bool),
        5 => Some(FlagValueType::Float),
        _ => None,
    }
}

fn kind_to_word(kind: u64) -> Option<&'static str> {
    match kind {
        1 => Some("Log"),
        2 => Some("String"),
        3 => Some("Int"),
        4 => Some("Flag"),
        5 => Some("Float"),
        _ => None,
    }
}

fn scope_to_prefix(scope: u64) -> Option<&'static str> {
    match scope {
        1 => Some("F"),
        2 => Some("DF"),
        4 => Some("SF"),
        _ => None,
    }
}

fn detect_type_tag(reader: &dyn MemoryReader, getters: &[usize], desc_cache: &HashMap<usize, Vec<u8>>) -> Option<usize> {
    if getters.is_empty() {
        return None;
    }
    for off in (0x80..TYPE_TAG_STOP).step_by(8) {
        let mut good = 0usize;
        for &getter in getters {
            if let Some(tag) = read_cached_u64(reader, getter, off, desc_cache) {
                if kind_to_type(tag >> 32).is_some() && scope_to_prefix(tag & 0xFFFF_FFFF).is_some() {
                    good += 1;
                }
            }
        }
        if good * 100 >= getters.len() * 95 {
            return Some(off);
        }
    }
    None
}

fn types_from_vtables(
    reader: &dyn MemoryReader,
    found: &[(String, usize, usize)],
    desc_cache: &HashMap<usize, Vec<u8>>,
) -> Vec<(String, usize, FlagValueType, String)> {
    let known: HashMap<&str, FlagValueType> = KNOWN_TYPES.iter().copied().collect();
    let mut vtables = Vec::with_capacity(found.len());
    let mut votes: HashMap<u64, HashMap<FlagValueType, usize>> = HashMap::new();

    for (ident, _, getter) in found {
        let vt = read_cached_u64(reader, *getter, 0, desc_cache);
        vtables.push(vt);
        if let (Some(v), Some(&ft)) = (vt, known.get(ident.as_str())) {
            *votes.entry(v).or_default().entry(ft).or_insert(0) += 1;
        }
    }

    let mut labels = HashMap::new();
    for (vt, tally) in votes {
        let total: usize = tally.values().sum();
        if let Some((&ft, &best)) = tally.iter().max_by_key(|(_, &c)| c) {
            if best >= MIN_LABEL_VOTES && best * 5 >= total * 4 {
                labels.insert(vt, ft);
            }
        }
    }

    found
        .iter()
        .enumerate()
        .map(|(idx, (ident, rva, _))| {
            let ftype = vtables[idx]
                .and_then(|v| labels.get(&v).copied())
                .unwrap_or(FlagValueType::Unknown);
            (ident.clone(), *rva, ftype, ident.clone())
        })
        .collect()
}

fn resolve_types(
    reader: &dyn MemoryReader,
    found: &[(String, usize, usize)],
    desc_cache: &HashMap<usize, Vec<u8>>,
) -> Vec<(String, usize, FlagValueType, String)> {
    let sample: Vec<usize> = found.iter().take(400).map(|(_, _, g)| *g).collect();
    let Some(tag_off) = detect_type_tag(reader, &sample, desc_cache) else {
        return types_from_vtables(reader, found, desc_cache);
    };

    let known: HashMap<&str, FlagValueType> = KNOWN_TYPES.iter().copied().collect();
    let mut out = Vec::with_capacity(found.len());
    let mut disagreements = 0usize;
    for (ident, rva, getter) in found {
        let mut ftype = FlagValueType::Unknown;
        let mut full = ident.clone();
        if let Some(tag) = read_cached_u64(reader, *getter, tag_off, desc_cache) {
            let kind = tag >> 32;
            let scope = tag & 0xFFFF_FFFF;
            if let (Some(ft), Some(word), Some(prefix)) = (kind_to_type(kind), kind_to_word(kind), scope_to_prefix(scope)) {
                ftype = ft;
                full = format!("{prefix}{word}{ident}");
            }
        }
        if ftype != FlagValueType::Unknown {
            if let Some(&want) = known.get(ident.as_str()) {
                if want != ftype {
                    disagreements += 1;
                }
            }
        }
        out.push((ident.clone(), *rva, ftype, full));
    }

    if disagreements > 0 {
        return types_from_vtables(reader, found, desc_cache);
    }
    out
}

/// Discovers all module-relative FFlag RVAs and struct offsets straight from a running Roblox client.
pub fn discover_offsets(
    reader: &dyn MemoryReader,
    base_addr: usize,
    module_size: usize,
    probes_override: Option<&[(String, i32)]>,
    timeout: Duration,
    cancel: &AtomicBool,
    enforce_rva_min: bool,
) -> Option<(HashMap<String, DiscoveredFlag>, StructOffsets)> {
    if !is_valid_addr(base_addr) {
        return None;
    }
    let mod_size = if module_size == 0 { FALLBACK_MODULE_SIZE } else { module_size };
    let module_end = base_addr.saturating_add(mod_size);
    let deadline = Instant::now() + timeout;
    let probes = resolve_probes(probes_override);

    let spans = readable_spans(reader, deadline, cancel);
    if spans.is_empty() {
        return None;
    }
    let module_regions: Vec<MemoryRegion> = walk_regions(reader, base_addr, module_end, deadline, cancel)
        .into_iter()
        .filter(MemoryRegion::is_readable)
        .collect();
    let mut ordered = Vec::with_capacity(module_regions.len());
    ordered.extend(module_regions.iter().copied().filter(MemoryRegion::is_writable_image));
    ordered.extend(module_regions.iter().copied().filter(|r| !r.is_writable_image()));
    let mut writable_spans: Vec<(usize, usize)> = module_regions
        .iter()
        .filter(|r| r.is_writable_image())
        .map(|r| (r.base, r.base.saturating_add(r.size)))
        .collect();
    writable_spans.sort_unstable_by_key(|s| s.0);
    if writable_spans.is_empty() {
        writable_spans = module_regions
            .iter()
            .map(|r| (r.base, r.base.saturating_add(r.size)))
            .collect();
        writable_spans.sort_unstable_by_key(|s| s.0);
    }

    let mut tested = HashSet::new();
    let mut hit = None;
    for region in ordered {
        hit = scan_region(
            reader,
            region,
            base_addr,
            module_end,
            &probes,
            &spans,
            &writable_spans,
            &mut tested,
            deadline,
            cancel,
        );
        if hit.is_some() {
            break;
        }
    }
    let (pointer_rva, to_flag, to_value, head) = hit?;

    let mut desc_cache: HashMap<usize, Vec<u8>> = HashMap::new();
    let mut walked = None;
    for _ in 0..WALK_ATTEMPTS {
        desc_cache.clear();
        walked = walk_list(
            reader,
            head,
            to_flag,
            to_value,
            base_addr,
            module_end,
            deadline,
            cancel,
            &mut desc_cache,
        );
        if walked.is_some() {
            break;
        }
    }
    let raw_found = walked?;
    let typed = resolve_types(reader, &raw_found, &desc_cache);

    let rva_ceiling = RVA_MAX.max(mod_size);
    let mut flags = HashMap::new();
    for (ident, rva, ftype, full_name) in typed {
        if enforce_rva_min && !(RVA_MIN..=rva_ceiling).contains(&rva) {
            continue;
        }
        let clean = crate::fastflags::clean_flag_name(&ident);
        flags.entry(clean).or_insert_with(|| DiscoveredFlag {
            rva,
            flag_type: if ftype != FlagValueType::Unknown {
                ftype
            } else {
                FlagValueType::from_name(&full_name)
            },
            full_name,
            value: None,
        });
    }
    if flags.is_empty() {
        return None;
    }
    Some((
        flags,
        StructOffsets {
            pointer: pointer_rva,
            to_flag,
            to_value,
        },
    ))
}

fn snapshot_flag_regions(
    reader: &dyn MemoryReader,
    base_addr: usize,
    flags: &HashMap<String, DiscoveredFlag>,
) -> Vec<(usize, usize, Vec<u8>)> {
    let mut addrs: Vec<usize> = flags
        .values()
        .filter(|info| info.flag_type != FlagValueType::Unknown)
        .map(|info| base_addr.saturating_add(info.rva))
        .filter(|&a| is_valid_addr(a))
        .collect();
    addrs.sort_unstable();
    addrs.dedup();
    if addrs.is_empty() {
        return Vec::new();
    }
    let mut snaps: Vec<(usize, usize, Vec<u8>)> = Vec::new();
    let mut covered_end = 0usize;
    for addr in addrs {
        if addr < covered_end {
            continue;
        }
        let Some(region) = reader.query_region(addr) else { continue };
        if !region.is_readable() || region.size == 0 || region.size > SNAPSHOT_MAX_REGION {
            continue;
        }
        if let Some(data) = reader.read_memory(region.base, region.size, true) {
            if !data.is_empty() {
                let end = region.base.saturating_add(data.len());
                snaps.push((region.base, end, data));
                covered_end = end;
            }
        }
    }
    snaps
}

fn read_typed_from_snapshot(
    reader: &dyn MemoryReader,
    snaps: &[(usize, usize, Vec<u8>)],
    abs_addr: usize,
    flag_type: FlagValueType,
) -> Option<Value> {
    let idx = snaps.partition_point(|(s, _, _)| *s <= abs_addr);
    if idx > 0 {
        let (s, e, buf) = &snaps[idx - 1];
        if abs_addr >= *s && abs_addr < *e {
            let off = abs_addr - *s;
            let val = match flag_type {
                FlagValueType::Bool if off < buf.len() => Some(Value::Bool(buf[off] != 0)),
                FlagValueType::Int if off + 4 <= buf.len() => {
                    Some(Value::Number(i32::from_le_bytes(buf[off..off + 4].try_into().ok()?).into()))
                }
                FlagValueType::Float if off + 4 <= buf.len() => {
                    let f = f32::from_le_bytes(buf[off..off + 4].try_into().ok()?);
                    if !f.is_finite() {
                        return None;
                    }
                    let rounded = (f64::from(f) * 1_000_000.0).round() / 1_000_000.0;
                    serde_json::Number::from_f64(rounded).map(Value::Number)
                }
                FlagValueType::String if off + 32 <= buf.len() => decode_std_string(reader, &buf[off..off + 32])
                    .map(|bytes| Value::String(String::from_utf8_lossy(&bytes).into_owned())),
                _ => None,
            };
            if val.is_some() {
                return val;
            }
        }
    }
    read_typed_value(reader, abs_addr, flag_type)
}

/// Reads current typed values for every discovered flag via contiguous region snapshots
/// (call BEFORE writing any live flags to capture untouched shipped defaults!).
pub fn read_all_values(reader: &dyn MemoryReader, base_addr: usize, flags: &mut HashMap<String, DiscoveredFlag>) -> usize {
    let snaps = snapshot_flag_regions(reader, base_addr, flags);
    let mut count = 0usize;
    for info in flags.values_mut() {
        let abs = base_addr.saturating_add(info.rva);
        if let Some(val) = read_typed_from_snapshot(reader, &snaps, abs, info.flag_type) {
            info.value = Some(val);
            count += 1;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_IMAGE, PAGE_READWRITE};

    struct MockMemory {
        base: usize,
        buf: Vec<u8>,
    }

    impl MockMemory {
        fn new(base: usize, size: usize) -> Self {
            Self { base, buf: vec![0u8; size] }
        }
        fn write_u64(&mut self, addr: usize, v: u64) {
            let o = addr - self.base;
            self.buf[o..o + 8].copy_from_slice(&v.to_le_bytes());
        }
        fn write_i32(&mut self, addr: usize, v: i32) {
            let o = addr - self.base;
            self.buf[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        fn write_u8(&mut self, addr: usize, v: u8) {
            self.buf[addr - self.base] = v;
        }
        fn write_std_string(&mut self, addr: usize, s: &str, heap_slot: Option<usize>) {
            let bytes = s.as_bytes();
            let o = addr - self.base;
            if bytes.len() < 16 && heap_slot.is_none() {
                self.buf[o..o + bytes.len()].copy_from_slice(bytes);
                self.buf[o + bytes.len()] = 0;
                self.write_u64(addr + 16, bytes.len() as u64);
                self.write_u64(addr + 24, 15);
            } else {
                let h = heap_slot.expect("heap_slot needed for >= 16 bytes");
                let ho = h - self.base;
                self.buf[ho..ho + bytes.len()].copy_from_slice(bytes);
                self.buf[ho + bytes.len()] = 0;
                self.write_u64(addr, h as u64);
                self.write_u64(addr + 16, bytes.len() as u64);
                self.write_u64(addr + 24, (bytes.len() + 16) as u64);
            }
        }
    }

    impl MemoryReader for MockMemory {
        fn read_memory(&self, addr: usize, size: usize, allow_partial: bool) -> Option<Vec<u8>> {
            if addr < self.base || addr >= self.base + self.buf.len() {
                return None;
            }
            let start = addr - self.base;
            let avail = self.buf.len() - start;
            if avail < size && !allow_partial {
                return None;
            }
            let take = avail.min(size);
            Some(self.buf[start..start + take].to_vec())
        }

        fn query_region(&self, addr: usize) -> Option<MemoryRegion> {
            let end = self.base + self.buf.len();
            if addr >= end {
                return None;
            }
            if addr < self.base {
                return Some(MemoryRegion {
                    base: addr,
                    size: self.base - addr,
                    state: 0,
                    protect: 0,
                    kind: 0,
                });
            }
            Some(MemoryRegion {
                base: self.base,
                size: self.buf.len(),
                state: MEM_COMMIT,
                protect: PAGE_READWRITE,
                kind: MEM_IMAGE,
            })
        }
    }

    #[test]
    fn discovers_flags_types_and_values_from_synthetic_memory() {
        let base = 0x0001_0000_0000usize;
        let mut mem = MockMemory::new(base, 0x20000);

        // Layout:
        // base+0x1000: pointer to map struct (base+0x2000)
        // base+0x2000: map struct { u64 marker=0x3F800000, u64 head=base+0x3000 }
        // base+0x3000: sentinel head node { next=node1, prev=node2 }
        // base+0x4000: node1 ("MaxClients", probe int=1023, kind=3 Int, scope=2 DF)
        // base+0x4200: node2 ("DebugDisplayFPS", bool=true, kind=4 Flag, scope=1 F)
        let map_addr = base + 0x2000;
        let head = base + 0x3000;
        let node1 = base + 0x4000;
        let node2 = base + 0x4200;
        let getter1 = base + 0x5000;
        let getter2 = base + 0x5200;
        let val1 = base + 0x6000;
        let val2 = base + 0x6010;
        let to_flag = 0x38usize;
        let to_value = 0x40usize;
        let tag_off = 0x90usize;

        mem.write_u64(base + 0x1000, map_addr as u64);
        mem.write_u64(map_addr, MAP_MARKER);
        mem.write_u64(map_addr + 8, head as u64);

        // Sentinel head
        mem.write_u64(head + NODE_NEXT, node1 as u64);
        mem.write_u64(head + NODE_PREV, node2 as u64);

        // Node 1: MaxClients (DFInt, 1023)
        mem.write_u64(node1 + NODE_NEXT, node2 as u64);
        mem.write_u64(node1 + NODE_PREV, head as u64);
        mem.write_std_string(node1 + NODE_NAME, "MaxClients", None);
        mem.write_u64(node1 + to_flag, getter1 as u64);
        mem.write_u64(getter1 + to_value, val1 as u64);
        mem.write_u64(getter1 + tag_off, (3u64 << 32) | 2u64); // Int + DF
        mem.write_i32(val1, 1023);

        // Node 2: DebugDisplayFPS (FFlag, true)
        mem.write_u64(node2 + NODE_NEXT, head as u64);
        mem.write_u64(node2 + NODE_PREV, node1 as u64);
        mem.write_std_string(node2 + NODE_NAME, "DebugDisplayFPS", None);
        mem.write_u64(node2 + to_flag, getter2 as u64);
        mem.write_u64(getter2 + to_value, val2 as u64);
        mem.write_u64(getter2 + tag_off, (4u64 << 32) | 1u64); // Flag + F
        mem.write_u8(val2, 1);

        let cancel = AtomicBool::new(false);
        let (mut flags, structs) =
            discover_offsets(&mem, base, 0x20000, None, Duration::from_secs(5), &cancel, false)
                .expect("synthetic discovery should succeed");

        assert_eq!(structs.pointer, 0x1000);
        assert_eq!(structs.to_flag, to_flag);
        assert_eq!(structs.to_value, to_value);
        assert_eq!(flags.len(), 2);
        assert_eq!(flags["MaxClients"].full_name, "DFIntMaxClients");
        assert_eq!(flags["MaxClients"].flag_type, FlagValueType::Int);
        assert_eq!(flags["DebugDisplayFPS"].full_name, "FFlagDebugDisplayFPS");
        assert_eq!(flags["DebugDisplayFPS"].flag_type, FlagValueType::Bool);

        let read_cnt = read_all_values(&mem, base, &mut flags);
        assert_eq!(read_cnt, 2);
        assert_eq!(flags["MaxClients"].value, Some(Value::Number(1023.into())));
        assert_eq!(flags["DebugDisplayFPS"].value, Some(Value::Bool(true)));
    }

    #[test]
    fn discovers_via_32bit_marker_and_structural_fallback_without_probes() {
        let base = 0x0001_0000_0000usize;
        let mut mem = MockMemory::new(base, 0x20000);
        let map_addr = base + 0x2000;
        let head = base + 0x3000;
        let node1 = base + 0x4000;
        let node2 = base + 0x4200;
        let getter1 = base + 0x5000;
        let getter2 = base + 0x5200;
        let val1 = base + 0x6000;
        let val2 = base + 0x6010;
        let to_flag = 0x48usize;
        let to_value = 0x50usize;
        let tag_off = 0x98usize;

        mem.write_u64(base + 0x1000, map_addr as u64);
        // Upper 32 bits carry unrelated padding while lower 32 bits match MAP_MARKER (1.0f).
        mem.write_u64(map_addr, 0xDEAD_BEEF_0000_0000 | MAP_MARKER);
        mem.write_u64(map_addr + 8, head as u64);

        mem.write_u64(head + NODE_NEXT, node1 as u64);
        mem.write_u64(head + NODE_PREV, node2 as u64);

        mem.write_u64(node1 + NODE_NEXT, node2 as u64);
        mem.write_u64(node1 + NODE_PREV, head as u64);
        mem.write_std_string(node1 + NODE_NAME, "ShiftFlagA", None);
        mem.write_u64(node1 + to_flag, getter1 as u64);
        mem.write_u64(getter1 + to_value, val1 as u64);
        mem.write_u64(getter1 + tag_off, (4u64 << 32) | 1u64);
        mem.write_u8(val1, 1);

        mem.write_u64(node2 + NODE_NEXT, head as u64);
        mem.write_u64(node2 + NODE_PREV, node1 as u64);
        mem.write_std_string(node2 + NODE_NAME, "CustomShiftFlagB", Some(base + 0x7000));
        mem.write_u64(node2 + to_flag, getter2 as u64);
        mem.write_u64(getter2 + to_value, val2 as u64);
        mem.write_u64(getter2 + tag_off, (3u64 << 32) | 2u64);
        mem.write_i32(val2, 77);

        // Pass an empty probe override to force probe-independent structural fallback.
        let empty_probes: [(String, i32); 0] = [];
        let cancel = AtomicBool::new(false);
        let (flags, structs) = discover_offsets(
            &mem,
            base,
            0x20000,
            Some(&empty_probes),
            Duration::from_secs(5),
            &cancel,
            false,
        )
        .expect("structural fallback discovery should succeed even with 0 probe matches");

        assert_eq!(structs.to_flag, to_flag);
        assert_eq!(structs.to_value, to_value);
        assert_eq!(flags["ShiftFlagA"].rva, 0x6000);
        assert_eq!(flags["CustomShiftFlagB"].flag_type, FlagValueType::Int);
        assert_eq!(DEFAULT_PROBES.len(), 8);

        let mut votes = HashMap::new();
        votes.insert((0x20, 0x50), 1);
        votes.insert((0x28, 0x10), 2);
        assert_eq!(best_layout_vote(&votes, 2), Some((0x28, 0x10)));
    }
}
