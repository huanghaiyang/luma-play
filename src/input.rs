//! Keyboard, mouse and gamepad injection on the Windows host.
//!
//! * Keyboard / mouse use `SendInput`. Keys are injected as PS/2 scan codes, which works
//!   with RawInput / DirectInput games as well as normal desktop apps.
//! * Gamepads from the browser arrive as standard Gamepad API state. If ViGEmBus is
//!   installed we expose a real virtual Xbox 360 controller; otherwise the state is
//!   translated into keyboard + mouse input so games remain playable without any driver.
//!
//! ## Low-latency input path
//!
//! The browser sends compact binary `LUI1` packets over a dedicated WebSocket (with a
//! JSON fallback on the main stream socket). One packet can batch several input records;
//! the host decodes the whole batch and injects all keyboard / mouse events with a single
//! `SendInput` call, preserving event order while cutting syscalls and per-event locks.

use std::collections::HashSet;
use std::mem::size_of;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{json, Value};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSEINPUT, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};

use crate::keymap;
use crate::models::{GamepadBackend, GamepadMode};
use crate::winutil::{self, TargetGeometry};

/// Magic prefix of the binary input packet (`LUI1`, little-endian `0x3149554c`).
pub const BINARY_MAGIC: &[u8; 4] = b"LUI1";

mod tags {
    pub const KEY: u8 = 0x01;
    pub const MOUSE_REL: u8 = 0x02;
    pub const MOUSE_ABS: u8 = 0x03;
    pub const MOUSE_BUTTON: u8 = 0x04;
    pub const WHEEL: u8 = 0x05;
    pub const GAMEPAD: u8 = 0x06;
    pub const FOCUS: u8 = 0x07;
    pub const RELEASE_ALL: u8 = 0x08;
    pub const TEXT: u8 = 0x09;
    /// Multi-player gamepad record: carries an explicit slot (P1–P4) before the flags.
    pub const GAMEPAD_SLOTTED: u8 = 0x0a;
}

/// Number of independent virtual gamepad slots (P1–P4) supported on the host.
pub const MAX_GAMEPAD_SLOTS: usize = 4;

/// Handles focus retries at most once per 250 ms for the same window. `ensure_foreground`
/// uses `AttachThreadInput`, so hammering it from a 60–250 Hz input stream is wasteful and
/// can stall the caller when the desktop refuses a foreground switch.
const FOCUS_RETRY_INTERVAL_MS: u64 = 250;

#[derive(Clone, Debug)]
pub struct InputMetrics {
    pub keys_injected: u64,
    pub mouse_injected: u64,
    pub gamepad_packets: u64,
    /// All input messages received (binary packets + legacy JSON messages).
    pub input_packets: u64,
    /// Binary `LUI1` packets received over `/api/input` or `/api/ws`.
    pub binary_packets: u64,
    /// Decoded input events (key / mouse records / gamepad snapshots).
    pub input_events: u64,
    /// Number of `SendInput` batches actually submitted.
    pub sendinput_batches: u64,
    pub backend: GamepadBackend,
    pub backend_reason: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    Key {
        code: String,
        down: bool,
    },
    MouseRel {
        dx: f64,
        dy: f64,
    },
    MouseAbs {
        x: f32,
        y: f32,
    },
    MouseButton {
        button: u8,
        down: bool,
    },
    Wheel {
        dx: f64,
        dy: f64,
    },
    Focus,
    ReleaseAll,
    Gamepad {
        /// 1-based slot (1..=4 / P1–P4). Legacy packets without a slot map to P1.
        slot: u8,
        connected: bool,
        axes: [f32; 4],
        buttons: [f32; 17],
        triggers: [f32; 2],
    },
    /// Unicode text to type into the focused window (IME-free chat / console input).
    Text(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RumbleState {
    /// 1-based gamepad slot so the browser routes the vibration to the matching controller.
    pub slot: u8,
    pub left: f32,
    pub right: f32,
}

struct InputState {
    pressed_keys: HashSet<String>,
    pressed_buttons: u8,
    mouse_frac: (f32, f32),
}

impl InputState {
    fn new() -> Self {
        Self {
            pressed_keys: HashSet::new(),
            pressed_buttons: 0,
            mouse_frac: (0.0, 0.0),
        }
    }
}

/// Ownership record for one physical/virtual controller slot. Claims live independently of the
/// injection backend so switching gamepad modes never forgets which browser owns P1–P4.
#[derive(Clone, Debug)]
pub struct GamepadSlotClaim {
    /// 1-based slot (1..=4).
    pub slot: u8,
    pub client_id: u64,
    pub pad_index: u8,
    pub label: String,
    pub claimed_at_ms: u64,
}

/// Per-slot state: each slot owns its own virtual Xbox 360 controller and keyboard-fallback state.
struct GamepadSlotRuntime {
    vigem: Option<vigem_client::Xbox360Wired<vigem_client::Client>>,
    vigem_attached: bool,
    last_packet: Option<Instant>,
    has_state: bool,
    last_error: Option<String>,
    fallback_keys: HashSet<String>,
    fallback_buttons: u8,
}

impl GamepadSlotRuntime {
    fn new(vigem: Option<vigem_client::Xbox360Wired<vigem_client::Client>>) -> Self {
        Self {
            vigem,
            vigem_attached: false,
            last_packet: None,
            has_state: false,
            last_error: None,
            fallback_keys: HashSet::new(),
            fallback_buttons: 0,
        }
    }
}

struct GamepadRuntime {
    backend: GamepadBackend,
    reason: String,
    slots: [GamepadSlotRuntime; MAX_GAMEPAD_SLOTS],
}

fn build_gamepad_runtime(mode: GamepadMode) -> GamepadRuntime {
    let mut targets: Vec<Option<vigem_client::Xbox360Wired<vigem_client::Client>>> = Vec::new();
    let (backend, reason) = match mode {
        GamepadMode::Off => (GamepadBackend::Off, "已在启动器设置中关闭手柄输入".to_string()),
        GamepadMode::Keyboard => (GamepadBackend::Keyboard, "已选择键鼠映射模式".to_string()),
        GamepadMode::Auto | GamepadMode::Vigem => {
            // One ViGEm client/target per slot so up to four players can receive independent
            // XInput devices (P1–P4). Connecting four bus handles is cheap when the driver exists.
            let mut connect_err = None;
            for _ in 0..MAX_GAMEPAD_SLOTS {
                match vigem_client::Client::connect() {
                    Ok(client) => targets.push(Some(vigem_client::Xbox360Wired::new(
                        client,
                        vigem_client::TargetId::XBOX360_WIRED,
                    ))),
                    Err(e) => {
                        connect_err = Some(e);
                        break;
                    }
                }
            }
            if connect_err.is_none() && targets.len() == MAX_GAMEPAD_SLOTS {
                (
                    GamepadBackend::Vigem,
                    "ViGEmBus 已就绪：支持最多 4 个独立虚拟 Xbox 360 手柄（P1–P4），首次收到各槽位输入时插入".to_string(),
                )
            } else {
                targets.clear();
                let why = if mode == GamepadMode::Vigem {
                    "未检测到 ViGEmBus 驱动，已回退为键鼠映射（安装 ViGEmBus 后重启启动器，或在设置中重新保存）；键鼠映射仅响应 P1，多手柄独立控制需要 ViGEmBus"
                } else {
                    "未检测到 ViGEmBus 驱动，使用键鼠映射（仅 P1 映射键鼠；安装 ViGEmBus 后重启启动器即可启用最多 4 个独立 Xbox 360 手柄）"
                };
                (GamepadBackend::Keyboard, why.to_string())
            }
        }
    };
    let mut iter = targets.into_iter();
    let slots = std::array::from_fn(|_| GamepadSlotRuntime::new(iter.next().flatten()));
    GamepadRuntime {
        backend,
        reason,
        slots,
    }
}

/// Decode one `LUI1` binary input packet.
///
/// Layout: `"LUI1"` followed by one or more records. Record types:
/// * `0x01 key`:          `flags u8` (bit0 = down), `len u8`, UTF-8 `KeyboardEvent.code`
/// * `0x02 mouse_rel`:    `dx f32le`, `dy f32le` (pixels)
/// * `0x03 mouse_abs`:    `x u16le`, `y u16le` (0..65535 normalized to the target rect)
/// * `0x04 mouse_button`: `button u8`, `action u8` (1 = down)
/// * `0x05 wheel`:        `dx i16le`, `dy i16le` (DOM deltas, +dy = scroll down)
/// * `0x06 gamepad`:      `flags u8` (bit0 = connected); when connected followed by
///                        `axes i16le × 4`, `triggers u16le × 2`, `buttons u8 × 17`.
///                        Legacy single-player record, implicitly slot P1.
/// * `0x0a gamepad_slotted`: `slot u8` (1..=4 = P1–P4), `flags u8`; same connected payload.
/// * `0x07 focus`:        no payload
/// * `0x08 release_all`:  no payload
/// * `0x09 text`:         `len u16le`, UTF-8 bytes
pub fn decode_binary_packet(bytes: &[u8]) -> Result<Vec<InputEvent>, &'static str> {
    if bytes.len() < 4 || &bytes[..4] != BINARY_MAGIC {
        return Err("invalid input magic");
    }
    let mut events = Vec::new();
    let mut i = 4usize;
    let len = bytes.len();
    let take = |i: &mut usize, n: usize| -> Result<&[u8], &'static str> {
        if *i + n > len {
            return Err("truncated input record");
        }
        let slice = &bytes[*i..*i + n];
        *i += n;
        Ok(slice)
    };
    while i < len {
        let tag = bytes[i];
        i += 1;
        match tag {
            tags::KEY => {
                let head = take(&mut i, 2)?;
                let down = head[0] & 1 != 0;
                let code_len = head[1] as usize;
                if code_len == 0 || code_len > 48 {
                    return Err("invalid key code length");
                }
                let code_bytes = take(&mut i, code_len)?;
                let code = std::str::from_utf8(code_bytes).map_err(|_| "invalid key code")?;
                // Unknown keys are ignored individually so one unsupported key never
                // drops the rest of the batch (e.g. future browser key codes).
                if keymap::lookup(code).is_some() {
                    events.push(InputEvent::Key {
                        code: code.to_string(),
                        down,
                    });
                }
            }
            tags::MOUSE_REL => {
                let b = take(&mut i, 8)?;
                let dx = f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64;
                let dy = f32::from_le_bytes([b[4], b[5], b[6], b[7]]) as f64;
                if !dx.is_finite() || !dy.is_finite() {
                    return Err("non-finite mouse delta");
                }
                events.push(InputEvent::MouseRel { dx, dy });
            }
            tags::MOUSE_ABS => {
                let b = take(&mut i, 4)?;
                let x = u16::from_le_bytes([b[0], b[1]]) as f32 / 65535.0;
                let y = u16::from_le_bytes([b[2], b[3]]) as f32 / 65535.0;
                events.push(InputEvent::MouseAbs { x, y });
            }
            tags::MOUSE_BUTTON => {
                let b = take(&mut i, 2)?;
                if b[0] <= 4 {
                    events.push(InputEvent::MouseButton {
                        button: b[0],
                        down: b[1] != 0,
                    });
                }
            }
            tags::WHEEL => {
                let b = take(&mut i, 4)?;
                let dx = i16::from_le_bytes([b[0], b[1]]) as f64;
                let dy = i16::from_le_bytes([b[2], b[3]]) as f64;
                events.push(InputEvent::Wheel { dx, dy });
            }
            tags::GAMEPAD => {
                let flags = take(&mut i, 1)?[0];
                events.push(decode_gamepad_body(bytes, &mut i, 1, flags)?);
            }
            tags::GAMEPAD_SLOTTED => {
                let head = take(&mut i, 2)?;
                let slot = head[0];
                let flags = head[1];
                if !(1..=MAX_GAMEPAD_SLOTS as u8).contains(&slot) {
                    return Err("invalid gamepad slot");
                }
                events.push(decode_gamepad_body(bytes, &mut i, slot, flags)?);
            }
            tags::FOCUS => events.push(InputEvent::Focus),
            tags::RELEASE_ALL => events.push(InputEvent::ReleaseAll),
            tags::TEXT => {
                let head = take(&mut i, 2)?;
                let text_len = u16::from_le_bytes([head[0], head[1]]) as usize;
                if text_len > 4096 {
                    return Err("text record too long");
                }
                let text_bytes = take(&mut i, text_len)?;
                let text = std::str::from_utf8(text_bytes).map_err(|_| "invalid utf-8 text")?;
                if !text.is_empty() {
                    events.push(InputEvent::Text(text.to_string()));
                }
            }
            _ => return Err("unknown input record tag"),
        }
    }
    Ok(events)
}

fn decode_gamepad_body(bytes: &[u8], i: &mut usize, slot: u8, flags: u8) -> Result<InputEvent, &'static str> {
    if flags & 1 == 0 {
        return Ok(InputEvent::Gamepad {
            slot,
            connected: false,
            axes: [0.0; 4],
            buttons: [0.0; 17],
            triggers: [0.0; 2],
        });
    }
    let mut take = |n: usize| -> Result<&[u8], &'static str> {
        if *i + n > bytes.len() {
            return Err("truncated input record");
        }
        let slice = &bytes[*i..*i + n];
        *i += n;
        Ok(slice)
    };
    let mut axes = [0.0f32; 4];
    for axis in axes.iter_mut() {
        let b = take(2)?;
        *axis = (i16::from_le_bytes([b[0], b[1]]) as f32 / 32767.0).clamp(-1.0, 1.0);
    }
    let mut triggers = [0.0f32; 2];
    for trigger in triggers.iter_mut() {
        let b = take(2)?;
        *trigger = u16::from_le_bytes([b[0], b[1]]) as f32 / 65535.0;
    }
    let mut buttons = [0.0f32; 17];
    let b = take(17)?;
    for (button, raw) in buttons.iter_mut().zip(b.iter()) {
        *button = *raw as f32 / 255.0;
    }
    Ok(InputEvent::Gamepad {
        slot,
        connected: true,
        axes,
        buttons,
        triggers,
    })
}

/// Translate one legacy JSON `{"type":"input", ...}` message into an [`InputEvent`].
pub fn parse_json_input(value: &Value) -> Option<InputEvent> {
    let kind = value.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "key" => {
            let action = value.get("action").and_then(Value::as_str).unwrap_or("");
            let code = value.get("code").and_then(Value::as_str).unwrap_or("");
            if code.is_empty() || keymap::lookup(code).is_none() {
                return None;
            }
            let down = match action {
                "down" => true,
                "up" => false,
                _ => return None,
            };
            Some(InputEvent::Key {
                code: code.to_string(),
                down,
            })
        }
        "mouse_move" => {
            let (Some(x), Some(y)) = (
                value.get("x").and_then(Value::as_f64),
                value.get("y").and_then(Value::as_f64),
            ) else {
                return None;
            };
            if !x.is_finite() || !y.is_finite() {
                return None;
            }
            Some(InputEvent::MouseAbs {
                x: x as f32,
                y: y as f32,
            })
        }
        "mouse_rel" => {
            let dx = value.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
            let dy = value.get("dy").and_then(Value::as_f64).unwrap_or(0.0);
            if !dx.is_finite() || !dy.is_finite() {
                return None;
            }
            Some(InputEvent::MouseRel { dx, dy })
        }
        "mouse_button" => {
            let button = value.get("button").and_then(Value::as_u64).unwrap_or(99) as u8;
            if button > 4 {
                return None;
            }
            let down = value.get("action").and_then(Value::as_str) == Some("down");
            Some(InputEvent::MouseButton { button, down })
        }
        "wheel" => {
            let dx = value.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
            let dy = value.get("dy").and_then(Value::as_f64).unwrap_or(0.0);
            if !dx.is_finite() || !dy.is_finite() {
                return None;
            }
            Some(InputEvent::Wheel { dx, dy })
        }
        "focus" => Some(InputEvent::Focus),
        "release_all" => Some(InputEvent::ReleaseAll),
        "gamepad" => {
            let slot = value.get("slot").and_then(Value::as_u64).unwrap_or(1) as u8;
            if !(1..=MAX_GAMEPAD_SLOTS as u8).contains(&slot) {
                return None;
            }
            let connected = value.get("connected").and_then(Value::as_bool).unwrap_or(true);
            let mut axes = [0.0f32; 4];
            if let Some(arr) = value.get("axes").and_then(Value::as_array) {
                for (i, slot) in axes.iter_mut().enumerate() {
                    *slot = arr
                        .get(i)
                        .and_then(Value::as_f64)
                        .map(|v| v as f32)
                        .unwrap_or(0.0)
                        .clamp(-1.0, 1.0);
                }
            }
            let mut buttons = [0.0f32; 17];
            if let Some(arr) = value.get("buttons").and_then(Value::as_array) {
                for (i, slot) in buttons.iter_mut().enumerate() {
                    *slot = arr
                        .get(i)
                        .and_then(Value::as_f64)
                        .map(|v| v as f32)
                        .unwrap_or(0.0)
                        .clamp(0.0, 1.0);
                }
            }
            let mut triggers = [buttons[6], buttons[7]];
            if let Some(arr) = value.get("triggers").and_then(Value::as_array) {
                for (i, slot) in triggers.iter_mut().enumerate() {
                    if let Some(v) = arr.get(i).and_then(Value::as_f64) {
                        *slot = (v as f32).clamp(0.0, 1.0);
                    }
                }
            }
            Some(InputEvent::Gamepad {
                slot,
                connected,
                axes,
                buttons,
                triggers,
            })
        }
        _ => None,
    }
}

pub struct InputController {
    state: Mutex<InputState>,
    gamepad: Mutex<GamepadRuntime>,
    claims: Mutex<[Option<GamepadSlotClaim>; MAX_GAMEPAD_SLOTS]>,
    rumble_tx: tokio::sync::broadcast::Sender<RumbleState>,
    dry_run: bool,
    started: Instant,
    last_focus_ms: AtomicU64,
    last_focus_hwnd: AtomicIsize,
    keys_injected: AtomicU64,
    mouse_injected: AtomicU64,
    gamepad_packets: AtomicU64,
    slot_packets: [AtomicU64; MAX_GAMEPAD_SLOTS],
    input_packets: AtomicU64,
    binary_packets: AtomicU64,
    input_events: AtomicU64,
    sendinput_batches: AtomicU64,
}

impl InputController {
    pub fn new(mode: GamepadMode) -> Self {
        let dry_run = std::env::var("LUMAPLAY_DRY_RUN_INPUT").map(|v| v == "1").unwrap_or(false);
        Self::with_dry_run(mode, dry_run)
    }

    fn with_dry_run(mode: GamepadMode, dry_run: bool) -> Self {
        let (rumble_tx, _) = tokio::sync::broadcast::channel::<RumbleState>(32);
        Self {
            state: Mutex::new(InputState::new()),
            gamepad: Mutex::new(build_gamepad_runtime(mode)),
            claims: Mutex::new(std::array::from_fn(|_| None)),
            rumble_tx,
            dry_run,
            started: Instant::now(),
            last_focus_ms: AtomicU64::new(0),
            last_focus_hwnd: AtomicIsize::new(0),
            keys_injected: AtomicU64::new(0),
            mouse_injected: AtomicU64::new(0),
            gamepad_packets: AtomicU64::new(0),
            slot_packets: std::array::from_fn(|_| AtomicU64::new(0)),
            input_packets: AtomicU64::new(0),
            binary_packets: AtomicU64::new(0),
            input_events: AtomicU64::new(0),
            sendinput_batches: AtomicU64::new(0),
        }
    }

    pub fn subscribe_rumble(&self) -> tokio::sync::broadcast::Receiver<RumbleState> {
        self.rumble_tx.subscribe()
    }

    pub fn backend(&self) -> GamepadBackend {
        self.gamepad.lock().backend
    }

    pub fn backend_reason(&self) -> String {
        self.gamepad.lock().reason.clone()
    }

    /// Re-detect / switch the gamepad backend at runtime (settings change or driver install).
    /// Slot claims survive a backend switch so browsers keep their P1–P4 identities.
    pub fn set_mode(&self, mode: GamepadMode) {
        self.release_all_gamepads(true);
        let runtime = build_gamepad_runtime(mode);
        *self.gamepad.lock() = runtime;
    }

    pub fn metrics(&self) -> InputMetrics {
        let gp = self.gamepad.lock();
        InputMetrics {
            keys_injected: self.keys_injected.load(Ordering::Relaxed),
            mouse_injected: self.mouse_injected.load(Ordering::Relaxed),
            gamepad_packets: self.gamepad_packets.load(Ordering::Relaxed),
            input_packets: self.input_packets.load(Ordering::Relaxed),
            binary_packets: self.binary_packets.load(Ordering::Relaxed),
            input_events: self.input_events.load(Ordering::Relaxed),
            sendinput_batches: self.sendinput_batches.load(Ordering::Relaxed),
            backend: gp.backend,
            backend_reason: gp.reason.clone(),
        }
    }

    // ------------------------------------------------------------------
    // Multi-player gamepad slots (P1–P4)
    // ------------------------------------------------------------------

    /// Claim (or keep) a controller slot for a browser tab. `requested` is a 1-based slot
    /// (`Some(1..=4)`); `None` asks the host to auto-assign the lowest free slot.
    /// Returns the assigned 1-based slot. Re-claiming the same `(client_id, pad_index)` keeps
    /// its current slot unless a different free slot was explicitly requested.
    pub fn claim_gamepad_slot(
        &self,
        client_id: u64,
        pad_index: u8,
        requested: Option<u8>,
        label: &str,
    ) -> Result<u8, String> {
        let label = sanitize_slot_label(label);
        let now = epoch_ms();
        let mut claims = self.claims.lock();
        let existing = claims.iter().position(|c| {
            matches!(c, Some(x) if x.client_id == client_id && x.pad_index == pad_index)
        });
        if let Some(cur) = existing {
            if requested.is_none() || requested == Some(cur as u8 + 1) {
                if let Some(c) = claims[cur].as_mut() {
                    c.label = label;
                }
                return Ok(cur as u8 + 1);
            }
        }
        let want_idx = match requested {
            Some(slot) => {
                if slot == 0 || slot as usize > MAX_GAMEPAD_SLOTS {
                    return Err(format!("无效的手柄槽位：P{slot}（可用 P1–P{MAX_GAMEPAD_SLOTS}）"));
                }
                let idx = slot as usize - 1;
                if let Some(owner) = &claims[idx] {
                    if !(owner.client_id == client_id && owner.pad_index == pad_index) {
                        return Err(format!("手柄槽位 P{slot} 已被其他玩家占用"));
                    }
                }
                idx
            }
            None => (0..MAX_GAMEPAD_SLOTS)
                .find(|&i| claims[i].is_none() || existing == Some(i))
                .ok_or_else(|| {
                    format!("{MAX_GAMEPAD_SLOTS} 个手柄槽位（P1–P{MAX_GAMEPAD_SLOTS}）已全部占用")
                })?,
        };
        let moved_from = existing.filter(|&old| old != want_idx);
        if let Some(old) = moved_from {
            claims[old] = None;
            // Reset the old slot while still holding the claims lock (lock order: claims → gamepad).
            self.release_gamepad_slot(old, true);
        }
        claims[want_idx] = Some(GamepadSlotClaim {
            slot: want_idx as u8 + 1,
            client_id,
            pad_index,
            label,
            claimed_at_ms: now,
        });
        Ok(want_idx as u8 + 1)
    }

    pub fn gamepad_claim_for(&self, client_id: u64, pad_index: u8) -> Option<u8> {
        let claims = self.claims.lock();
        claims
            .iter()
            .flatten()
            .find(|c| c.client_id == client_id && c.pad_index == pad_index)
            .map(|c| c.slot)
    }

    /// Release one browser gamepad's slot (physical disconnect or explicit release).
    pub fn release_gamepad_claim(&self, client_id: u64, pad_index: u8) -> Option<u8> {
        let mut claims = self.claims.lock();
        let idx = claims.iter().position(|c| {
            matches!(c, Some(x) if x.client_id == client_id && x.pad_index == pad_index)
        })?;
        claims[idx] = None;
        self.release_gamepad_slot(idx, true);
        Some(idx as u8 + 1)
    }

    /// Release every slot owned by a disconnected browser session.
    pub fn release_client_gamepads(&self, client_id: u64) -> Vec<u8> {
        let mut claims = self.claims.lock();
        let mut freed = Vec::new();
        for idx in 0..MAX_GAMEPAD_SLOTS {
            let owned = matches!(&claims[idx], Some(c) if c.client_id == client_id);
            if owned {
                claims[idx] = None;
                self.release_gamepad_slot(idx, true);
                freed.push(idx as u8 + 1);
            }
        }
        freed
    }

    /// Auto-heal a missing claim when a slotted packet arrives (e.g. after a claim race).
    /// Returns false when another browser owns `slot` and this packet must be ignored.
    fn ensure_gamepad_slot_owner(&self, slot: u8, client_id: Option<u64>) -> bool {
        let Some(cid) = client_id else {
            // Legacy / direct API clients without a session id keep pre-multiplayer behavior.
            return true;
        };
        if slot == 0 || slot as usize > MAX_GAMEPAD_SLOTS {
            return false;
        }
        let idx = slot as usize - 1;
        let mut claims = self.claims.lock();
        match &claims[idx] {
            Some(c) => c.client_id == cid,
            None => {
                claims[idx] = Some(GamepadSlotClaim {
                    slot,
                    client_id: cid,
                    pad_index: slot - 1,
                    label: "手柄".to_string(),
                    claimed_at_ms: epoch_ms(),
                });
                true
            }
        }
    }

    /// Slot overview for `/api/status`, the Native GUI and Host Hub.
    pub fn gamepad_slots_json(&self) -> Vec<Value> {
        let claims = self.claims.lock().clone();
        let gp = self.gamepad.lock();
        (0..MAX_GAMEPAD_SLOTS)
            .map(|idx| {
                let claim = claims[idx].as_ref();
                let slot = &gp.slots[idx];
                json!({
                    "slot": idx + 1,
                    "name": format!("P{}", idx + 1),
                    "occupied": claim.is_some(),
                    "client_id": claim.map(|c| c.client_id),
                    "pad_index": claim.map(|c| c.pad_index),
                    "label": claim.map(|c| c.label.clone()).unwrap_or_default(),
                    "claimed_at_ms": claim.map(|c| c.claimed_at_ms),
                    "attached": slot.vigem_attached,
                    "active": slot.has_state,
                    "packets": self.slot_packets[idx].load(Ordering::Relaxed),
                    "last_packet_age_ms": slot.last_packet.map(|t| t.elapsed().as_millis() as u64),
                    "error": slot.last_error,
                })
            })
            .collect()
    }

    // ------------------------------------------------------------------
    // Batched SendInput wrappers
    // ------------------------------------------------------------------

    fn push_key_scan(&self, out: &mut Vec<INPUT>, scan: u16, extended: bool, up: bool) {
        self.keys_injected.fetch_add(1, Ordering::Relaxed);
        let mut flags = KEYEVENTF_SCANCODE.0;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY.0;
        }
        if up {
            flags |= KEYEVENTF_KEYUP.0;
        }
        out.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: scan,
                    dwFlags: KEYBD_EVENT_FLAGS(flags),
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }

    fn push_unicode(&self, out: &mut Vec<INPUT>, unit: u16, up: bool) {
        self.keys_injected.fetch_add(1, Ordering::Relaxed);
        let mut flags = KEYEVENTF_UNICODE.0;
        if up {
            flags |= KEYEVENTF_KEYUP.0;
        }
        out.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: KEYBD_EVENT_FLAGS(flags),
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }

    /// Type arbitrary Unicode text into the focused window using `KEYEVENTF_UNICODE`.
    /// Newlines / tabs are sent as real Enter / Tab scan codes so games and consoles
    /// treat them as key presses rather than literal control characters.
    pub fn inject_text(&self, text: &str) {
        let mut out: Vec<INPUT> = Vec::new();
        for ch in text.chars().take(2000) {
            match ch {
                '\r' => {}
                '\n' => {
                    self.push_key_scan(&mut out, 0x1C, false, false);
                    self.push_key_scan(&mut out, 0x1C, false, true);
                }
                '\t' => {
                    self.push_key_scan(&mut out, 0x0F, false, false);
                    self.push_key_scan(&mut out, 0x0F, false, true);
                }
                _ => {
                    let mut buf = [0u16; 2];
                    for unit in ch.encode_utf16(&mut buf) {
                        self.push_unicode(&mut out, *unit, false);
                        self.push_unicode(&mut out, *unit, true);
                    }
                }
            }
        }
        self.flush_inputs(&mut out);
    }

    fn send_key_code(&self, out: &mut Vec<INPUT>, code: &str, down: bool) {
        if let Some((scan, ext)) = keymap::lookup(code) {
            self.push_key_scan(out, scan, ext, !down);
        }
    }

    fn push_mouse_raw(&self, out: &mut Vec<INPUT>, dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) {
        self.mouse_injected.fetch_add(1, Ordering::Relaxed);
        out.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }

    /// Submit all queued Win32 inputs in a single `SendInput` call. This is atomic with
    /// respect to other input injectors and avoids one syscall per key / mouse record.
    fn flush_inputs(&self, out: &mut Vec<INPUT>) {
        if out.is_empty() {
            return;
        }
        self.sendinput_batches.fetch_add(1, Ordering::Relaxed);
        if !self.dry_run {
            unsafe {
                SendInput(out.as_slice(), size_of::<INPUT>() as i32);
            }
        }
        out.clear();
    }

    fn inject_relative_pixels(&self, state: &mut InputState, out: &mut Vec<INPUT>, dx: f64, dy: f64) {
        let fx = state.mouse_frac.0 + dx as f32;
        let fy = state.mouse_frac.1 + dy as f32;
        let ix = fx.trunc() as i32;
        let iy = fy.trunc() as i32;
        state.mouse_frac = (fx - ix as f32, fy - iy as f32);
        let ix = ix.clamp(-4000, 4000);
        let iy = iy.clamp(-4000, 4000);
        if ix != 0 || iy != 0 {
            self.push_mouse_raw(out, ix, iy, 0, MOUSEEVENTF_MOVE);
        }
    }

    fn inject_mouse_button(&self, state: &mut InputState, out: &mut Vec<INPUT>, button: u8, down: bool) {
        let (bit, flag, xdata) = match button {
            0 => (1u8 << 0, if down { MOUSEEVENTF_LEFTDOWN } else { MOUSEEVENTF_LEFTUP }, 0),
            1 => (1u8 << 1, if down { MOUSEEVENTF_MIDDLEDOWN } else { MOUSEEVENTF_MIDDLEUP }, 0),
            2 => (1u8 << 2, if down { MOUSEEVENTF_RIGHTDOWN } else { MOUSEEVENTF_RIGHTUP }, 0),
            3 => (1u8 << 3, if down { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 1),
            4 => (1u8 << 4, if down { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 2),
            _ => return,
        };
        if down {
            state.pressed_buttons |= bit;
        } else {
            state.pressed_buttons &= !bit;
        }
        self.push_mouse_raw(out, 0, 0, xdata, flag);
    }

    fn inject_mouse_absolute(&self, out: &mut Vec<INPUT>, nx: f32, ny: f32, geometry: &TargetGeometry) {
        let rect = geometry.rect;
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        let v = winutil::virtual_screen();
        let px = rect.left as f32 + nx.clamp(0.0, 1.0) * rect.width as f32;
        let py = rect.top as f32 + ny.clamp(0.0, 1.0) * rect.height as f32;
        let vw = v.width.saturating_sub(1).max(1) as f32;
        let vh = v.height.saturating_sub(1).max(1) as f32;
        let ax = ((px - v.left as f32) * 65535.0 / vw).round().clamp(0.0, 65535.0) as i32;
        let ay = ((py - v.top as f32) * 65535.0 / vh).round().clamp(0.0, 65535.0) as i32;
        let flags = MOUSE_EVENT_FLAGS(
            MOUSEEVENTF_MOVE.0 | MOUSEEVENTF_ABSOLUTE.0 | MOUSEEVENTF_VIRTUALDESK.0,
        );
        self.push_mouse_raw(out, ax, ay, 0, flags);
    }

    fn focus_target(&self, geometry: &TargetGeometry) {
        let Some(hwnd) = geometry.hwnd else { return };
        if winutil::is_foreground(hwnd) {
            return;
        }
        let now = self.started.elapsed().as_millis() as u64;
        let last = self.last_focus_ms.load(Ordering::Relaxed);
        let last_hwnd = self.last_focus_hwnd.load(Ordering::Relaxed);
        if last_hwnd == hwnd && now.saturating_sub(last) < FOCUS_RETRY_INTERVAL_MS {
            return;
        }
        self.last_focus_ms.store(now, Ordering::Relaxed);
        self.last_focus_hwnd.store(hwnd, Ordering::Relaxed);
        winutil::ensure_foreground(hwnd);
    }

    // ------------------------------------------------------------------
    // Client message handling
    // ------------------------------------------------------------------

    /// Handle one legacy `{"type":"input", ...}` JSON message from the browser client.
    pub fn handle_message(&self, value: &Value, geometry: &TargetGeometry) {
        self.handle_message_for_client(value, geometry, None);
    }

    /// JSON input bound to a specific browser session (used for per-client gamepad ownership).
    pub fn handle_message_for_client(
        &self,
        value: &Value,
        geometry: &TargetGeometry,
        client_id: Option<u64>,
    ) {
        let Some(event) = parse_json_input(value) else {
            return;
        };
        self.input_packets.fetch_add(1, Ordering::Relaxed);
        self.input_events.fetch_add(1, Ordering::Relaxed);
        self.handle_events_for_client(&[event], geometry, client_id);
    }

    /// Handle one binary `LUI1` packet. A single packet is decoded and injected as one
    /// batch, so e.g. `key down + key up` only performs one `SendInput` call.
    pub fn handle_binary(&self, bytes: &[u8], geometry: &TargetGeometry) {
        self.handle_binary_for_client(bytes, geometry, None);
    }

    /// Binary `LUI1` packet bound to a browser session, enforcing per-client gamepad slots.
    pub fn handle_binary_for_client(
        &self,
        bytes: &[u8],
        geometry: &TargetGeometry,
        client_id: Option<u64>,
    ) {
        self.binary_packets.fetch_add(1, Ordering::Relaxed);
        self.input_packets.fetch_add(1, Ordering::Relaxed);
        let events = match decode_binary_packet(bytes) {
            Ok(e) => e,
            Err(_) => return,
        };
        if events.is_empty() {
            return;
        }
        self.input_events.fetch_add(events.len() as u64, Ordering::Relaxed);
        self.handle_events_for_client(&events, geometry, client_id);
    }

    /// Handle one Unicode text payload (clipboard paste / hub text box / `kind:"text"`).
    /// Counts as one input packet + event so telemetry matches other input paths.
    pub fn handle_text(&self, text: &str, geometry: &TargetGeometry) {
        if text.is_empty() {
            return;
        }
        self.input_packets.fetch_add(1, Ordering::Relaxed);
        self.input_events.fetch_add(1, Ordering::Relaxed);
        self.handle_events(&[InputEvent::Text(text.to_string())], geometry);
    }

    /// Apply a decoded batch in order, coalescing all keyboard / mouse work into one
    /// `SendInput` submission at the end of the batch.
    pub fn handle_events(&self, events: &[InputEvent], geometry: &TargetGeometry) {
        self.handle_events_for_client(events, geometry, None);
    }

    fn handle_events_for_client(
        &self,
        events: &[InputEvent],
        geometry: &TargetGeometry,
        client_id: Option<u64>,
    ) {
        if events.is_empty() {
            return;
        }
        let needs_focus = events.iter().any(|e| {
            matches!(
                e,
                InputEvent::Text(_) | InputEvent::Key { down: true, .. } | InputEvent::MouseButton { down: true, .. } | InputEvent::Focus
            )
        });
        if needs_focus {
            self.focus_target(geometry);
        }
        let mut pending: Vec<INPUT> = Vec::with_capacity(events.len());
        for event in events {
            match event {
                InputEvent::Key { code, down } => {
                    let mut st = self.state.lock();
                    if *down {
                        if st.pressed_keys.insert(code.clone()) {
                            self.send_key_code(&mut pending, code, true);
                        }
                    } else if st.pressed_keys.remove(code) {
                        self.send_key_code(&mut pending, code, false);
                    }
                }
                InputEvent::MouseRel { dx, dy } => {
                    let mut st = self.state.lock();
                    self.inject_relative_pixels(
                        &mut st,
                        &mut pending,
                        dx.clamp(-3000.0, 3000.0),
                        dy.clamp(-3000.0, 3000.0),
                    );
                }
                InputEvent::MouseAbs { x, y } => {
                    self.inject_mouse_absolute(&mut pending, *x, *y, geometry);
                }
                InputEvent::MouseButton { button, down } => {
                    let mut st = self.state.lock();
                    self.inject_mouse_button(&mut st, &mut pending, *button, *down);
                }
                InputEvent::Wheel { dx, dy } => {
                    // DOM delta: positive dy = scroll down. Windows wheel: positive = scroll up.
                    let vertical = (-dy).round().clamp(-2400.0, 2400.0) as i32;
                    let horizontal = dx.round().clamp(-2400.0, 2400.0) as i32;
                    if vertical != 0 {
                        self.push_mouse_raw(&mut pending, 0, 0, vertical as u32, MOUSEEVENTF_WHEEL);
                    }
                    if horizontal != 0 {
                        self.push_mouse_raw(&mut pending, 0, 0, horizontal as u32, MOUSEEVENTF_HWHEEL);
                    }
                }
                InputEvent::ReleaseAll => {
                    self.flush_inputs(&mut pending);
                    self.release_all();
                }
                InputEvent::Gamepad {
                    slot,
                    connected,
                    axes,
                    buttons,
                    triggers,
                } => {
                    let slot = *slot;
                    if slot == 0
                        || slot as usize > MAX_GAMEPAD_SLOTS
                        || !self.ensure_gamepad_slot_owner(slot, client_id)
                    {
                        continue;
                    }
                    self.flush_inputs(&mut pending);
                    self.apply_gamepad(slot, *connected, axes, buttons, triggers, geometry);
                }
                InputEvent::Text(text) => {
                    self.flush_inputs(&mut pending);
                    self.inject_text(text);
                }
                InputEvent::Focus => {}
            }
        }
        self.flush_inputs(&mut pending);
    }

    // ------------------------------------------------------------------
    // Gamepad
    // ------------------------------------------------------------------

    fn apply_gamepad(
        &self,
        slot: u8,
        connected: bool,
        axes: &[f32; 4],
        buttons: &[f32; 17],
        triggers: &[f32; 2],
        geometry: &TargetGeometry,
    ) {
        if slot == 0 || slot as usize > MAX_GAMEPAD_SLOTS {
            return;
        }
        let idx = slot as usize - 1;
        let backend = self.gamepad.lock().backend;
        if backend == GamepadBackend::Off {
            return;
        }
        self.gamepad_packets.fetch_add(1, Ordering::Relaxed);
        self.slot_packets[idx].fetch_add(1, Ordering::Relaxed);
        if !connected {
            self.release_gamepad_slot(idx, false);
            return;
        }

        let now = Instant::now();
        match backend {
            GamepadBackend::Vigem => {
                let mut gp = self.gamepad.lock();
                let gs = &mut gp.slots[idx];
                gs.last_packet = Some(now);
                gs.has_state = true;
                if gs.vigem.is_none() {
                    return;
                }
                let report = build_x360_report(axes, buttons, triggers);
                if !gs.vigem_attached {
                    let mut attached_now = false;
                    let mut plugin_error = None;
                    if let Some(target) = gs.vigem.as_mut() {
                        match target.plugin() {
                            Ok(()) => {
                                let _ = target.wait_ready();
                                attached_now = true;
                                // Forward rumble packets from this slot's virtual controller to
                                // browsers; the browser matches `slot` to the owning gamepad.
                                if let Ok(notif) = target.request_notification() {
                                    let tx = self.rumble_tx.clone();
                                    let slot_no = slot;
                                    notif.spawn_thread(move |_, n: vigem_client::XNotification| {
                                        let _ = tx.send(RumbleState {
                                            slot: slot_no,
                                            left: n.large_motor as f32 / 255.0,
                                            right: n.small_motor as f32 / 255.0,
                                        });
                                    });
                                }
                            }
                            Err(e) => {
                                plugin_error = Some(format!("P{slot} 插入虚拟手柄失败：{:?}", e));
                            }
                        }
                    }
                    if let Some(err) = plugin_error {
                        gs.last_error = Some(err);
                        return;
                    }
                    if attached_now {
                        gs.vigem_attached = true;
                        gs.last_error = None;
                    }
                }
                if let Some(target) = gs.vigem.as_mut() {
                    if let Err(e) = target.update(&report) {
                        // The device may still be enumerating right after plug-in; retry once.
                        std::thread::sleep(Duration::from_millis(15));
                        if let Err(e2) = target.update(&report) {
                            gs.last_error = Some(format!("P{slot} 更新虚拟手柄失败：{:?}", e2));
                        } else {
                            let _ = e;
                        }
                    }
                }
            }
            GamepadBackend::Keyboard => {
                // Keyboard/mouse fallback is inherently single-player: only P1 maps onto
                // keys/mouse. P2–P4 still track their virtual state and packet counters so
                // the host UI can show them, but do not steal P1's keyboard.
                if slot != 1 {
                    let mut gp = self.gamepad.lock();
                    let gs = &mut gp.slots[idx];
                    gs.last_packet = Some(now);
                    gs.has_state = true;
                    return;
                }
                // Build the desired fallback state.
                let mut desired: HashSet<&'static str> = HashSet::new();
                let dz = |v: f32| -> f32 {
                    let a = v.abs();
                    if a < 0.28 {
                        0.0
                    } else {
                        v.signum() * ((a - 0.28) / 0.72).powf(1.35)
                    }
                };
                let lx = dz(axes[0]);
                let ly = dz(axes[1]);
                if ly < -0.3 {
                    desired.insert("KeyW");
                }
                if ly > 0.3 {
                    desired.insert("KeyS");
                }
                if lx < -0.3 {
                    desired.insert("KeyA");
                }
                if lx > 0.3 {
                    desired.insert("KeyD");
                }
                let held = |btn: usize| buttons.get(btn).copied().unwrap_or(0.0) > 0.5;
                if held(12) {
                    desired.insert("ArrowUp");
                }
                if held(13) {
                    desired.insert("ArrowDown");
                }
                if held(14) {
                    desired.insert("ArrowLeft");
                }
                if held(15) {
                    desired.insert("ArrowRight");
                }
                if held(0) {
                    desired.insert("Space");
                }
                if held(1) {
                    desired.insert("ControlLeft");
                }
                if held(2) {
                    desired.insert("KeyR");
                }
                if held(3) {
                    desired.insert("KeyE");
                }
                if held(4) {
                    desired.insert("KeyQ");
                }
                if held(5) {
                    desired.insert("KeyF");
                }
                if held(8) {
                    desired.insert("Tab");
                }
                if held(9) {
                    desired.insert("Escape");
                }
                if held(10) {
                    desired.insert("ShiftLeft");
                }
                if held(11) {
                    desired.insert("KeyC");
                }
                if held(16) {
                    desired.insert("Enter");
                }

                // LT -> left mouse, RT -> right mouse (useful for shooters).
                let mut desired_mouse = 0u8;
                if triggers[0] > 0.35 {
                    desired_mouse |= 1 << 0;
                }
                if triggers[1] > 0.35 {
                    desired_mouse |= 1 << 2;
                }

                let rx = dz(axes[2]);
                let ry = dz(axes[3]);

                let (dt, to_release, to_press, changed_down, changed_up) = {
                    let mut gp = self.gamepad.lock();
                    let gs = &mut gp.slots[0];
                    let dt = gs
                        .last_packet
                        .map(|t| now.duration_since(t).as_secs_f32())
                        .unwrap_or(1.0 / 60.0)
                        .clamp(0.004, 0.1);
                    gs.last_packet = Some(now);
                    gs.has_state = true;
                    let to_release: Vec<String> = gs
                        .fallback_keys
                        .iter()
                        .filter(|k| !desired.contains(k.as_str()))
                        .cloned()
                        .collect();
                    for k in &to_release {
                        gs.fallback_keys.remove(k);
                    }
                    let mut to_press: Vec<String> = Vec::new();
                    for k in &desired {
                        if !gs.fallback_keys.contains(*k) {
                            gs.fallback_keys.insert((*k).to_string());
                            to_press.push((*k).to_string());
                        }
                    }
                    let changed_down = desired_mouse & !gs.fallback_buttons;
                    let changed_up = gs.fallback_buttons & !desired_mouse;
                    gs.fallback_buttons = desired_mouse;
                    (dt, to_release, to_press, changed_down, changed_up)
                };

                self.focus_target(geometry);
                let mut pending: Vec<INPUT> = Vec::with_capacity(8);
                for k in to_release {
                    self.send_key_code(&mut pending, &k, false);
                }
                for k in to_press {
                    self.send_key_code(&mut pending, &k, true);
                }
                for b in 0..3u8 {
                    let bit = 1 << b;
                    if changed_up & bit != 0 {
                        let (flag, xdata) = state_button_flag(b, false);
                        self.push_mouse_raw(&mut pending, 0, 0, xdata, flag);
                    }
                    if changed_down & bit != 0 {
                        let (flag, xdata) = state_button_flag(b, true);
                        self.push_mouse_raw(&mut pending, 0, 0, xdata, flag);
                    }
                }
                // Right stick -> relative mouse. Scale by packet delta time.
                if rx != 0.0 || ry != 0.0 {
                    let dx = rx * 1500.0 * dt;
                    let dy = ry * 1100.0 * dt;
                    let mut st = self.state.lock();
                    self.inject_relative_pixels(&mut st, &mut pending, dx as f64, dy as f64);
                }
                self.flush_inputs(&mut pending);
            }
            GamepadBackend::Off => {}
        }
    }

    /// Release keyboard/mouse state shared by all clients (and reset mouse sub-pixel state).
    fn release_shared_inputs(&self) {
        let mut st = self.state.lock();
        let mut pending: Vec<INPUT> = Vec::new();
        let keys: Vec<String> = st.pressed_keys.drain().collect();
        for k in keys {
            self.send_key_code(&mut pending, &k, false);
        }
        for b in 0..5u8 {
            let bit = 1u8 << b;
            if st.pressed_buttons & bit != 0 {
                self.inject_mouse_button(&mut st, &mut pending, b, false);
            }
        }
        st.pressed_buttons = 0;
        st.mouse_frac = (0.0, 0.0);
        self.flush_inputs(&mut pending);
    }

    /// Neutralize and optionally unplug one slot's virtual controller (1-based slot index-1).
    /// Releases any keyboard/mouse events that slot's fallback mapping was holding.
    fn release_gamepad_slot(&self, idx: usize, unplug: bool) {
        if idx >= MAX_GAMEPAD_SLOTS {
            return;
        }
        let (fb_keys, fb_buttons) = {
            let mut gp = self.gamepad.lock();
            let gs = &mut gp.slots[idx];
            let keys: Vec<String> = gs.fallback_keys.drain().collect();
            let buttons = gs.fallback_buttons;
            gs.fallback_buttons = 0;
            (keys, buttons)
        };
        if !fb_keys.is_empty() || fb_buttons != 0 {
            let mut pending: Vec<INPUT> = Vec::new();
            for k in fb_keys {
                self.send_key_code(&mut pending, &k, false);
            }
            for b in 0..5u8 {
                if fb_buttons & (1u8 << b) != 0 {
                    let (flag, xdata) = state_button_flag(b, false);
                    self.push_mouse_raw(&mut pending, 0, 0, xdata, flag);
                }
            }
            self.flush_inputs(&mut pending);
        }
        let mut gp = self.gamepad.lock();
        let gs = &mut gp.slots[idx];
        if gs.vigem_attached && gs.has_state {
            if let Some(target) = gs.vigem.as_mut() {
                let neutral = vigem_client::XGamepad::default();
                let _ = target.update(&neutral);
            }
        }
        gs.has_state = false;
        if unplug {
            if gs.vigem_attached {
                if let Some(target) = gs.vigem.as_mut() {
                    let _ = target.unplug();
                }
            }
            gs.vigem_attached = false;
            gs.last_packet = None;
        }
    }

    /// Release fallback keys and neutralize every active slot without dropping claims/virtual pads.
    fn release_all_gamepads(&self, unplug: bool) {
        for idx in 0..MAX_GAMEPAD_SLOTS {
            self.release_gamepad_slot(idx, unplug);
        }
    }

    /// Release every key / mouse button currently held and neutralize all gamepads (keeps claims).
    pub fn release_all(&self) {
        self.release_shared_inputs();
        self.release_all_gamepads(false);
    }

    /// Called by the housekeeping task to clear stale gamepad state without touching live slots.
    pub fn housekeeping(&self) {
        let now = Instant::now();
        let (neutral, unplug) = {
            let gp = self.gamepad.lock();
            let mut neutral = Vec::new();
            let mut unplug = Vec::new();
            for idx in 0..MAX_GAMEPAD_SLOTS {
                let gs = &gp.slots[idx];
                let stale_state = gs
                    .last_packet
                    .map(|t| now.duration_since(t) > Duration::from_millis(1500))
                    .unwrap_or(true);
                let stale_device = gs
                    .last_packet
                    .map(|t| now.duration_since(t) > Duration::from_secs(25))
                    .unwrap_or(true);
                if gs.has_state && stale_state {
                    neutral.push(idx);
                } else if gs.vigem_attached && stale_device {
                    unplug.push(idx);
                }
            }
            (neutral, unplug)
        };
        for idx in neutral {
            self.release_gamepad_slot(idx, false);
        }
        for idx in unplug {
            self.release_gamepad_slot(idx, true);
        }
    }

    /// Global reset (host shutdown / kick everyone): drop all slots, unplug virtual pads and
    /// release every held key.
    pub fn on_client_disconnect(&self) {
        self.release_shared_inputs();
        self.claims.lock().fill(None);
        self.release_all_gamepads(true);
    }

    /// Per-session disconnect: release shared held keys and only this client's controller slots.
    /// Controllers owned by other players stay connected and keep their state.
    pub fn on_client_disconnect_for(&self, client_id: u64) {
        self.release_shared_inputs();
        let _ = self.release_client_gamepads(client_id);
    }
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn sanitize_slot_label(label: &str) -> String {
    let cleaned: String = label
        .chars()
        .filter(|c| !c.is_control())
        .take(48)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "手柄".to_string()
    } else {
        trimmed.to_string()
    }
}

fn state_button_flag(button: u8, down: bool) -> (MOUSE_EVENT_FLAGS, u32) {
    match button {
        0 => (if down { MOUSEEVENTF_LEFTDOWN } else { MOUSEEVENTF_LEFTUP }, 0),
        1 => (if down { MOUSEEVENTF_MIDDLEDOWN } else { MOUSEEVENTF_MIDDLEUP }, 0),
        2 => (if down { MOUSEEVENTF_RIGHTDOWN } else { MOUSEEVENTF_RIGHTUP }, 0),
        3 => (if down { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 1),
        4 => (if down { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 2),
        _ => (MOUSEEVENTF_MOVE, 0),
    }
}

fn build_x360_report(axes: &[f32; 4], buttons: &[f32; 17], triggers: &[f32; 2]) -> vigem_client::XGamepad {
    let held = |i: usize| buttons.get(i).copied().unwrap_or(0.0) > 0.5;
    let mut bits: u16 = 0;
    if held(12) { bits |= 0x0001; }
    if held(13) { bits |= 0x0002; }
    if held(14) { bits |= 0x0004; }
    if held(15) { bits |= 0x0008; }
    if held(9) { bits |= 0x0010; }
    if held(8) { bits |= 0x0020; }
    if held(10) { bits |= 0x0040; }
    if held(11) { bits |= 0x0080; }
    if held(4) { bits |= 0x0100; }
    if held(5) { bits |= 0x0200; }
    if held(16) { bits |= 0x0400; }
    if held(0) { bits |= 0x1000; }
    if held(1) { bits |= 0x2000; }
    if held(2) { bits |= 0x4000; }
    if held(3) { bits |= 0x8000; }

    let axis = |v: f32| -> i16 { (v.clamp(-1.0, 1.0) * 32767.0).round() as i16 };
    vigem_client::XGamepad {
        buttons: vigem_client::XButtons { raw: bits },
        left_trigger: (triggers[0].clamp(0.0, 1.0) * 255.0).round() as u8,
        right_trigger: (triggers[1].clamp(0.0, 1.0) * 255.0).round() as u8,
        thumb_lx: axis(axes[0]),
        // Browser gamepad axes: +Y is down. XInput: +Y is up.
        thumb_ly: axis(-axes[1]),
        thumb_rx: axis(axes[2]),
        thumb_ry: axis(-axes[3]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::winutil::RectPhys;

    fn test_geometry() -> TargetGeometry {
        TargetGeometry {
            rect: RectPhys {
                left: 0,
                top: 0,
                width: 1920,
                height: 1080,
            },
            hwnd: None,
            monitor: None,
            label: "test".to_string(),
        }
    }

    fn key_record(code: &str, down: bool) -> Vec<u8> {
        let mut v = vec![tags::KEY, u8::from(down), code.len() as u8];
        v.extend_from_slice(code.as_bytes());
        v
    }

    fn packet(records: &[u8]) -> Vec<u8> {
        let mut v = BINARY_MAGIC.to_vec();
        v.extend_from_slice(records);
        v
    }

    #[test]
    fn gamepad_backend_can_switch_at_runtime() {
        let input = InputController::new(GamepadMode::Off);
        assert_eq!(input.backend(), GamepadBackend::Off);
        assert_eq!(input.metrics().backend, GamepadBackend::Off);

        input.set_mode(GamepadMode::Keyboard);
        assert_eq!(input.backend(), GamepadBackend::Keyboard);

        input.set_mode(GamepadMode::Off);
        assert_eq!(input.backend(), GamepadBackend::Off);
        assert!(input.backend_reason().contains("关闭"));
    }

    #[test]
    fn binary_packet_batches_into_single_sendinput_batch() {
        let input = InputController::with_dry_run(GamepadMode::Off, true);
        let geom = test_geometry();
        let mut records = key_record("KeyW", true);
        records.extend(key_record("KeyW", false));
        records.extend_from_slice(&[tags::MOUSE_REL]);
        records.extend_from_slice(&42.0f32.to_le_bytes());
        records.extend_from_slice(&(-7.5f32).to_le_bytes());
        records.extend_from_slice(&[tags::MOUSE_BUTTON, 0, 1]);
        records.extend_from_slice(&[tags::MOUSE_BUTTON, 0, 0]);
        records.extend_from_slice(&[tags::WHEEL]);
        records.extend_from_slice(&(-120i16).to_le_bytes());
        records.extend_from_slice(&0i16.to_le_bytes());
        // Second mouse_rel still goes into the same batch.
        records.extend_from_slice(&[tags::MOUSE_REL]);
        records.extend_from_slice(&8.5f32.to_le_bytes());
        records.extend_from_slice(&4.0f32.to_le_bytes());

        input.handle_binary(&packet(&records), &geom);
        let m = input.metrics();
        assert_eq!(m.binary_packets, 1);
        assert_eq!(m.input_packets, 1);
        // 2 keys + 2 rel + 2 buttons + 1 wheel = 7 events
        assert_eq!(m.input_events, 7);
        assert_eq!(m.keys_injected, 2);
        assert_eq!(m.mouse_injected, 5);
        // All seven Win32 inputs were submitted as one atomic SendInput batch.
        assert_eq!(m.sendinput_batches, 1);
    }

    #[test]
    fn binary_packet_decodes_gamepad_precision_and_triggers() {
        let mut p = BINARY_MAGIC.to_vec();
        p.extend_from_slice(&[tags::GAMEPAD, 1]);
        for a in [0.5f32, -1.0, 0.0, 0.25] {
            p.extend_from_slice(&((a * 32767.0).round() as i16).to_le_bytes());
        }
        for t in [0.6f32, 0.25] {
            p.extend_from_slice(&((t * 65535.0).round() as u16).to_le_bytes());
        }
        let mut buttons = [0u8; 17];
        buttons[0] = 255; // A
        buttons[12] = 255; // D-pad up
        p.extend_from_slice(&buttons);

        let events = decode_binary_packet(&p).expect("decodes");
        assert_eq!(events.len(), 1);
        match &events[0] {
            InputEvent::Gamepad {
                slot,
                connected,
                axes,
                buttons,
                triggers,
            } => {
                assert_eq!(*slot, 1);
                assert!(*connected);
                assert!((axes[0] - 0.5).abs() < 0.001);
                assert!((axes[1] + 1.0).abs() < 0.001);
                assert!((axes[3] - 0.25).abs() < 0.001);
                assert!((triggers[0] - 0.6).abs() < 0.001);
                assert!((triggers[1] - 0.25).abs() < 0.001);
                assert!((buttons[0] - 1.0).abs() < 0.001);
                assert!((buttons[12] - 1.0).abs() < 0.001);
                assert_eq!(buttons[1], 0.0);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Disconnected snapshot is tag + flags only.
        let disconnect = decode_binary_packet(&packet(&[tags::GAMEPAD, 0])).expect("decodes");
        assert!(matches!(
            disconnect.as_slice(),
            [InputEvent::Gamepad { connected: false, .. }]
        ));
    }

    #[test]
    fn keyboard_fallback_gamepad_uses_single_batch() {
        let input = InputController::with_dry_run(GamepadMode::Keyboard, true);
        let geom = test_geometry();
        let mut p = BINARY_MAGIC.to_vec();
        p.extend_from_slice(&[tags::GAMEPAD, 1]);
        for a in [0.0f32, -1.0, 0.0, 0.0] {
            p.extend_from_slice(&((a * 32767.0).round() as i16).to_le_bytes());
        }
        for t in [0.0f32, 0.9] {
            p.extend_from_slice(&((t * 65535.0).round() as u16).to_le_bytes());
        }
        let mut buttons = [0u8; 17];
        buttons[0] = 255; // A -> Space
        buttons[12] = 255; // D-pad up -> ArrowUp
        p.extend_from_slice(&buttons);

        input.handle_binary(&p, &geom);
        let m = input.metrics();
        assert_eq!(m.gamepad_packets, 1);
        // Left stick up -> KeyW, A -> Space, D-pad up -> ArrowUp.
        assert_eq!(m.keys_injected, 3);
        // Pressed buttons + right trigger mouse down, all in a single batch.
        assert_eq!(m.sendinput_batches, 1);
        assert_eq!(m.mouse_injected, 1);

        // Neutral snapshot releases fallback keys and mouse button in one batch.
        let before_batches = input.metrics().sendinput_batches;
        let mut neutral = BINARY_MAGIC.to_vec();
        neutral.extend_from_slice(&[tags::GAMEPAD, 1]);
        neutral.extend_from_slice(&[0u8; 8]);
        neutral.extend_from_slice(&[0u8; 4]);
        neutral.extend_from_slice(&[0u8; 17]);
        input.handle_binary(&neutral, &geom);
        let m = input.metrics();
        assert_eq!(m.keys_injected, 6);
        assert_eq!(m.mouse_injected, 2);
        assert_eq!(m.sendinput_batches, before_batches + 1);
    }

    #[test]
    fn malformed_binary_packets_are_rejected_safely() {
        let geom = test_geometry();
        let input = InputController::with_dry_run(GamepadMode::Off, true);
        assert!(decode_binary_packet(b"").is_err());
        assert!(decode_binary_packet(b"NOPE\x01\x00\x00").is_err());
        // Truncated key record.
        assert!(decode_binary_packet(&packet(&[tags::KEY, 1, 4, b'K'])).is_err());
        // Unknown record tag.
        assert!(decode_binary_packet(&packet(&[0x7f, 1, 2, 3])).is_err());
        // Truncated gamepad payload.
        assert!(decode_binary_packet(&packet(&[tags::GAMEPAD, 1, 0, 0])).is_err());
        // Rejected packets must not inject anything or panic.
        input.handle_binary(&packet(&[tags::KEY, 1, 4, b'K']), &geom);
        let m = input.metrics();
        assert_eq!(m.keys_injected, 0);
        assert_eq!(m.mouse_injected, 0);
        assert_eq!(m.sendinput_batches, 0);
    }

    #[test]
    fn legacy_json_input_still_works() {
        let input = InputController::with_dry_run(GamepadMode::Off, true);
        let geom = test_geometry();
        input.handle_message(
            &serde_json::json!({"kind":"key","code":"KeyA","action":"down"}),
            &geom,
        );
        input.handle_message(
            &serde_json::json!({"kind":"mouse_rel","dx":5.5,"dy":-2.0}),
            &geom,
        );
        input.handle_message(
            &serde_json::json!({"kind":"mouse_move","x":0.25,"y":0.75}),
            &geom,
        );
        input.handle_message(
            &serde_json::json!({"kind":"wheel","dx":0,"dy":-120}),
            &geom,
        );
        // Invalid payloads are ignored.
        input.handle_message(
            &serde_json::json!({"kind":"key","code":"NotAKey","action":"down"}),
            &geom,
        );
        input.handle_message(
            &serde_json::json!({"kind":"mouse_button","button":9,"action":"down"}),
            &geom,
        );
        let m = input.metrics();
        assert_eq!(m.input_packets, 4);
        assert_eq!(m.input_events, 4);
        assert_eq!(m.keys_injected, 1);
        assert_eq!(m.mouse_injected, 3);
        assert_eq!(m.sendinput_batches, 4);
    }

    fn slotted_gamepad_packet(
        slot: u8,
        connected: bool,
        axes: [f32; 4],
        triggers: [f32; 2],
        buttons: [u8; 17],
    ) -> Vec<u8> {
        let mut p = BINARY_MAGIC.to_vec();
        p.extend_from_slice(&[tags::GAMEPAD_SLOTTED, slot, u8::from(connected)]);
        if connected {
            for a in axes {
                p.extend_from_slice(&((a * 32767.0).round() as i16).to_le_bytes());
            }
            for t in triggers {
                p.extend_from_slice(&((t * 65535.0).round() as u16).to_le_bytes());
            }
            p.extend_from_slice(&buttons);
        }
        p
    }

    #[test]
    fn slotted_gamepad_record_decodes_slot_and_rejects_invalid() {
        let mut buttons = [0u8; 17];
        buttons[0] = 255;
        let p = slotted_gamepad_packet(3, true, [0.5, -0.5, 0.0, 0.25], [0.4, 0.7], buttons);
        let events = decode_binary_packet(&p).expect("decodes");
        match &events[0] {
            InputEvent::Gamepad {
                slot,
                connected,
                axes,
                buttons,
                triggers,
            } => {
                assert_eq!(*slot, 3);
                assert!(*connected);
                assert!((axes[0] - 0.5).abs() < 0.001);
                assert!((axes[1] + 0.5).abs() < 0.001);
                assert!((triggers[1] - 0.7).abs() < 0.001);
                assert_eq!(buttons[0], 1.0);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        let disconnect = decode_binary_packet(&packet(&[tags::GAMEPAD_SLOTTED, 4, 0])).expect("decodes");
        assert!(matches!(
            disconnect.as_slice(),
            [InputEvent::Gamepad { slot: 4, connected: false, .. }]
        ));
        // Slot 0 and slot 5 are outside P1–P4 and must be rejected.
        assert!(decode_binary_packet(&packet(&[tags::GAMEPAD_SLOTTED, 0, 0])).is_err());
        assert!(decode_binary_packet(&packet(&[tags::GAMEPAD_SLOTTED, 5, 0])).is_err());
        // JSON fallback accepts an explicit slot and rejects invalid ones.
        let js = parse_json_input(&serde_json::json!({"kind":"gamepad","slot":2,"connected":true})).expect("parses");
        assert!(matches!(js, InputEvent::Gamepad { slot: 2, .. }));
        assert!(parse_json_input(&serde_json::json!({"kind":"gamepad","slot":9,"connected":true})).is_none());
    }

    #[test]
    fn gamepad_slots_assign_auto_switch_and_release_independently() {
        let input = InputController::with_dry_run(GamepadMode::Keyboard, true);
        assert_eq!(input.claim_gamepad_slot(101, 0, None, "Xbox 手柄").unwrap(), 1);
        assert_eq!(input.claim_gamepad_slot(202, 0, None, "DualSense").unwrap(), 2);
        // Re-claiming auto keeps the existing slot.
        assert_eq!(input.claim_gamepad_slot(101, 0, None, "Xbox 手柄").unwrap(), 1);
        // Asking for an occupied slot fails and leaves the old claim intact.
        let err = input.claim_gamepad_slot(101, 0, Some(2), "Xbox 手柄").unwrap_err();
        assert!(err.contains("P2") && err.contains("占用"), "{err}");
        assert_eq!(input.gamepad_claim_for(101, 0), Some(1));
        // Moving to a free slot works and frees the old slot.
        assert_eq!(input.claim_gamepad_slot(101, 0, Some(3), "Xbox 手柄").unwrap(), 3);
        assert_eq!(input.gamepad_claim_for(101, 0), Some(3));
        // Another client can auto-assign the freed P1, then P4 is the last free slot.
        assert_eq!(input.claim_gamepad_slot(303, 0, None, "Switch Pro").unwrap(), 1);
        assert_eq!(input.claim_gamepad_slot(404, 0, None, "手柄 4").unwrap(), 4);
        let full = input.claim_gamepad_slot(505, 0, None, "第五个").unwrap_err();
        assert!(full.contains("全部占用"), "{full}");
        // Slots snapshot is 1-based and reflects owners.
        let slots = input.gamepad_slots_json();
        assert_eq!(slots.len(), 4);
        assert_eq!(slots[0]["slot"], 1);
        assert_eq!(slots[0]["occupied"], true);
        assert_eq!(slots[0]["client_id"], 303);
        assert_eq!(slots[2]["client_id"], 101);
        // Disconnecting one client frees only its slots.
        let freed = input.release_client_gamepads(202);
        assert_eq!(freed, vec![2]);
        assert_eq!(input.gamepad_claim_for(202, 0), None);
        assert_eq!(input.gamepad_claim_for(101, 0), Some(3));
        assert_eq!(input.claim_gamepad_slot(505, 0, None, "第五个").unwrap(), 2);
        // Explicit gateway/off mode rebuilds keep ownership claims.
        input.set_mode(GamepadMode::Off);
        assert_eq!(input.gamepad_claim_for(101, 0), Some(3));
        input.set_mode(GamepadMode::Keyboard);
        assert_eq!(input.gamepad_claim_for(505, 0), Some(2));
    }

    #[test]
    fn slotted_gamepad_packets_are_isolated_per_browser_and_slot() {
        let input = InputController::with_dry_run(GamepadMode::Keyboard, true);
        let geom = test_geometry();
        let a = input.claim_gamepad_slot(11, 0, None, "P1 手柄").unwrap();
        let b = input.claim_gamepad_slot(22, 0, None, "P2 手柄").unwrap();
        assert_eq!((a, b), (1, 2));
        let mut buttons = [0u8; 17];
        buttons[0] = 255;
        buttons[12] = 255;
        // Client 22 tries to drive slot 1 (owned by client 11): must be ignored.
        let spoof = slotted_gamepad_packet(1, true, [0.0, -1.0, 0.0, 0.0], [0.0, 0.9], buttons);
        input.handle_binary_for_client(&spoof, &geom, Some(22));
        assert_eq!(input.metrics().gamepad_packets, 0);
        assert_eq!(input.metrics().keys_injected, 0);
        // Client 22 drives its own P2: counted, but keyboard fallback only maps P1.
        let p2 = slotted_gamepad_packet(2, true, [0.0, -1.0, 0.0, 0.0], [0.0, 0.9], buttons);
        input.handle_binary_for_client(&p2, &geom, Some(22));
        let m = input.metrics();
        assert_eq!(m.gamepad_packets, 1);
        assert_eq!(m.keys_injected, 0);
        let slots = input.gamepad_slots_json();
        assert_eq!(slots[1]["packets"], 1);
        assert_eq!(slots[0]["packets"], 0);
        // Client 11 drives P1: mapped to keys/mouse in one batch.
        let p1 = slotted_gamepad_packet(1, true, [0.0, -1.0, 0.0, 0.0], [0.0, 0.9], buttons);
        input.handle_binary_for_client(&p1, &geom, Some(11));
        let m = input.metrics();
        assert_eq!(m.gamepad_packets, 2);
        assert_eq!(m.keys_injected, 3);
        assert_eq!(m.mouse_injected, 1);
        // Disconnect client 11: its slot is released and keys are released; P2 claim remains.
        input.on_client_disconnect_for(11);
        assert_eq!(input.gamepad_claim_for(11, 0), None);
        assert_eq!(input.gamepad_claim_for(22, 0), Some(2));
        // Client 33 now gets the freed P1 automatically.
        assert_eq!(input.claim_gamepad_slot(33, 0, None, "新 P1").unwrap(), 1);
        // Explicit release frees P2 and drops ownership.
        assert_eq!(input.release_gamepad_claim(22, 0), Some(2));
        assert_eq!(input.claim_gamepad_slot(33, 1, None, "同浏览器第二只手柄").unwrap(), 2);
    }
}