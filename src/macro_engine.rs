//! Foreground-only Win32 Macro Engine (`WH_KEYBOARD_LL` + `SendInput`, `dwExtraInfo = 0x4D535452`).
//!
//! Strict safety guarantees:
//! - Foreground-only: actions execute ONLY while `RobloxPlayerBeta.exe` owns the foreground window.
//! - Own-input marker (`OWN_INPUT_MARKER = 0x4D535452`) prevents hook re-entry loops.
//! - Physical-key respect: `key_up` and `release_all` NEVER lift a key the user is physically holding.
//! - Focus-loss abort + RAII `ReleaseGuard`: `wait_checked` polls every 2 ms; aborting immediately
//!   lifts every macro-held key and mouse button.
//! - ZERO `NtSuspendProcess`, ZERO `BlockInput`, ZERO CPU core throttling, ZERO `GetPixel` / screen
//!   reading, ZERO memory writes. Unit tests use `MockInputSink` (zero real OS `SendInput`).
use crate::log;
use crate::settings::{self, Settings};
use crate::win::hook::{self, HookBinding, HookEvent, HookHandle, Win32InputSink};
use crate::{AppWindow, ComboItem, MacroState};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const LOG_CAT: &str = "Macro";

/// Magic tag written to `dwExtraInfo` on every synthetic `SendInput` event (`"MSTR"`).
pub const OWN_INPUT_MARKER: usize = 0x4D535452;

const WAIT_SLICE: Duration = Duration::from_millis(2);
const DEFAULT_TAP_HOLD_MS: u64 = 35;
const TAP_GAP_MS: u64 = 8;
const CLICK_HOLD_MS: u64 = 20;
const MOVE_PAUSE_MS: u64 = 2;

// ---- Testable Input & Physical Key Abstractions ----

/// Sink for synthetic keyboard & mouse input plus foreground focus checks.
pub trait InputSink: Send + Sync {
    fn send_key(&self, vk: u16, scan: u16, extended: bool, key_up: bool);
    fn send_mouse_click_step(&self, down: bool);
    fn send_mouse_move_rel(&self, dx: i32, dy: i32);
    fn is_roblox_foreground(&self) -> bool;
    /// Optional notification invoked at the end of `release_all` (used by `MockInputSink`).
    fn on_release_all(&self) {}
}

/// Source of physical (non-swallowed) user key hold state.
pub trait PhysicalKeySource: Send + Sync {
    fn is_physically_held(&self, vk: u16) -> bool;
}

/// Production physical key source reading the lock-free `WH_KEYBOARD_LL` table.
pub struct Win32PhysicalKeys;

impl PhysicalKeySource for Win32PhysicalKeys {
    fn is_physically_held(&self, vk: u16) -> bool {
        hook::is_physically_held_global(vk)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbortReason {
    FocusLost,
    Stopped,
}

/// Runtime runner executing macro primitives against any `InputSink` with RAII `ReleaseGuard`.
pub struct MacroRunner<'a> {
    sink: &'a dyn InputSink,
    phys: &'a dyn PhysicalKeySource,
    stop_flag: &'a AtomicBool,
    held_keys: Mutex<Vec<u16>>,
    mouse_down: AtomicBool,
}

impl<'a> MacroRunner<'a> {
    pub fn new(sink: &'a dyn InputSink, phys: &'a dyn PhysicalKeySource, stop_flag: &'a AtomicBool) -> Self {
        Self { sink, phys, stop_flag, held_keys: Mutex::new(Vec::new()), mouse_down: AtomicBool::new(false) }
    }

    pub fn is_aborted(&self) -> Option<AbortReason> {
        if self.stop_flag.load(Ordering::Relaxed) {
            Some(AbortReason::Stopped)
        } else if !self.sink.is_roblox_foreground() {
            Some(AbortReason::FocusLost)
        } else {
            None
        }
    }

    pub fn key_down(&self, vk: u16) {
        if self.phys.is_physically_held(vk) {
            return;
        }
        let mut held = self.held_keys.lock().unwrap();
        if !held.contains(&vk) {
            held.push(vk);
        }
        drop(held);
        let (scan, ext) = hook::vk_to_scan(vk);
        self.sink.send_key(vk, scan, ext, false);
    }

    pub fn key_up(&self, vk: u16) {
        {
            let mut held = self.held_keys.lock().unwrap();
            held.retain(|&k| k != vk);
        }
        // NEVER lift a key the user is physically holding!
        if self.phys.is_physically_held(vk) {
            return;
        }
        let (scan, ext) = hook::vk_to_scan(vk);
        self.sink.send_key(vk, scan, ext, true);
    }

    pub fn mouse_down(&self) {
        self.mouse_down.store(true, Ordering::Relaxed);
        self.sink.send_mouse_click_step(true);
    }

    pub fn mouse_up(&self) {
        if self.mouse_down.swap(false, Ordering::Relaxed) {
            self.sink.send_mouse_click_step(false);
        }
    }

    /// Focus-checked wait polling `stop_flag || !sink.is_roblox_foreground()` every 2 ms.
    pub fn wait_checked(&self, ms: u64) -> Result<(), AbortReason> {
        if let Some(reason) = self.is_aborted() {
            return Err(reason);
        }
        if ms == 0 {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_millis(ms);
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Ok(());
            }
            let slice = (deadline - now).min(WAIT_SLICE);
            thread::sleep(slice);
            if let Some(reason) = self.is_aborted() {
                return Err(reason);
            }
        }
    }

    pub fn tap(&self, vk: u16, hold_ms: u64) -> Result<(), AbortReason> {
        if let Some(reason) = self.is_aborted() {
            return Err(reason);
        }
        if self.phys.is_physically_held(vk) {
            return self.wait_checked(hold_ms.saturating_add(TAP_GAP_MS));
        }
        self.key_down(vk);
        self.wait_checked(hold_ms)?;
        self.key_up(vk);
        self.wait_checked(TAP_GAP_MS)
    }

    pub fn click(&self) -> Result<(), AbortReason> {
        if let Some(reason) = self.is_aborted() {
            return Err(reason);
        }
        self.mouse_down();
        self.wait_checked(CLICK_HOLD_MS)?;
        self.mouse_up();
        Ok(())
    }

    pub fn move_rel(&self, dx: i32, dy: i32) -> Result<(), AbortReason> {
        if let Some(reason) = self.is_aborted() {
            return Err(reason);
        }
        self.sink.send_mouse_move_rel(dx, dy);
        self.wait_checked(MOVE_PAUSE_MS)
    }

    /// Lifts every key and mouse button still held by the macro, strictly respecting physical keys.
    pub fn release_all(&self) {
        let keys: Vec<u16> = {
            let mut held = self.held_keys.lock().unwrap();
            std::mem::take(&mut *held)
        };
        for vk in keys.into_iter().rev() {
            if !self.phys.is_physically_held(vk) {
                let (scan, ext) = hook::vk_to_scan(vk);
                self.sink.send_key(vk, scan, ext, true);
            }
        }
        if self.mouse_down.swap(false, Ordering::Relaxed) {
            self.sink.send_mouse_click_step(false);
        }
        self.sink.on_release_all();
    }
}

/// RAII guard guaranteeing `release_all` executes on every exit path (normal, focus loss, stop).
pub struct ReleaseGuard<'a, 'r> {
    runner: &'r MacroRunner<'a>,
}

impl<'a, 'r> ReleaseGuard<'a, 'r> {
    pub fn new(runner: &'r MacroRunner<'a>) -> Self {
        Self { runner }
    }
}

impl Drop for ReleaseGuard<'_, '_> {
    fn drop(&mut self) {
        self.runner.release_all();
    }
}

// ---- Key, Hotkey, and Script Parsing ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedHotkey {
    pub vk: u16,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

/// Parses key names (letters, digits, `F1`..`F24`, `SPACE`, `ENTER`, `TAB`, `ESC`, `SHIFT`, `CTRL`, `ALT`, arrows, etc.).
pub fn parse_key(raw: &str) -> Option<u16> {
    let up = raw.trim().to_ascii_uppercase();
    if up.is_empty() {
        return None;
    }
    if up.len() == 1 {
        let b = up.as_bytes()[0];
        if b.is_ascii_uppercase() || b.is_ascii_digit() {
            return Some(u16::from(b));
        }
    }
    if let Some(num_str) = up.strip_prefix('F') {
        if let Ok(n) = num_str.parse::<u16>() {
            if (1..=24).contains(&n) {
                return Some(0x6F + n); // VK_F1 = 0x70
            }
        }
    }
    let vk = match up.as_str() {
        "LBUTTON" | "M1" | "MOUSE1" => 0x01,
        "RBUTTON" | "M2" | "MOUSE2" => 0x02,
        "MBUTTON" | "M3" | "MOUSE3" => 0x04,
        "XBUTTON1" | "M4" | "MOUSE4" => 0x05,
        "XBUTTON2" | "M5" | "MOUSE5" => 0x06,
        "BACKSPACE" | "BS" | "BACK" => 0x08,
        "TAB" => 0x09,
        "ENTER" | "RETURN" => 0x0D,
        "SHIFT" => 0x10,
        "LSHIFT" => 0xA0,
        "RSHIFT" => 0xA1,
        "CTRL" | "CONTROL" => 0x11,
        "LCTRL" => 0xA2,
        "RCTRL" => 0xA3,
        "ALT" | "MENU" => 0x12,
        "LALT" => 0xA4,
        "RALT" => 0xA5,
        "CAPSLOCK" | "CAPS" => 0x14,
        "ESC" | "ESCAPE" => 0x1B,
        "SPACE" | "SPACEBAR" => 0x20,
        "PAGEUP" | "PGUP" => 0x21,
        "PAGEDOWN" | "PGDN" => 0x22,
        "END" => 0x23,
        "HOME" => 0x24,
        "LEFT" => 0x25,
        "UP" => 0x26,
        "RIGHT" => 0x27,
        "DOWN" => 0x28,
        "INSERT" | "INS" => 0x2D,
        "DELETE" | "DEL" => 0x2E,
        "SEMICOLON" | ";" => 0xBA,
        "EQUALS" | "=" => 0xBB,
        "COMMA" | "," => 0xBC,
        "MINUS" | "-" => 0xBD,
        "PERIOD" | "." => 0xBE,
        "SLASH" | "/" => 0xBF,
        "GRAVE" | "`" | "TILDE" => 0xC0,
        "LBRACKET" | "[" => 0xDB,
        "BACKSLASH" | "\\" => 0xDC,
        "RBRACKET" | "]" => 0xDD,
        "QUOTE" | "'" => 0xDE,
        _ => return None,
    };
    Some(vk)
}

pub fn is_mouse_vk(vk: u16) -> bool {
    matches!(vk, 0x01 | 0x02 | 0x04 | 0x05 | 0x06)
}

/// Parses a hotkey string such as `"Q"`, `"F6"`, or `"Ctrl+Shift+R"`.
pub fn parse_hotkey(raw: &str) -> Option<ParsedHotkey> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut ctrl = false;
    let mut shift = false;
    let mut alt = false;
    let mut main_vk: Option<u16> = None;
    for part in trimmed.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        if part.eq_ignore_ascii_case("ctrl") || part.eq_ignore_ascii_case("control") {
            ctrl = true;
        } else if part.eq_ignore_ascii_case("shift") {
            shift = true;
        } else if part.eq_ignore_ascii_case("alt") {
            alt = true;
        } else {
            main_vk = parse_key(part);
        }
    }
    let vk = main_vk?;
    Some(ParsedHotkey { vk, ctrl, shift, alt })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptOp {
    Click,
    KeyDown(u16),
    KeyUp(u16),
    Tap(u16, u64),
    Wait(u64),
    MoveRel(i32, i32),
}

/// Parses a space-separated macro script:
/// - `c` (20ms left click)
/// - `d<key>` (key down)
/// - `u<key>` (key up)
/// - `t<key>[,ms]` (tap, default 35ms + 8ms gap)
/// - `w<ms>` (focus-checked wait)
/// - `m<dx>,<dy>` (relative mouse move + 2ms)
pub fn parse_script(text: &str) -> Result<Vec<ScriptOp>, String> {
    let mut ops = Vec::new();
    for tok in text.split_whitespace() {
        let mut chars = tok.chars();
        let Some(cmd) = chars.next() else { continue };
        let rest = chars.as_str();
        match cmd.to_ascii_lowercase() {
            'c' if rest.is_empty() => ops.push(ScriptOp::Click),
            'd' => {
                let vk = parse_key(rest).ok_or_else(|| format!("Invalid key in token '{tok}'"))?;
                ops.push(ScriptOp::KeyDown(vk));
            }
            'u' => {
                let vk = parse_key(rest).ok_or_else(|| format!("Invalid key in token '{tok}'"))?;
                ops.push(ScriptOp::KeyUp(vk));
            }
            't' => {
                let (key_part, ms) = match rest.split_once(',') {
                    Some((k, m)) => {
                        let hold = m.parse::<u64>().map_err(|_| format!("Invalid hold ms in token '{tok}'"))?;
                        (k, hold.min(5_000))
                    }
                    None => (rest, DEFAULT_TAP_HOLD_MS),
                };
                let vk = parse_key(key_part).ok_or_else(|| format!("Invalid key in token '{tok}'"))?;
                ops.push(ScriptOp::Tap(vk, ms));
            }
            'w' => {
                let ms = rest.parse::<u64>().map_err(|_| format!("Invalid wait ms in token '{tok}'"))?;
                ops.push(ScriptOp::Wait(ms.min(10_000)));
            }
            'm' => {
                let (dx_s, dy_s) = rest.split_once(',').ok_or_else(|| format!("Invalid move token '{tok}'"))?;
                let dx = dx_s.parse::<i32>().map_err(|_| format!("Invalid dx in token '{tok}'"))?;
                let dy = dy_s.parse::<i32>().map_err(|_| format!("Invalid dy in token '{tok}'"))?;
                ops.push(ScriptOp::MoveRel(dx, dy));
            }
            _ => return Err(format!("Unknown script token '{tok}'")),
        }
    }
    Ok(ops)
}

/// Runs a macro script against `runner` with RAII `ReleaseGuard` guaranteeing `release_all` on exit.
pub fn run_script(runner: &MacroRunner<'_>, script: &str) -> Result<(), AbortReason> {
    let ops = match parse_script(script) {
        Ok(o) => o,
        Err(_) => {
            runner.release_all();
            return Ok(());
        }
    };
    let _guard = ReleaseGuard::new(runner);
    if let Some(reason) = runner.is_aborted() {
        return Err(reason);
    }
    for op in ops {
        if let Some(reason) = runner.is_aborted() {
            return Err(reason);
        }
        match op {
            ScriptOp::Click => runner.click()?,
            ScriptOp::KeyDown(vk) => runner.key_down(vk),
            ScriptOp::KeyUp(vk) => runner.key_up(vk),
            ScriptOp::Tap(vk, ms) => runner.tap(vk, ms)?,
            ScriptOp::Wait(ms) => runner.wait_checked(ms)?,
            ScriptOp::MoveRel(dx, dy) => runner.move_rel(dx, dy)?,
        }
    }
    Ok(())
}

/// Runs the Volleyball 4.2 repeat-tap sequence with RAII `ReleaseGuard`.
pub fn run_repeat_tap(runner: &MacroRunner<'_>, vk: u16, delay_ms: u32, count: u32) -> Result<(), AbortReason> {
    let _guard = ReleaseGuard::new(runner);
    let count = count.clamp(1, 50);
    let delay = u64::from(delay_ms.clamp(10, 500));
    for i in 0..count {
        runner.tap(vk, 20)?;
        if i + 1 < count {
            runner.wait_checked(delay)?;
        }
    }
    Ok(())
}

// ---- Persisted Config (`%APPDATA%\Muttstrap\macros.json`) ----

pub const GAME_IDS: [&str; 4] = ["volleyball42", "tsb", "bladeball", "bloxfruits"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VolleyballConfig {
    pub hotkey: String,
    pub delay_ms: u32,
    pub count: u32,
}

impl Default for VolleyballConfig {
    fn default() -> Self {
        Self { hotkey: "Q".into(), delay_ms: 50, count: 10 }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TsbCombo {
    pub id: String,
    pub name: String,
    pub hotkey: String,
    pub script: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BladeBallMode {
    #[default]
    Toggle,
    Hold,
}

impl BladeBallMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Toggle => "Toggle",
            Self::Hold => "Hold",
        }
    }

    pub fn from_label(s: &str) -> Self {
        if s.eq_ignore_ascii_case("Hold") { Self::Hold } else { Self::Toggle }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BladeBallAction {
    #[default]
    Mouse,
    Key,
}

impl BladeBallAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Mouse => "Mouse",
            Self::Key => "Key",
        }
    }

    pub fn from_label(s: &str) -> Self {
        if s.eq_ignore_ascii_case("Key") { Self::Key } else { Self::Mouse }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BladeBallConfig {
    pub kps: u32,
    pub activation_mode: BladeBallMode,
    pub action_kind: BladeBallAction,
    pub activation_hotkey: String,
    pub action_key: String,
}

impl Default for BladeBallConfig {
    fn default() -> Self {
        Self {
            kps: 20,
            activation_mode: BladeBallMode::Toggle,
            action_kind: BladeBallAction::Mouse,
            activation_hotkey: "F6".into(),
            action_key: "F".into(),
        }
    }
}

/// Safe Blox Fruits key-chord / skill hotkeys ONLY (ZERO screen reading, freeze, BlockInput, or throttle).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BloxFruitsConfig {
    pub sanguine_hotkey: String,
    pub xz_hotkey: String,
    pub race_hotkey: String,
    pub fskill_hotkey: String,
    pub fruit_key: String,
    pub skill_key: String,
    pub fskill_delay_ms: u32,
}

impl Default for BloxFruitsConfig {
    fn default() -> Self {
        Self {
            sanguine_hotkey: "".into(),
            xz_hotkey: "".into(),
            race_hotkey: "".into(),
            fskill_hotkey: "".into(),
            fruit_key: "3".into(),
            skill_key: "F".into(),
            fskill_delay_ms: 35,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MacroConfig {
    pub active_game: String,
    pub volleyball: VolleyballConfig,
    pub tsb_combos: Vec<TsbCombo>,
    pub blade_ball: BladeBallConfig,
    pub blox_fruits: BloxFruitsConfig,
    /// user-made macros (Macro page "+ Create macro"), see src/custom_macros.rs
    pub custom_macros: Vec<crate::custom_macros::CustomMacro>,
}

pub fn default_tsb_combos() -> Vec<TsbCombo> {
    vec![
        TsbCombo { id: "backdash".into(), name: "Backdash Cancel".into(), hotkey: "".into(), script: "ds t1 w100 tq,40 us".into() },
        TsbCombo { id: "m1_reset".into(), name: "M1 Reset".into(), hotkey: "".into(), script: "c w35 ds tq,35 us".into() },
        TsbCombo { id: "loop_dash".into(), name: "Loop Dash".into(), hotkey: "".into(), script: "dw tq,35 uw w60 ds tq,35 us".into() },
        TsbCombo { id: "side_dash".into(), name: "Side Dash".into(), hotkey: "".into(), script: "da tq,35 ua".into() },
        TsbCombo { id: "superjump".into(), name: "Superjump".into(), hotkey: "".into(), script: "tspace,30 w40 c w30 tq,35".into() },
    ]
}

impl Default for MacroConfig {
    fn default() -> Self {
        Self {
            active_game: String::new(),
            volleyball: VolleyballConfig::default(),
            tsb_combos: default_tsb_combos(),
            blade_ball: BladeBallConfig::default(),
            blox_fruits: BloxFruitsConfig::default(),
            custom_macros: Vec::new(),
        }
    }
}

impl MacroConfig {
    pub fn sanitize(&mut self) {
        self.volleyball.delay_ms = self.volleyball.delay_ms.clamp(10, 500);
        self.volleyball.count = self.volleyball.count.clamp(1, 50);
        self.blade_ball.kps = self.blade_ball.kps.clamp(1, 100);
        self.blox_fruits.fskill_delay_ms = self.blox_fruits.fskill_delay_ms.clamp(5, 500);
        if self.tsb_combos.is_empty() {
            self.tsb_combos = default_tsb_combos();
        }
        let known = GAME_IDS.contains(&self.active_game.as_str())
            || self.custom_macros.iter().any(|m| m.id == self.active_game);
        if !self.active_game.is_empty() && !known {
            self.active_game.clear();
        }
    }
}

pub fn config_path() -> PathBuf {
    settings::app_dir().join("macros.json")
}

pub fn load_config(path: &Path) -> MacroConfig {
    let Ok(bytes) = fs::read(path) else { return MacroConfig::default() };
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let mut cfg: MacroConfig = serde_json::from_slice(body).unwrap_or_default();
    cfg.sanitize();
    cfg
}

pub fn save_config(path: &Path, cfg: &MacroConfig) -> Result<(), String> {
    let mut clean = cfg.clone();
    clean.sanitize();
    let bytes = serde_json::to_vec_pretty(&clean).map_err(|e| e.to_string())?;
    settings::write_atomic(path, &bytes).map_err(|e| format!("Could not save macros.json: {e}"))
}

// ---- Live Engine Controller (Hook Thread + Worker Thread) ----

enum ActiveAction {
    Volleyball { vk: u16, delay_ms: u32, count: u32 },
    Script(String),
    BladeBallTrigger,
    Custom { script: String, mode: CustomMode, vk: u16 },
}

/// How a custom macro action runs: once per press, repeated while held, or toggled on/off.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CustomMode {
    Once,
    Hold,
    Toggle,
}

/// Pause between two passes of a looping (Hold / Toggle) action, so a script without waits can't flood input.
const LOOP_GAP_MS: u64 = 15;

/// Card index (0..=3 built-in, 4.. custom) of a game / custom macro id.
pub fn index_of(cfg: &MacroConfig, id: &str) -> Option<i32> {
    GAME_IDS
        .iter()
        .position(|&g| g == id)
        .or_else(|| cfg.custom_macros.iter().position(|m| m.id == id).map(|i| GAME_IDS.len() + i))
        .map(|i| i as i32)
}

/// Game / custom macro id of a card index.
pub fn id_at(cfg: &MacroConfig, idx: i32) -> Option<String> {
    let i = usize::try_from(idx).ok()?;
    GAME_IDS
        .get(i)
        .map(|s| (*s).to_owned())
        .or_else(|| cfg.custom_macros.get(i.checked_sub(GAME_IDS.len())?).map(|m| m.id.clone()))
}

/// Name for status messages: the custom macro's name, or the game id.
fn display_name(cfg: &MacroConfig, id: &str) -> String {
    cfg.custom_macros.iter().find(|m| m.id == id).map_or_else(|| id.to_owned(), |m| m.name.clone())
}

fn build_bindings(cfg: &MacroConfig) -> Result<(Vec<HookBinding>, Vec<ActiveAction>), String> {
    let mut bindings = Vec::new();
    let mut actions = Vec::new();

    match cfg.active_game.as_str() {
        "volleyball42" => {
            let hk = parse_hotkey(&cfg.volleyball.hotkey)
                .filter(|h| !is_mouse_vk(h.vk))
                .ok_or("Enter a valid keyboard hotkey for Volleyball 4.2")?;
            bindings.push(HookBinding { id: 0, vk: hk.vk, ctrl: hk.ctrl, shift: hk.shift, alt: hk.alt });
            actions.push(ActiveAction::Volleyball {
                vk: hk.vk,
                delay_ms: cfg.volleyball.delay_ms.clamp(10, 500),
                count: cfg.volleyball.count.clamp(1, 50),
            });
        }
        "tsb" => {
            for combo in &cfg.tsb_combos {
                if combo.hotkey.trim().is_empty() {
                    continue;
                }
                if let Some(hk) = parse_hotkey(&combo.hotkey).filter(|h| !is_mouse_vk(h.vk)) {
                    parse_script(&combo.script)?;
                    let id = actions.len();
                    bindings.push(HookBinding { id, vk: hk.vk, ctrl: hk.ctrl, shift: hk.shift, alt: hk.alt });
                    actions.push(ActiveAction::Script(combo.script.clone()));
                }
            }
        }
        "bladeball" => {
            let hk = parse_hotkey(&cfg.blade_ball.activation_hotkey)
                .filter(|h| !is_mouse_vk(h.vk))
                .ok_or("Blade Ball activation hotkey must be a keyboard key (mouse buttons are refused)")?;
            if cfg.blade_ball.action_kind == BladeBallAction::Key {
                let ak = parse_key(&cfg.blade_ball.action_key)
                    .filter(|&vk| !is_mouse_vk(vk))
                    .ok_or("Blade Ball action key must be a valid keyboard key")?;
                if ak == hk.vk {
                    return Err("Blade Ball action key must differ from its activation hotkey".into());
                }
            }
            bindings.push(HookBinding { id: 0, vk: hk.vk, ctrl: hk.ctrl, shift: hk.shift, alt: hk.alt });
            actions.push(ActiveAction::BladeBallTrigger);
        }
        "bloxfruits" => {
            let bf = &cfg.blox_fruits;
            let entries = [
                (&bf.sanguine_hotkey, "tf,20 w10 t1,20 w10 tc,20".to_owned()),
                (&bf.xz_hotkey, "tx,20 w20 tz,20".to_owned()),
                (&bf.race_hotkey, "tt,25".to_owned()),
                (
                    &bf.fskill_hotkey,
                    format!(
                        "t{},20 w{} t{},25",
                        bf.fruit_key.trim().to_ascii_lowercase(),
                        bf.fskill_delay_ms.clamp(5, 500),
                        bf.skill_key.trim().to_ascii_lowercase()
                    ),
                ),
            ];
            for (hk_str, script) in entries {
                if hk_str.trim().is_empty() {
                    continue;
                }
                if let Some(hk) = parse_hotkey(hk_str).filter(|h| !is_mouse_vk(h.vk)) {
                    parse_script(&script)?;
                    let id = actions.len();
                    bindings.push(HookBinding { id, vk: hk.vk, ctrl: hk.ctrl, shift: hk.shift, alt: hk.alt });
                    actions.push(ActiveAction::Script(script));
                }
            }
        }
        custom if custom.starts_with("custom-") => {
            let Some(m) = cfg.custom_macros.iter().find(|m| m.id == custom) else {
                return Err("That macro no longer exists.".into());
            };
            for a in &m.actions {
                let Some(hk) = parse_hotkey(&a.hotkey).filter(|h| !is_mouse_vk(h.vk)) else { continue };
                parse_script(&a.script)?;
                let mode = match crate::custom_macros::normalize_mode(&a.mode) {
                    "Hold" => CustomMode::Hold,
                    "Toggle" => CustomMode::Toggle,
                    _ => CustomMode::Once,
                };
                let id = actions.len();
                bindings.push(HookBinding { id, vk: hk.vk, ctrl: hk.ctrl, shift: hk.shift, alt: hk.alt });
                actions.push(ActiveAction::Custom { script: a.script.clone(), mode, vk: hk.vk });
            }
            if bindings.is_empty() {
                return Err(format!("'{}' has no action with a hotkey yet. Give one a hotkey below, then turn it ON.", m.name));
            }
        }
        _ => {}
    }

    Ok((bindings, actions))
}

struct RunningEngine {
    stop_flag: Arc<AtomicBool>,
    hook: Option<HookHandle>,
    worker: Option<JoinHandle<()>>,
    // one Muttstrap process at a time runs macros, so keys are never sent twice
    _lock: Option<crate::win::NamedLock>,
}

const ENGINE_LOCK_MUTEX: &str = r"Local\Muttstrap_MacroEngine";
const ENGINE_LOCK_EVENT: &str = r"Local\Muttstrap_MacroEngineEvent";

impl RunningEngine {
    fn shutdown(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.hook.take() {
            h.stop();
        }
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

static ENGINE: Mutex<Option<RunningEngine>> = Mutex::new(None);

fn run_worker_loop(
    cfg: MacroConfig,
    actions: Vec<ActiveAction>,
    rx: Receiver<HookEvent>,
    stop_flag: Arc<AtomicBool>,
) {
    let sink = Win32InputSink::new();
    let phys = Win32PhysicalKeys;
    let runner = MacroRunner::new(&sink, &phys, &stop_flag);

    if cfg.active_game == "bladeball" {
        let kps = f64::from(cfg.blade_ball.kps.clamp(1, 100));
        let action_kind = cfg.blade_ball.action_kind;
        let action_vk = parse_key(&cfg.blade_ball.action_key).unwrap_or(u16::from(b'F'));
        let mode = cfg.blade_ball.activation_mode;
        let mut armed = false;
        let mut last_tick = Instant::now();
        let mut carry = 0.0f64;

        while !stop_flag.load(Ordering::Relaxed) {
            sink.refresh_pids_if_due();
            let timeout = if armed { Duration::from_millis(5) } else { Duration::from_millis(50) };
            match rx.recv_timeout(timeout) {
                Ok(HookEvent::Pressed(0)) => match mode {
                    BladeBallMode::Toggle => {
                        armed = !armed;
                        last_tick = Instant::now();
                        carry = 0.0;
                    }
                    BladeBallMode::Hold => {
                        armed = true;
                        last_tick = Instant::now();
                        carry = 0.0;
                    }
                },
                Ok(HookEvent::Released(0)) => {
                    if mode == BladeBallMode::Hold {
                        armed = false;
                        carry = 0.0;
                    }
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }

            if armed {
                if mode == BladeBallMode::Hold {
                    if let Some(hk) = parse_hotkey(&cfg.blade_ball.activation_hotkey) {
                        if !hook::is_key_down_global(hk.vk) {
                            armed = false;
                            carry = 0.0;
                            continue;
                        }
                    }
                }
                if !sink.is_roblox_foreground() {
                    carry = 0.0;
                    last_tick = Instant::now();
                    continue;
                }
                let now = Instant::now();
                let dt = now.duration_since(last_tick).as_secs_f64();
                last_tick = now;
                let total = carry + dt * kps;
                let due = (total.floor() as u32).min(8);
                carry = (total - f64::from(due)).clamp(0.0, 1.0);
                for _ in 0..due {
                    if stop_flag.load(Ordering::Relaxed) || !sink.is_roblox_foreground() {
                        break;
                    }
                    match action_kind {
                        BladeBallAction::Mouse => {
                            sink.send_mouse_click_step(true);
                            sink.send_mouse_click_step(false);
                        }
                        BladeBallAction::Key => {
                            if !phys.is_physically_held(action_vk) {
                                let (scan, ext) = hook::vk_to_scan(action_vk);
                                sink.send_key(action_vk, scan, ext, false);
                                sink.send_key(action_vk, scan, ext, true);
                            }
                        }
                    }
                }
            }
        }
        runner.release_all();
        return;
    }

    // Script / Volleyball / Blox Fruits / custom event-driven loop
    let mut looping: Vec<usize> = Vec::new(); // custom Toggle actions currently switched on
    while !stop_flag.load(Ordering::Relaxed) {
        sink.refresh_pids_if_due();
        let wait = if looping.is_empty() { Duration::from_millis(100) } else { Duration::from_millis(1) };
        match rx.recv_timeout(wait) {
            Ok(HookEvent::Pressed(id)) => {
                if let Some(action) = actions.get(id) {
                    match action {
                        ActiveAction::Volleyball { vk, delay_ms, count } => {
                            let _ = run_repeat_tap(&runner, *vk, *delay_ms, *count);
                        }
                        ActiveAction::Script(script) => {
                            let _ = run_script(&runner, script);
                        }
                        ActiveAction::Custom { script, mode: CustomMode::Once, .. } => {
                            let _ = run_script(&runner, script);
                        }
                        ActiveAction::Custom { script, mode: CustomMode::Hold, vk } => {
                            while !stop_flag.load(Ordering::Relaxed) && hook::is_key_down_global(*vk) {
                                if run_script(&runner, script).is_err() || runner.wait_checked(LOOP_GAP_MS).is_err() {
                                    break;
                                }
                            }
                        }
                        ActiveAction::Custom { mode: CustomMode::Toggle, .. } => {
                            match looping.iter().position(|&x| x == id) {
                                Some(pos) => {
                                    looping.remove(pos);
                                }
                                None => looping.push(id),
                            }
                        }
                        ActiveAction::BladeBallTrigger => {}
                    }
                }
            }
            Ok(HookEvent::Released(_)) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // one pass of each switched-on Toggle action, only while Roblox is the active window
        if !looping.is_empty() && !sink.is_roblox_foreground() {
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        for &id in &looping {
            if let Some(ActiveAction::Custom { script, .. }) = actions.get(id) {
                let _ = run_script(&runner, script);
                let _ = runner.wait_checked(LOOP_GAP_MS);
            }
        }
    }
    runner.release_all();
}

/// Starts (or restarts) the foreground-only keyboard hook + worker thread for `cfg.active_game`.
pub fn start_with_config(cfg: &MacroConfig) -> Result<(), String> {
    stop();
    if cfg.active_game.is_empty() {
        return Ok(());
    }
    let (bindings, actions) = build_bindings(cfg)?;
    let lock = if cfg!(test) {
        None
    } else {
        let l = crate::win::hold_named_lock(ENGINE_LOCK_MUTEX, ENGINE_LOCK_EVENT)
            .ok_or("Could not start macros (Windows refused the macro lock)")?;
        if !l.owned {
            return Err("Macros are already running in the Muttstrap that launched Roblox. They hand over when that game closes.".into());
        }
        Some(l)
    };
    let stop_flag = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::sync_channel::<HookEvent>(32);
    let hook = HookHandle::start(bindings, tx)?;
    let cfg_clone = cfg.clone();
    let stop_bg = stop_flag.clone();
    let worker = thread::Builder::new()
        .name("MacroWorker".into())
        .spawn(move || run_worker_loop(cfg_clone, actions, rx, stop_bg))
        .map_err(|e| format!("Could not spawn MacroWorker thread: {e}"))?;

    *ENGINE.lock().unwrap() = Some(RunningEngine { stop_flag, hook: Some(hook), worker: Some(worker), _lock: lock });
    log::line(LOG_CAT, &format!("Macro engine started for '{}' (foreground Roblox only).", cfg.active_game));
    Ok(())
}

/// Stops any active macro hook & worker thread cleanly and releases all macro-held keys.
pub fn stop() {
    let running = ENGINE.lock().unwrap().take();
    if let Some(engine) = running {
        engine.shutdown();
        log::line(LOG_CAT, "Macro engine stopped.");
    }
}

/// True while the macro hook is running in this process.
pub fn is_running() -> bool {
    ENGINE.lock().unwrap_or_else(|p| p.into_inner()).is_some()
}

/// Link launches (website Play): starts the saved macro profile so macros work in the game that
/// opens, even though no Muttstrap window is shown. Returns true when an engine is now running.
pub fn start_saved() -> bool {
    let cfg = load_config(&config_path());
    if cfg.active_game.is_empty() {
        return false;
    }
    match start_with_config(&cfg) {
        Ok(()) => true,
        Err(e) => {
            log::line(LOG_CAT, &format!("Macros not started for this launch: {e}"));
            false
        }
    }
}

/// Keeps a link-launch process alive while Roblox runs so its macros keep working, then stops them.
pub fn hold_until_roblox_exits() {
    if ENGINE.lock().unwrap_or_else(|p| p.into_inner()).is_none() {
        return;
    }
    let mut misses = 0;
    while misses < 3 {
        thread::sleep(Duration::from_secs(2));
        misses = if crate::win::any_running(&[crate::roblox::PLAYER_EXE]) { 0 } else { misses + 1 };
    }
    stop();
}

/// Temporarily switches the running macro engine's game profile at runtime (returning the prior
/// `active_game` so per-game auto-profiles can restore it on leave/teleport without rewriting macros.json).
pub fn switch_active_game_runtime(target_game: &str) -> Result<String, String> {
    let trimmed = target_game.trim();
    let normalized = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        String::new()
    } else if let Some(&canonical) = GAME_IDS.iter().find(|id| id.eq_ignore_ascii_case(trimmed)) {
        canonical.to_owned()
    } else if trimmed.starts_with("custom-") {
        trimmed.to_owned()
    } else {
        return Err(format!("Unknown macro profile '{trimmed}'"));
    };
    let mut cfg = load_config(&config_path());
    if !normalized.is_empty() && index_of(&cfg, &normalized).is_none() {
        return Err(format!("Unknown macro profile '{trimmed}'"));
    }
    let prev = cfg.active_game.clone();
    if prev.eq_ignore_ascii_case(&normalized) {
        return Ok(prev);
    }
    cfg.active_game = normalized;
    cfg.sanitize();
    start_with_config(&cfg)?;
    Ok(prev)
}

// ---- Slint UI Wiring ----

fn load_into_ui(app: &AppWindow, cfg: &MacroConfig) {
    let ui = app.global::<MacroState>();
    if let Some(i) = index_of(cfg, &cfg.active_game) {
        ui.set_selected_game(i);
    }
    ui.set_active_game(cfg.active_game.clone().into());
    ui.set_vb_hotkey(cfg.volleyball.hotkey.clone().into());
    ui.set_vb_delay_ms(cfg.volleyball.delay_ms.to_string().into());
    ui.set_vb_count(cfg.volleyball.count.to_string().into());

    let combos: Vec<ComboItem> = cfg
        .tsb_combos
        .iter()
        .map(|c| ComboItem {
            id: c.id.clone().into(),
            name: c.name.clone().into(),
            hotkey: c.hotkey.clone().into(),
            script: c.script.clone().into(),
        })
        .collect();
    ui.set_tsb_combos(ModelRc::from(Rc::new(VecModel::from(combos))));

    ui.set_bb_kps(cfg.blade_ball.kps.to_string().into());
    ui.set_bb_activation_mode(cfg.blade_ball.activation_mode.label().into());
    ui.set_bb_action_kind(cfg.blade_ball.action_kind.label().into());
    ui.set_bb_activation_hotkey(cfg.blade_ball.activation_hotkey.clone().into());
    ui.set_bb_action_key(cfg.blade_ball.action_key.clone().into());

    ui.set_bf_sanguine_hotkey(cfg.blox_fruits.sanguine_hotkey.clone().into());
    ui.set_bf_xz_hotkey(cfg.blox_fruits.xz_hotkey.clone().into());
    ui.set_bf_race_hotkey(cfg.blox_fruits.race_hotkey.clone().into());
    ui.set_bf_fskill_hotkey(cfg.blox_fruits.fskill_hotkey.clone().into());
    ui.set_bf_fruit_key(cfg.blox_fruits.fruit_key.clone().into());
    ui.set_bf_skill_key(cfg.blox_fruits.skill_key.clone().into());
    ui.set_bf_fskill_delay(cfg.blox_fruits.fskill_delay_ms.to_string().into());
}

fn read_from_ui(app: &AppWindow, base: &MacroConfig) -> MacroConfig {
    let ui = app.global::<MacroState>();
    let mut cfg = base.clone();
    cfg.active_game = ui.get_active_game().to_string();
    cfg.volleyball.hotkey = ui.get_vb_hotkey().trim().to_owned();
    if let Ok(d) = ui.get_vb_delay_ms().trim().parse::<u32>() {
        cfg.volleyball.delay_ms = d;
    }
    if let Ok(c) = ui.get_vb_count().trim().parse::<u32>() {
        cfg.volleyball.count = c;
    }
    if let Ok(kps) = ui.get_bb_kps().trim().parse::<u32>() {
        cfg.blade_ball.kps = kps;
    }
    cfg.blade_ball.activation_mode = BladeBallMode::from_label(&ui.get_bb_activation_mode());
    cfg.blade_ball.action_kind = BladeBallAction::from_label(&ui.get_bb_action_kind());
    cfg.blade_ball.activation_hotkey = ui.get_bb_activation_hotkey().trim().to_owned();
    cfg.blade_ball.action_key = ui.get_bb_action_key().trim().to_owned();

    cfg.blox_fruits.sanguine_hotkey = ui.get_bf_sanguine_hotkey().trim().to_owned();
    cfg.blox_fruits.xz_hotkey = ui.get_bf_xz_hotkey().trim().to_owned();
    cfg.blox_fruits.race_hotkey = ui.get_bf_race_hotkey().trim().to_owned();
    cfg.blox_fruits.fskill_hotkey = ui.get_bf_fskill_hotkey().trim().to_owned();
    cfg.blox_fruits.fruit_key = ui.get_bf_fruit_key().trim().to_owned();
    cfg.blox_fruits.skill_key = ui.get_bf_skill_key().trim().to_owned();
    if let Ok(ms) = ui.get_bf_fskill_delay().trim().parse::<u32>() {
        cfg.blox_fruits.fskill_delay_ms = ms;
    }
    cfg.sanitize();
    cfg
}

/// Wires `MacroPage` (`MacroState` global) to `%APPDATA%\Muttstrap\macros.json` and the live hook engine.
pub fn wire(app: &AppWindow, _store: &Arc<Settings>) {
    let state = Arc::new(Mutex::new(load_config(&config_path())));
    {
        let cfg = state.lock().unwrap();
        load_into_ui(app, &cfg);
        let ui = app.global::<MacroState>();
        if cfg.active_game.is_empty() {
            ui.set_status_text("Macro OFF — select a game card and turn ON.".into());
        } else if std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none() {
            match start_with_config(&cfg) {
                Ok(()) => ui.set_status_text(format!("Active: {} (foreground Roblox only)", display_name(&cfg, &cfg.active_game)).into()),
                Err(e) => ui.set_status_text(e.into()),
            }
        }
    }

    let ui = app.global::<MacroState>();
    let (weak, st) = (app.as_weak(), state.clone());
    ui.on_select_game(move |idx| {
        if let Some(a) = weak.upgrade() {
            let cfg = st.lock().unwrap().clone();
            if id_at(&cfg, idx).is_some() {
                a.global::<MacroState>().set_selected_game(idx);
                crate::custom_macros::show(&a, &cfg);
            }
        }
    });

    let (weak, st) = (app.as_weak(), state.clone());
    ui.on_toggle_game(move |idx| {
        let Some(a) = weak.upgrade() else { return };
        let Some(game_id) = id_at(&st.lock().unwrap(), idx) else { return };
        let game_id = game_id.as_str();
        let ui = a.global::<MacroState>();
        ui.set_selected_game(idx);

        let mut cfg = {
            let cur = st.lock().unwrap();
            read_from_ui(&a, &cur)
        };
        let turning_on = cfg.active_game != game_id;
        cfg.active_game = if turning_on { game_id.to_owned() } else { String::new() };

        let res = if turning_on {
            start_with_config(&cfg)
        } else {
            stop();
            Ok(())
        };

        match res {
            Ok(()) => {
                let _ = save_config(&config_path(), &cfg);
                *st.lock().unwrap() = cfg.clone();
                load_into_ui(&a, &cfg);
                crate::custom_macros::show(&a, &cfg);
                if turning_on {
                    ui.set_status_text(format!("Active: {} (foreground Roblox only)", display_name(&cfg, game_id)).into());
                } else {
                    ui.set_status_text("Macro OFF".into());
                }
                ui.set_status_error(false);
            }
            Err(e) => {
                cfg.active_game.clear();
                *st.lock().unwrap() = cfg.clone();
                load_into_ui(&a, &cfg);
                ui.set_status_text(e.into());
                ui.set_status_error(true);
            }
        }
    });

    let (weak, st) = (app.as_weak(), state.clone());
    ui.on_save_config(move || {
        let Some(a) = weak.upgrade() else { return };
        let ui = a.global::<MacroState>();
        let cfg = {
            let cur = st.lock().unwrap();
            read_from_ui(&a, &cur)
        };
        if let Err(e) = save_config(&config_path(), &cfg) {
            ui.set_status_text(e.into());
            ui.set_status_error(true);
            return;
        }
        *st.lock().unwrap() = cfg.clone();
        load_into_ui(&a, &cfg);
        if !cfg.active_game.is_empty() {
            match start_with_config(&cfg) {
                Ok(()) => {
                    ui.set_status_text(format!("Saved & reloaded ({})", cfg.active_game).into());
                    ui.set_status_error(false);
                }
                Err(e) => {
                    ui.set_status_text(e.into());
                    ui.set_status_error(true);
                }
            }
        } else {
            ui.set_status_text("Macro configuration saved.".into());
            ui.set_status_error(false);
        }
    });

    crate::custom_macros::wire(app, state.clone());

    let (weak, st) = (app.as_weak(), state.clone());
    ui.on_update_tsb_combo(move |id, hotkey, script| {
        let Some(a) = weak.upgrade() else { return };
        let ui = a.global::<MacroState>();
        if let Err(e) = parse_script(&script) {
            ui.set_status_text(e.into());
            ui.set_status_error(true);
            return;
        }
        let mut cfg = st.lock().unwrap().clone();
        if let Some(c) = cfg.tsb_combos.iter_mut().find(|c| c.id == id.as_str()) {
            c.hotkey = hotkey.trim().to_owned();
            c.script = script.trim().to_owned();
        }
        if let Err(e) = save_config(&config_path(), &cfg) {
            ui.set_status_text(e.into());
            ui.set_status_error(true);
            return;
        }
        *st.lock().unwrap() = cfg.clone();
        load_into_ui(&a, &cfg);
        if cfg.active_game == "tsb" {
            if let Ok((bindings, _)) = build_bindings(&cfg) {
                HookHandle::update_bindings(bindings);
            }
            let _ = start_with_config(&cfg);
        }
        ui.set_status_text("Combo updated.".into());
        ui.set_status_error(false);
    });

    let (weak, st) = (app.as_weak(), state.clone());
    ui.on_add_tsb_combo(move |name, hotkey, script| {
        let Some(a) = weak.upgrade() else { return };
        let ui = a.global::<MacroState>();
        let name = name.trim();
        let script = script.trim();
        if name.is_empty() || script.is_empty() {
            ui.set_status_text("Enter both combo name and script.".into());
            ui.set_status_error(true);
            return;
        }
        if let Err(e) = parse_script(script) {
            ui.set_status_text(e.into());
            ui.set_status_error(true);
            return;
        }
        let mut cfg = st.lock().unwrap().clone();
        let slug: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
            .collect();
        let id = format!("custom_{}_{}", slug, cfg.tsb_combos.len() + 1);
        cfg.tsb_combos.push(TsbCombo {
            id,
            name: name.to_owned(),
            hotkey: hotkey.trim().to_owned(),
            script: script.to_owned(),
        });
        if let Err(e) = save_config(&config_path(), &cfg) {
            ui.set_status_text(e.into());
            ui.set_status_error(true);
            return;
        }
        *st.lock().unwrap() = cfg.clone();
        load_into_ui(&a, &cfg);
        ui.set_new_combo_name("".into());
        ui.set_new_combo_hotkey("".into());
        ui.set_new_combo_script("".into());
        if cfg.active_game == "tsb" {
            let _ = start_with_config(&cfg);
        }
        ui.set_status_text("Combo added.".into());
        ui.set_status_error(false);
    });

    let (weak, st) = (app.as_weak(), state);
    ui.on_delete_tsb_combo(move |id| {
        let Some(a) = weak.upgrade() else { return };
        let ui = a.global::<MacroState>();
        let mut cfg = st.lock().unwrap().clone();
        cfg.tsb_combos.retain(|c| c.id != id.as_str());
        if let Err(e) = save_config(&config_path(), &cfg) {
            ui.set_status_text(e.into());
            ui.set_status_error(true);
            return;
        }
        *st.lock().unwrap() = cfg.clone();
        load_into_ui(&a, &cfg);
        if cfg.active_game == "tsb" {
            let _ = start_with_config(&cfg);
        }
        ui.set_status_text("Combo removed.".into());
        ui.set_status_error(false);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum MockEvent {
        KeyDown(u16),
        KeyUp(u16),
        MouseDown,
        MouseUp,
        MouseMove(i32, i32),
        ReleaseAll,
    }

    struct MockInputSink {
        events: Mutex<Vec<MockEvent>>,
        roblox_in_front: AtomicBool,
    }

    impl MockInputSink {
        fn new(in_front: bool) -> Self {
            Self { events: Mutex::new(Vec::new()), roblox_in_front: AtomicBool::new(in_front) }
        }

        fn events(&self) -> Vec<MockEvent> {
            self.events.lock().unwrap().clone()
        }
    }

    impl InputSink for MockInputSink {
        fn send_key(&self, vk: u16, _scan: u16, _extended: bool, key_up: bool) {
            let ev = if key_up { MockEvent::KeyUp(vk) } else { MockEvent::KeyDown(vk) };
            self.events.lock().unwrap().push(ev);
        }

        fn send_mouse_click_step(&self, down: bool) {
            let ev = if down { MockEvent::MouseDown } else { MockEvent::MouseUp };
            self.events.lock().unwrap().push(ev);
        }

        fn send_mouse_move_rel(&self, dx: i32, dy: i32) {
            self.events.lock().unwrap().push(MockEvent::MouseMove(dx, dy));
        }

        fn is_roblox_foreground(&self) -> bool {
            self.roblox_in_front.load(Ordering::Relaxed)
        }

        fn on_release_all(&self) {
            self.events.lock().unwrap().push(MockEvent::ReleaseAll);
        }
    }

    struct MockPhysicalKeys {
        phys_down: [AtomicBool; 256],
        swallowed: [AtomicBool; 256],
    }

    impl MockPhysicalKeys {
        fn new() -> Self {
            Self {
                phys_down: [const { AtomicBool::new(false) }; 256],
                swallowed: [const { AtomicBool::new(false) }; 256],
            }
        }

        fn set_held(&self, vk: u16, held: bool) {
            self.phys_down[vk as usize].store(held, Ordering::Relaxed);
        }
    }

    impl PhysicalKeySource for MockPhysicalKeys {
        fn is_physically_held(&self, vk: u16) -> bool {
            let k = vk as usize;
            k < 256 && self.phys_down[k].load(Ordering::Relaxed) && !self.swallowed[k].load(Ordering::Relaxed)
        }
    }

    #[test]
    fn own_input_marker_matches_mstr_magic() {
        assert_eq!(OWN_INPUT_MARKER, 0x4D535452);
        assert_eq!(&OWN_INPUT_MARKER.to_be_bytes()[OWN_INPUT_MARKER.to_be_bytes().len() - 4..], b"MSTR");
    }

    #[test]
    fn script_emits_exact_sequence_and_ends_with_release_all() {
        let mock = MockInputSink::new(true);
        let phys = MockPhysicalKeys::new();
        let stop = AtomicBool::new(false);
        let runner = MacroRunner::new(&mock, &phys, &stop);

        run_script(&runner, "ds t1 w20 tq,15 us").unwrap();

        assert_eq!(
            mock.events(),
            vec![
                MockEvent::KeyDown(u16::from(b'S')),
                MockEvent::KeyDown(u16::from(b'1')),
                MockEvent::KeyUp(u16::from(b'1')),
                MockEvent::KeyDown(u16::from(b'Q')),
                MockEvent::KeyUp(u16::from(b'Q')),
                MockEvent::KeyUp(u16::from(b'S')),
                MockEvent::ReleaseAll,
            ]
        );
    }

    #[test]
    fn focus_loss_mid_wait_aborts_within_one_slice_and_releases_all() {
        let mock = Arc::new(MockInputSink::new(true));
        let phys = MockPhysicalKeys::new();
        let stop = AtomicBool::new(false);

        let mock_flip = mock.clone();
        let flipper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(12));
            mock_flip.roblox_in_front.store(false, Ordering::Relaxed);
        });

        let started = Instant::now();
        let runner = MacroRunner::new(mock.as_ref(), &phys, &stop);
        let res = run_script(&runner, "ds w100 tq,10 us");
        let elapsed = started.elapsed();
        flipper.join().unwrap();

        assert_eq!(res, Err(AbortReason::FocusLost));
        assert!(elapsed < Duration::from_millis(60), "must abort well before 100ms, took {elapsed:?}");
        // `ds` pressed S; focus loss during `w100` skipped `tq` and RAII ReleaseGuard lifted S + ReleaseAll!
        assert_eq!(
            mock.events(),
            vec![
                MockEvent::KeyDown(u16::from(b'S')),
                MockEvent::KeyUp(u16::from(b'S')),
                MockEvent::ReleaseAll,
            ]
        );
    }

    #[test]
    fn physically_held_key_s_is_never_lifted_by_release_all() {
        let mock = MockInputSink::new(true);
        let phys = MockPhysicalKeys::new();
        let stop = AtomicBool::new(false);
        let runner = MacroRunner::new(&mock, &phys, &stop);

        // Macro presses S and Q; then user physically holds S before ReleaseAll runs.
        runner.key_down(u16::from(b'S'));
        runner.key_down(u16::from(b'Q'));
        phys.set_held(u16::from(b'S'), true);

        runner.release_all();

        let events = mock.events();
        assert!(events.contains(&MockEvent::KeyUp(u16::from(b'Q'))), "macro-only key Q must be lifted");
        assert!(!events.contains(&MockEvent::KeyUp(u16::from(b'S'))), "physically held key S must NOT be lifted");
        assert_eq!(events.last(), Some(&MockEvent::ReleaseAll));
    }

    #[test]
    fn config_roundtrip_and_clamping_rules() {
        let dir = std::env::temp_dir().join(format!("muttstrap-macro-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("macros.json");

        let mut cfg = MacroConfig::default();
        cfg.blade_ball.kps = 999; // must clamp to 100
        cfg.volleyball.delay_ms = 1; // must clamp to 10
        cfg.volleyball.count = 200; // must clamp to 50
        save_config(&path, &cfg).unwrap();

        let loaded = load_config(&path);
        assert_eq!(loaded.blade_ball.kps, 100);
        assert_eq!(loaded.volleyball.delay_ms, 10);
        assert_eq!(loaded.volleyball.count, 50);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ui_macro_config_roundtrip_and_safe_bindings_validation() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let mut cfg = MacroConfig::default();
        cfg.volleyball.hotkey = "E".into();
        cfg.blade_ball.kps = 45;
        cfg.blade_ball.activation_mode = BladeBallMode::Hold;
        cfg.blox_fruits.sanguine_hotkey = "R".into();
        load_into_ui(&app, &cfg);

        let ui = app.global::<MacroState>();
        assert_eq!(ui.get_vb_hotkey(), "E");
        assert_eq!(ui.get_bb_kps(), "45");
        assert_eq!(ui.get_bb_activation_mode(), "Hold");
        assert_eq!(ui.get_bf_sanguine_hotkey(), "R");

        ui.set_bb_kps("250".into()); // should clamp to 100
        let read_back = read_from_ui(&app, &cfg);
        assert_eq!(read_back.blade_ball.kps, 100);

        // Blade Ball rejects mouse button activation hotkeys & identical action key
        let mut bad_bb = MacroConfig { active_game: "bladeball".into(), ..Default::default() };
        bad_bb.blade_ball.activation_hotkey = "LBUTTON".into();
        assert!(build_bindings(&bad_bb).is_err());

        bad_bb.blade_ball.activation_hotkey = "F".into();
        bad_bb.blade_ball.action_kind = BladeBallAction::Key;
        bad_bb.blade_ball.action_key = "F".into();
        assert!(build_bindings(&bad_bb).is_err());
    }
}
