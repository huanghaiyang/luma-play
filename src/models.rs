use serde::{Deserialize, Serialize};

pub const APP_NAME: &str = "LumaPlay";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: u32 = 1;

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct GameEntry {
    pub id: String,
    pub name: String,
    /// Absolute path to an executable, shortcut or script.
    pub path: String,
    #[serde(default)]
    pub args: String,
    /// Empty means: use the directory that contains the game.
    #[serde(default)]
    pub working_dir: String,
    /// File name inside `<data_dir>/covers/`.
    #[serde(default)]
    pub cover: Option<String>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub last_played: Option<i64>,
    #[serde(default)]
    pub play_count: u32,
    #[serde(default = "default_true")]
    pub auto_capture: bool,
    /// Launch through UAC (`runas`) so anti-cheat / elevated games start correctly.
    #[serde(default)]
    pub run_as_admin: bool,
    /// Optional per-game streaming profile applied automatically when the game launches.
    #[serde(default)]
    pub profile: Option<GameProfile>,
}

/// Per-game stream overrides. Missing fields keep the current live configuration.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GameProfile {
    #[serde(default)]
    pub fps: Option<u32>,
    #[serde(default)]
    pub max_width: Option<u32>,
    #[serde(default)]
    pub quality: Option<u8>,
    #[serde(default)]
    pub auto_bitrate: Option<bool>,
}

impl GameProfile {
    pub fn sanitize(mut self) -> Self {
        self.fps = self.fps.map(|v| v.clamp(15, 120));
        self.max_width = self.max_width.map(sanitize_width);
        self.quality = self.quality.map(|v| v.clamp(40, 95));
        self
    }

    pub fn is_empty(&self) -> bool {
        self.fps.is_none() && self.max_width.is_none() && self.quality.is_none() && self.auto_bitrate.is_none()
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GamepadMode {
    /// Prefer ViGEm virtual Xbox controller, fall back to keyboard/mouse mapping.
    #[default]
    Auto,
    /// Force ViGEm (still reports a clear fallback if the driver is missing).
    Vigem,
    /// Always translate the browser gamepad into keyboard and mouse input.
    Keyboard,
    /// Ignore gamepad input from clients.
    Off,
}

impl GamepadMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动（优先原生手柄）",
            Self::Vigem => "Xbox 虚拟手柄（ViGEm）",
            Self::Keyboard => "键鼠映射",
            Self::Off => "关闭",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EncoderPreference {
    /// Try the native hardware SDK matching the capture GPU (NVENC / AMF), fall back to MFT on failure.
    #[default]
    Auto,
    /// Force NVIDIA NVENC via nvEncodeAPI64.dll (D3D11 texture input, zero-copy).
    Nvenc,
    /// Force AMD AMF via amfrt64.dll (D3D11 surface input).
    Amf,
    /// Media Foundation H.264 encoder (compatibility / software path).
    Mft,
}

impl EncoderPreference {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动（优先 NVENC / AMF）",
            Self::Nvenc => "NVIDIA NVENC（原生 SDK）",
            Self::Amf => "AMD AMF（原生 SDK）",
            Self::Mft => "Media Foundation（兼容）",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Nvenc => "nvenc",
            Self::Amf => "amf",
            Self::Mft => "mft",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Some(Self::Auto),
            "nvenc" | "nvidia" => Some(Self::Nvenc),
            "amf" | "amd" => Some(Self::Amf),
            "mft" | "mf" | "software" | "compat" => Some(Self::Mft),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub port: u16,
    pub fps: u32,
    /// 0 = native resolution, otherwise downscale so width <= stream_width.
    pub stream_width: u32,
    pub jpeg_quality: u8,
    pub capture_cursor: bool,
    pub auto_capture_game: bool,
    pub minimize_on_launch: bool,
    /// Suspend the running game process when the last controlling browser disconnects.
    #[serde(default = "default_true")]
    pub pause_on_disconnect: bool,
    pub gamepad_mode: GamepadMode,
    #[serde(default = "default_true")]
    pub auto_bitrate: bool,
    /// H.264 encoder preference: native NVENC/AMF zero-copy path when available, MFT fallback.
    #[serde(default)]
    pub encoder: EncoderPreference,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: 8765,
            fps: 60,
            stream_width: 1920,
            jpeg_quality: 85,
            capture_cursor: true,
            auto_capture_game: true,
            minimize_on_launch: true,
            pause_on_disconnect: true,
            gamepad_mode: GamepadMode::Auto,
            auto_bitrate: true,
            encoder: EncoderPreference::Auto,
        }
    }
}

impl Settings {
    pub fn sanitize(&mut self) {
        if self.port == 0 {
            self.port = 8765;
        }
        self.fps = self.fps.clamp(15, 120);
        self.stream_width = sanitize_width(self.stream_width);
        self.jpeg_quality = self.jpeg_quality.clamp(40, 95);
    }
}

pub fn sanitize_width(width: u32) -> u32 {
    if width == 0 {
        0
    } else {
        width.clamp(640, 3840)
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncoderConfig {
    pub fps: u32,
    pub max_width: u32,
    pub quality: u8,
    /// Host-side adaptive bitrate (ABR). When disabled the configured CBR target is held.
    #[serde(default = "default_true")]
    pub auto_bitrate: bool,
    /// Native hardware encoder selection (NVENC/AMF zero-copy path vs MFT).
    #[serde(default)]
    pub encoder: EncoderPreference,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            fps: 60,
            max_width: 1920,
            quality: 85,
            auto_bitrate: true,
            encoder: EncoderPreference::Auto,
        }
    }
}

impl EncoderConfig {
    pub fn from_settings(s: &Settings) -> Self {
        Self {
            fps: s.fps,
            max_width: s.stream_width,
            quality: s.jpeg_quality,
            auto_bitrate: s.auto_bitrate,
            encoder: s.encoder,
        }
    }

    pub fn sanitize(mut self) -> Self {
        self.fps = self.fps.clamp(15, 120);
        self.max_width = sanitize_width(self.max_width);
        self.quality = self.quality.clamp(40, 95);
        self
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureTarget {
    Monitor { device: String },
    Window { hwnd: i64, pid: u32, title: String },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: i64,
    pub title: String,
    pub pid: u32,
    pub process_name: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct MonitorInfo {
    /// Stable Win32 device name, e.g. `\\.\DISPLAY1`.
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

impl MonitorInfo {
    pub fn label(&self) -> String {
        let name = if self.name.trim().is_empty() {
            "显示器"
        } else {
            self.name.trim()
        };
        format!("{} · {}×{}{}", name, self.width, self.height, if self.primary { "（主显示器）" } else { "" })
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GamepadBackend {
    Vigem,
    Keyboard,
    Off,
}

impl GamepadBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vigem => "vigem",
            Self::Keyboard => "keyboard",
            Self::Off => "off",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Vigem => "Xbox 360 虚拟手柄（ViGEm）",
            Self::Keyboard => "键鼠映射模式",
            Self::Off => "已关闭",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RunningGame {
    pub game_id: String,
    pub name: String,
    pub exe_name: String,
    pub pid: Option<u32>,
    pub started_at: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_settings_default_pause_on_disconnect_to_true() {
        let mut v = serde_json::to_value(Settings::default()).expect("serialize settings");
        v.as_object_mut().unwrap().remove("pause_on_disconnect");
        let parsed: Settings = serde_json::from_value(v).expect("deserialize old settings");
        assert!(parsed.pause_on_disconnect);
    }

    #[test]
    fn pause_on_disconnect_round_trips_false() {
        let mut s = Settings::default();
        s.pause_on_disconnect = false;
        let json = serde_json::to_string(&s).expect("serialize settings");
        let parsed: Settings = serde_json::from_str(&json).expect("deserialize settings");
        assert!(!parsed.pause_on_disconnect);
    }

    #[test]
    fn legacy_settings_default_encoder_to_auto() {
        let mut v = serde_json::to_value(Settings::default()).expect("serialize settings");
        v.as_object_mut().unwrap().remove("encoder");
        let parsed: Settings = serde_json::from_value(v).expect("deserialize old settings");
        assert_eq!(parsed.encoder, EncoderPreference::Auto);
    }

    #[test]
    fn encoder_preference_round_trips_and_parses() {
        let mut cfg = EncoderConfig::default();
        for pref in [EncoderPreference::Auto, EncoderPreference::Nvenc, EncoderPreference::Amf, EncoderPreference::Mft] {
            cfg.encoder = pref;
            let json = serde_json::to_value(cfg).expect("serialize config");
            assert_eq!(json["encoder"], serde_json::json!(pref.as_str()));
            let parsed: EncoderConfig = serde_json::from_value(json).expect("deserialize config");
            assert_eq!(parsed.encoder, pref);
            assert_eq!(EncoderPreference::from_str(pref.as_str()), Some(pref));
        }
        assert_eq!(EncoderPreference::from_str(" SOFTWARE "), Some(EncoderPreference::Mft));
        assert_eq!(EncoderPreference::from_str("vulkan"), None);
    }
}