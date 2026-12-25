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
use serde_json::Value;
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
}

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
    pub left: f32,
    pub right: f32,
}

struct InputState {
    pressed_keys: HashSet<String>,
    pressed_buttons: u8,
    mouse_frac: (f32, f32),
    fallback_keys: HashSet<String>,
    fallback_buttons: u8,
}

impl InputState {
    fn new() -> Self {
        Self {
            pressed_keys: HashSet::new(),
            pressed_buttons: 0,
            mouse_frac: (0.0, 0.0),
            fallback_keys: HashSet::new(),
            fallback_buttons: 0,
        }
    }
}

struct GamepadRuntime {
    backend: GamepadBackend,
    reason: String,
    vigem: Option<vigem_client::Xbox360Wired<vigem_client::Client>>,
    vigem_attached: bool,
    last_packet: Option<Instant>,
    has_state: bool,
    last_error: Option<String>,
}

fn build_gamepad_runtime(mode: GamepadMode) -> GamepadRuntime {
    let mut vigem_target = None;
    let (backend, reason) = match mode {
        GamepadMode::Off => (GamepadBackend::Off, "已在启动器设置中关闭手柄输入".to_string()),
        GamepadMode::Keyboard => (GamepadBackend::Keyboard, "已选择键鼠映射模式".to_string()),
        GamepadMode::Auto | GamepadMode::Vigem => match vigem_client::Client::connect() {
            Ok(client) => {
                vigem_target = Some(vigem_client::Xbox360Wired::new(
                    client,
                    vigem_client::TargetId::XBOX360_WIRED,
                ));
                (
                    GamepadBackend::Vigem,
                    "ViGEmBus 已就绪：首次收到手柄输入时会插入虚拟 Xbox 360 手柄".to_string(),
                )
            }
            Err(_) => {
                let why = if mode == GamepadMode::Vigem {
                    "未检测到 ViGEmBus 驱动，已回退为键鼠映射（安装 ViGEmBus 后重启启动器，或在设置中重新保存）"
                } else {
                    "未检测到 ViGEmBus 驱动，使用键鼠映射（安装 ViGEmBus 后重启启动器即可启用原生 Xbox 360 手柄）"
                };
                (GamepadBackend::Keyboard, why.to_string())
            }
        },
    };
    GamepadRuntime {
        backend,
        reason,
        vigem: vigem_target,
        vigem_attached: false,
        last_packet: None,
        has_state: false,
        last_error: None,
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
///                        `axes i16le × 4`, `triggers u16le × 2`, `buttons u8 × 17`
/// * `0x07 focus`:        no payload
/// * `0x08 release_all`:  no payload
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
                if flags & 1 == 0 {
                    events.push(InputEvent::Gamepad {
                        connected: false,
                        axes: [0.0; 4],
                        buttons: [0.0; 17],
                        triggers: [0.0; 2],
                    });
                    continue;
                }
                let mut axes = [0.0f32; 4];
                for slot in axes.iter_mut() {
                    let b = take(&mut i, 2)?;
                    *slot = (i16::from_le_bytes([b[0], b[1]]) as f32 / 32767.0).clamp(-1.0, 1.0);
                }
                let mut triggers = [0.0f32; 2];
                for slot in triggers.iter_mut() {
                    let b = take(&mut i, 2)?;
                    *slot = u16::from_le_bytes([b[0], b[1]]) as f32 / 65535.0;
                }
                let mut buttons = [0.0f32; 17];
                let b = take(&mut i, 17)?;
                for (slot, raw) in buttons.iter_mut().zip(b.iter()) {
                    *slot = *raw as f32 / 255.0;
                }
                events.push(InputEvent::Gamepad {
                    connected: true,
                    axes,
                    buttons,
                    triggers,
                });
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
    rumble_tx: tokio::sync::broadcast::Sender<RumbleState>,
    dry_run: bool,
    started: Instant,
    last_focus_ms: AtomicU64,
    last_focus_hwnd: AtomicIsize,
    keys_injected: AtomicU64,
    mouse_injected: AtomicU64,
    gamepad_packets: AtomicU64,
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
            rumble_tx,
            dry_run,
            started: Instant::now(),
            last_focus_ms: AtomicU64::new(0),
            last_focus_hwnd: AtomicIsize::new(0),
            keys_injected: AtomicU64::new(0),
            mouse_injected: AtomicU64::new(0),
            gamepad_packets: AtomicU64::new(0),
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
    pub fn set_mode(&self, mode: GamepadMode) {
        // Release anything currently held and unplug a virtual Xbox controller first.
        self.release_gamepad(true);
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
        let Some(event) = parse_json_input(value) else {
            return;
        };
        self.input_packets.fetch_add(1, Ordering::Relaxed);
        self.input_events.fetch_add(1, Ordering::Relaxed);
        self.handle_events(&[event], geometry);
    }

    /// Handle one binary `LUI1` packet. A single packet is decoded and injected as one
    /// batch, so e.g. `key down + key up` only performs one `SendInput` call.
    pub fn handle_binary(&self, bytes: &[u8], geometry: &TargetGeometry) {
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
        self.handle_events(&events, geometry);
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
                    connected,
                    axes,
                    buttons,
                    triggers,
                } => {
                    self.flush_inputs(&mut pending);
                    self.apply_gamepad(*connected, axes, buttons, triggers, geometry);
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
        connected: bool,
        axes: &[f32; 4],
        buttons: &[f32; 17],
        triggers: &[f32; 2],
        geometry: &TargetGeometry,
    ) {
        let backend = self.gamepad.lock().backend;
        if backend == GamepadBackend::Off {
            return;
        }
        self.gamepad_packets.fetch_add(1, Ordering::Relaxed);
        if !connected {
            self.release_gamepad(false);
            return;
        }

        let now = Instant::now();
        match backend {
            GamepadBackend::Vigem => {
                let mut gp = self.gamepad.lock();
                gp.last_packet = Some(now);
                gp.has_state = true;
                if gp.vigem.is_none() {
                    return;
                }
                let report = build_x360_report(axes, buttons, triggers);
                if !gp.vigem_attached {
                    let mut attached_now = false;
                    if let Some(target) = gp.vigem.as_mut() {
                        match target.plugin() {
                            Ok(()) => {
                                let _ = target.wait_ready();
                                attached_now = true;
                                // Forward rumble packets from the virtual controller to browsers.
                                if let Ok(notif) = target.request_notification() {
                                    let tx = self.rumble_tx.clone();
                                    notif.spawn_thread(move |_, n: vigem_client::XNotification| {
                                        let _ = tx.send(RumbleState {
                                            left: n.large_motor as f32 / 255.0,
                                            right: n.small_motor as f32 / 255.0,
                                        });
                                    });
                                }
                            }
                            Err(e) => {
                                gp.last_error = Some(format!("插入虚拟手柄失败：{:?}", e));
                                return;
                            }
                        }
                    }
                    if attached_now {
                        gp.vigem_attached = true;
                    }
                }
                if let Some(target) = gp.vigem.as_mut() {
                    if let Err(e) = target.update(&report) {
                        // The device may still be enumerating right after plug-in; retry once.
                        std::thread::sleep(Duration::from_millis(15));
                        if let Err(e2) = target.update(&report) {
                            gp.last_error = Some(format!("更新虚拟手柄失败：{:?}", e2));
                        } else {
                            let _ = e;
                        }
                    }
                }
            }
            GamepadBackend::Keyboard => {
                let mut gp = self.gamepad.lock();
                let dt = gp
                    .last_packet
                    .map(|t| now.duration_since(t).as_secs_f32())
                    .unwrap_or(1.0 / 60.0)
                    .clamp(0.004, 0.1);
                gp.last_packet = Some(now);
                gp.has_state = true;
                drop(gp);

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
                let held = |idx: usize| buttons.get(idx).copied().unwrap_or(0.0) > 0.5;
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

                self.focus_target(geometry);

                let mut pending: Vec<INPUT> = Vec::with_capacity(8);
                let mut st = self.state.lock();
                // Key diff
                let to_release: Vec<String> = st
                    .fallback_keys
                    .iter()
                    .filter(|k| !desired.contains(k.as_str()))
                    .cloned()
                    .collect();
                for k in to_release {
                    st.fallback_keys.remove(&k);
                    self.send_key_code(&mut pending, &k, false);
                }
                for k in &desired {
                    if !st.fallback_keys.contains(*k) {
                        st.fallback_keys.insert((*k).to_string());
                        self.send_key_code(&mut pending, k, true);
                    }
                }
                // Mouse button diff
                let changed_down = desired_mouse & !st.fallback_buttons;
                let changed_up = st.fallback_buttons & !desired_mouse;
                for b in 0..3u8 {
                    let bit = 1 << b;
                    if changed_up & bit != 0 {
                        let (flag, xdata) = state_button_flag(b, false);
                        self.push_mouse_raw(&mut pending, 0, 0, xdata, flag);
                        st.fallback_buttons &= !bit;
                    }
                    if changed_down & bit != 0 {
                        let (flag, xdata) = state_button_flag(b, true);
                        self.push_mouse_raw(&mut pending, 0, 0, xdata, flag);
                        st.fallback_buttons |= bit;
                    }
                }
                // Right stick -> relative mouse. Scale by packet delta time.
                if rx != 0.0 || ry != 0.0 {
                    let dx = rx * 1500.0 * dt;
                    let dy = ry * 1100.0 * dt;
                    self.inject_relative_pixels(&mut st, &mut pending, dx as f64, dy as f64);
                }
                drop(st);
                self.flush_inputs(&mut pending);
            }
            GamepadBackend::Off => {}
        }
    }

    /// Release every key and button currently held by any client and neutralize gamepad state.
    pub fn release_all(&self) {
        {
            let mut st = self.state.lock();
            let mut pending: Vec<INPUT> = Vec::new();
            let keys: Vec<String> = st.pressed_keys.drain().collect();
            for k in keys {
                self.send_key_code(&mut pending, &k, false);
            }
            let fb: Vec<String> = st.fallback_keys.drain().collect();
            for k in fb {
                self.send_key_code(&mut pending, &k, false);
            }
            for b in 0..5u8 {
                let bit = 1u8 << b;
                if st.pressed_buttons & bit != 0 {
                    self.inject_mouse_button(&mut st, &mut pending, b, false);
                }
                if st.fallback_buttons & bit != 0 {
                    let (flag, xdata) = state_button_flag(b, false);
                    self.push_mouse_raw(&mut pending, 0, 0, xdata, flag);
                }
            }
            st.pressed_buttons = 0;
            st.fallback_buttons = 0;
            st.mouse_frac = (0.0, 0.0);
            self.flush_inputs(&mut pending);
        }
        let mut gp = self.gamepad.lock();
        let attached = gp.vigem_attached;
        let has_state = gp.has_state;
        if attached && has_state {
            if let Some(target) = gp.vigem.as_mut() {
                let neutral = vigem_client::XGamepad::default();
                let _ = target.update(&neutral);
            }
        }
        gp.has_state = false;
        gp.last_packet = None;
    }

    fn release_gamepad(&self, unplug: bool) {
        // Release fallback keys/buttons.
        {
            let mut st = self.state.lock();
            let mut pending: Vec<INPUT> = Vec::new();
            let fb: Vec<String> = st.fallback_keys.drain().collect();
            for k in fb {
                self.send_key_code(&mut pending, &k, false);
            }
            for b in 0..5u8 {
                if st.fallback_buttons & (1u8 << b) != 0 {
                    let (flag, xdata) = state_button_flag(b, false);
                    self.push_mouse_raw(&mut pending, 0, 0, xdata, flag);
                }
            }
            st.fallback_buttons = 0;
            self.flush_inputs(&mut pending);
        }
        let mut gp = self.gamepad.lock();
        let attached = gp.vigem_attached;
        if attached {
            if let Some(target) = gp.vigem.as_mut() {
                let neutral = vigem_client::XGamepad::default();
                let _ = target.update(&neutral);
            }
        }
        gp.has_state = false;
        if unplug {
            if attached {
                if let Some(target) = gp.vigem.as_mut() {
                    let _ = target.unplug();
                }
            }
            gp.vigem_attached = false;
            gp.last_packet = None;
        }
    }

    /// Called by the housekeeping task to clear stale gamepad state.
    pub fn housekeeping(&self) {
        let should_neutral = {
            let gp = self.gamepad.lock();
            gp.has_state
                && gp
                    .last_packet
                    .map(|t| t.elapsed() > Duration::from_millis(1500))
                    .unwrap_or(true)
        };
        if should_neutral {
            self.release_gamepad(false);
        }
        let should_unplug = {
            let gp = self.gamepad.lock();
            gp.vigem_attached
                && gp
                    .last_packet
                    .map(|t| t.elapsed() > Duration::from_secs(25))
                    .unwrap_or(true)
        };
        if should_unplug {
            let mut gp = self.gamepad.lock();
            if let Some(target) = gp.vigem.as_mut() {
                let _ = target.unplug();
            }
            gp.vigem_attached = false;
        }
    }

    pub fn on_client_disconnect(&self) {
        self.release_all();
        self.release_gamepad(true);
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
                connected,
                axes,
                buttons,
                triggers,
            } => {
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
}