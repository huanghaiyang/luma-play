//! Keyboard, mouse and gamepad injection on the Windows host.
//!
//! * Keyboard / mouse use `SendInput`. Keys are injected as PS/2 scan codes, which works
//!   with RawInput / DirectInput games as well as normal desktop apps.
//! * Gamepads from the browser arrive as standard Gamepad API state. If ViGEmBus is
//!   installed we expose a real virtual Xbox 360 controller; otherwise the state is
//!   translated into keyboard + mouse input so games remain playable without any driver.

use std::collections::HashSet;
use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::Value;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEINPUT, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};

use crate::keymap;
use crate::models::{GamepadBackend, GamepadMode};
use crate::winutil::{self, TargetGeometry};

#[derive(Clone, Debug)]
pub struct InputMetrics {
    pub keys_injected: u64,
    pub mouse_injected: u64,
    pub gamepad_packets: u64,
    pub backend: GamepadBackend,
    pub backend_reason: String,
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

pub struct InputController {
    state: Mutex<InputState>,
    gamepad: Mutex<GamepadRuntime>,
    dry_run: bool,
    keys_injected: AtomicU64,
    mouse_injected: AtomicU64,
    gamepad_packets: AtomicU64,
}

impl InputController {
    pub fn new(mode: GamepadMode) -> Self {
        let dry_run = std::env::var("LUMAPLAY_DRY_RUN_INPUT").map(|v| v == "1").unwrap_or(false);
        Self {
            state: Mutex::new(InputState::new()),
            gamepad: Mutex::new(build_gamepad_runtime(mode)),
            dry_run,
            keys_injected: AtomicU64::new(0),
            mouse_injected: AtomicU64::new(0),
            gamepad_packets: AtomicU64::new(0),
        }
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
            backend: gp.backend,
            backend_reason: gp.reason.clone(),
        }
    }

    // ------------------------------------------------------------------
    // Raw SendInput wrappers
    // ------------------------------------------------------------------

    fn inject_key_scan(&self, scan: u16, extended: bool, up: bool) {
        self.keys_injected.fetch_add(1, Ordering::Relaxed);
        if self.dry_run {
            return;
        }
        let mut flags = KEYEVENTF_SCANCODE.0;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY.0;
        }
        if up {
            flags |= KEYEVENTF_KEYUP.0;
        }
        let input = INPUT {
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
        };
        unsafe {
            SendInput(&[input], size_of::<INPUT>() as i32);
        }
    }

    fn send_key_code(&self, code: &str, down: bool) {
        if let Some((scan, ext)) = keymap::lookup(code) {
            self.inject_key_scan(scan, ext, !down);
        }
    }

    fn inject_mouse_raw(&self, dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) {
        self.mouse_injected.fetch_add(1, Ordering::Relaxed);
        if self.dry_run {
            return;
        }
        let input = INPUT {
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
        };
        unsafe {
            SendInput(&[input], size_of::<INPUT>() as i32);
        }
    }

    fn inject_relative_pixels(&self, state: &mut InputState, dx: f64, dy: f64) {
        let fx = state.mouse_frac.0 + dx as f32;
        let fy = state.mouse_frac.1 + dy as f32;
        let ix = fx.trunc() as i32;
        let iy = fy.trunc() as i32;
        state.mouse_frac = (fx - ix as f32, fy - iy as f32);
        let ix = ix.clamp(-4000, 4000);
        let iy = iy.clamp(-4000, 4000);
        if ix != 0 || iy != 0 {
            self.inject_mouse_raw(ix, iy, 0, MOUSEEVENTF_MOVE);
        }
    }

    fn inject_mouse_button(&self, state: &mut InputState, button: u8, down: bool) {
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
        self.inject_mouse_raw(0, 0, xdata, flag);
    }

    fn inject_mouse_absolute(&self, nx: f32, ny: f32, geometry: &TargetGeometry) {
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
        self.inject_mouse_raw(ax, ay, 0, flags);
    }

    fn focus_target(geometry: &TargetGeometry) {
        if let Some(hwnd) = geometry.hwnd {
            if !winutil::is_foreground(hwnd) {
                winutil::ensure_foreground(hwnd);
            }
        }
    }

    // ------------------------------------------------------------------
    // Client message handling
    // ------------------------------------------------------------------

    /// Handle one `{"type":"input", ...}` message from the browser client.
    pub fn handle_message(&self, value: &Value, geometry: &TargetGeometry) {
        let kind = value.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "key" => {
                let action = value.get("action").and_then(Value::as_str).unwrap_or("");
                let code = value.get("code").and_then(Value::as_str).unwrap_or("");
                if code.is_empty() || keymap::lookup(code).is_none() {
                    return;
                }
                let down = match action {
                    "down" => true,
                    "up" => false,
                    _ => return,
                };
                let mut st = self.state.lock();
                if down {
                    if !st.pressed_keys.insert(code.to_string()) {
                        return;
                    }
                    drop(st);
                    Self::focus_target(geometry);
                    st = self.state.lock();
                    // It could have been released while we re-acquired the lock.
                    if st.pressed_keys.contains(code) {
                        self.send_key_code(code, true);
                    }
                } else {
                    if st.pressed_keys.remove(code) {
                        self.send_key_code(code, false);
                    }
                }
            }
            "mouse_move" => {
                let (Some(x), Some(y)) = (
                    value.get("x").and_then(Value::as_f64),
                    value.get("y").and_then(Value::as_f64),
                ) else {
                    return;
                };
                if !x.is_finite() || !y.is_finite() {
                    return;
                }
                self.inject_mouse_absolute(x as f32, y as f32, geometry);
            }
            "mouse_rel" => {
                let dx = value.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
                let dy = value.get("dy").and_then(Value::as_f64).unwrap_or(0.0);
                if !dx.is_finite() || !dy.is_finite() {
                    return;
                }
                let mut st = self.state.lock();
                self.inject_relative_pixels(&mut st, dx.clamp(-3000.0, 3000.0), dy.clamp(-3000.0, 3000.0));
            }
            "mouse_button" => {
                let button = value.get("button").and_then(Value::as_u64).unwrap_or(99) as u8;
                let down = value.get("action").and_then(Value::as_str) == Some("down");
                if button > 4 {
                    return;
                }
                if down {
                    Self::focus_target(geometry);
                }
                let mut st = self.state.lock();
                self.inject_mouse_button(&mut st, button, down);
            }
            "wheel" => {
                let dx = value.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
                let dy = value.get("dy").and_then(Value::as_f64).unwrap_or(0.0);
                if !dx.is_finite() || !dy.is_finite() {
                    return;
                }
                // DOM delta: positive dy = scroll down. Windows wheel: positive = scroll up.
                let vertical = (-dy).round().clamp(-2400.0, 2400.0) as i32;
                let horizontal = dx.round().clamp(-2400.0, 2400.0) as i32;
                if vertical != 0 {
                    self.inject_mouse_raw(0, 0, vertical as u32, MOUSEEVENTF_WHEEL);
                }
                if horizontal != 0 {
                    self.inject_mouse_raw(0, 0, horizontal as u32, MOUSEEVENTF_HWHEEL);
                }
            }
            "focus" => {
                Self::focus_target(geometry);
            }
            "release_all" => {
                self.release_all();
            }
            "gamepad" => {
                self.handle_gamepad(value, geometry);
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------------
    // Gamepad
    // ------------------------------------------------------------------

    fn handle_gamepad(&self, value: &Value, geometry: &TargetGeometry) {
        let backend = self.gamepad.lock().backend;
        if backend == GamepadBackend::Off {
            return;
        }
        let connected = value.get("connected").and_then(Value::as_bool).unwrap_or(true);
        self.gamepad_packets.fetch_add(1, Ordering::Relaxed);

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
                let report = build_x360_report(&axes, &buttons, &triggers);
                if !gp.vigem_attached {
                    if let Some(target) = gp.vigem.as_mut() {
                        match target.plugin() {
                            Ok(()) => {
                                let _ = target.wait_ready();
                                gp.vigem_attached = true;
                            }
                            Err(e) => {
                                gp.last_error = Some(format!("插入虚拟手柄失败：{:?}", e));
                                return;
                            }
                        }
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

                if let Some(hwnd) = geometry.hwnd {
                    if !winutil::is_foreground(hwnd) {
                        winutil::ensure_foreground(hwnd);
                    }
                }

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
                    self.send_key_code(&k, false);
                }
                for k in &desired {
                    if !st.fallback_keys.contains(*k) {
                        st.fallback_keys.insert((*k).to_string());
                        self.send_key_code(k, true);
                    }
                }
                // Mouse button diff
                let changed_down = desired_mouse & !st.fallback_buttons;
                let changed_up = st.fallback_buttons & !desired_mouse;
                for b in 0..3u8 {
                    let bit = 1 << b;
                    if changed_up & bit != 0 {
                        self.inject_mouse_button_direct(state_button_flag(b, false));
                        st.fallback_buttons &= !bit;
                    }
                    if changed_down & bit != 0 {
                        self.inject_mouse_button_direct(state_button_flag(b, true));
                        st.fallback_buttons |= bit;
                    }
                }
                // Right stick -> relative mouse. Scale by packet delta time.
                if rx != 0.0 || ry != 0.0 {
                    let dx = rx * 1500.0 * dt;
                    let dy = ry * 1100.0 * dt;
                    self.inject_relative_pixels(&mut st, dx as f64, dy as f64);
                }
            }
            GamepadBackend::Off => {}
        }
    }

    /// Sends a fallback mouse button without touching `pressed_buttons` (which tracks browser input).
    fn inject_mouse_button_direct(&self, (flag, xdata): (MOUSE_EVENT_FLAGS, u32)) {
        self.inject_mouse_raw(0, 0, xdata, flag);
    }

    /// Release every key and button currently held by any client and neutralize gamepad state.
    pub fn release_all(&self) {
        {
            let mut st = self.state.lock();
            let keys: Vec<String> = st.pressed_keys.drain().collect();
            for k in keys {
                self.send_key_code(&k, false);
            }
            let fb: Vec<String> = st.fallback_keys.drain().collect();
            for k in fb {
                self.send_key_code(&k, false);
            }
            for b in 0..5u8 {
                let bit = 1u8 << b;
                if st.pressed_buttons & bit != 0 {
                    self.inject_mouse_button(&mut st, b, false);
                }
                if st.fallback_buttons & bit != 0 {
                    self.send_mouse_button_raw(b, false);
                }
            }
            st.pressed_buttons = 0;
            st.fallback_buttons = 0;
            st.mouse_frac = (0.0, 0.0);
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

    fn send_mouse_button_raw(&self, button: u8, down: bool) {
        let (flag, xdata) = state_button_flag(button, down);
        self.inject_mouse_raw(0, 0, xdata, flag);
    }

    fn release_gamepad(&self, unplug: bool) {
        // Release fallback keys/buttons.
        {
            let mut st = self.state.lock();
            let fb: Vec<String> = st.fallback_keys.drain().collect();
            for k in fb {
                self.send_key_code(&k, false);
            }
            for b in 0..5u8 {
                if st.fallback_buttons & (1u8 << b) != 0 {
                    self.send_mouse_button_raw(b, false);
                }
            }
            st.fallback_buttons = 0;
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
}