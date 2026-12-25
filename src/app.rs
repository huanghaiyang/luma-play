//! Shared application state and game-launch orchestration.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{broadcast, watch};

use crate::capture::CaptureManager;
use crate::input::InputController;
use crate::library;
use crate::recorder::Recorder;
use crate::models::{
    CaptureTarget, EncoderConfig, GamepadBackend, GamepadMode, GameEntry, RunningGame, Settings,
};
use crate::protocol;
use crate::winutil;

#[derive(Clone, Debug)]
pub struct ServerInfo {
    pub port: u16,
    pub lan_ips: Vec<String>,
    pub hostname: String,
}

impl ServerInfo {
    pub fn primary_ip(&self) -> String {
        self.lan_ips.first().cloned().unwrap_or_else(|| "127.0.0.1".to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthError {
    Invalid,
    RateLimited,
}

/// Live telemetry reported by a browser through `feedback` messages.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ClientMetrics {
    #[serde(default)]
    pub rtt_ms: Option<f64>,
    #[serde(default)]
    pub fps: Option<f64>,
    #[serde(default)]
    pub target_fps: Option<f64>,
    #[serde(default)]
    pub bitrate_mbps: Option<f64>,
    #[serde(default)]
    pub queue: Option<u64>,
    #[serde(default)]
    pub age_ms: Option<f64>,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub auto_bitrate: Option<bool>,
    #[serde(default)]
    pub resync: Option<bool>,
    #[serde(default)]
    pub updated_at_ms: u64,
}

/// What the browser itself observed when its previous socket closed. Reported on the next
/// successful connection (so it still arrives even if the network was down at close time).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ClientReport {
    #[serde(default)]
    pub code: Option<u16>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub was_clean: bool,
    #[serde(default)]
    pub at_ms: u64,
    #[serde(default)]
    pub last_rx_age_ms: Option<u64>,
    #[serde(default)]
    pub hidden: Option<bool>,
    #[serde(default)]
    pub online: Option<bool>,
    #[serde(default)]
    pub visibility: Option<String>,
    #[serde(default)]
    pub rtt_ms: Option<f64>,
    #[serde(default)]
    pub fps: Option<f64>,
    #[serde(default)]
    pub bitrate_mbps: Option<f64>,
    #[serde(default)]
    pub input_transport: Option<String>,
    #[serde(default)]
    pub downlink_mbps: Option<f64>,
    #[serde(default)]
    pub effective_type: Option<String>,
}

/// One finished browser connection, persisted to `data/connection_history.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConnectionRecord {
    pub id: u64,
    #[serde(default)]
    pub tab_id: String,
    pub ip: String,
    pub user_agent: String,
    #[serde(default)]
    pub spectate: bool,
    #[serde(default)]
    pub reconnect_count: u32,
    pub connected_at_ms: u64,
    pub disconnected_at_ms: u64,
    pub duration_ms: u64,
    /// Stable cause code, e.g. `client_close`, `kicked`, `kick_all`, `read_error`,
    /// `connection_lost`, `write_error`, `write_timeout`, `idle_timeout`, `handshake_error`.
    pub end_reason: String,
    #[serde(default)]
    pub end_detail: String,
    #[serde(default)]
    pub ws_close_code: Option<u16>,
    #[serde(default)]
    pub frames_sent: u64,
    #[serde(default)]
    pub bytes_sent: u64,
    #[serde(default)]
    pub input_packets: u64,
    #[serde(default)]
    pub input_connects: u32,
    #[serde(default)]
    pub input_drops: u32,
    #[serde(default)]
    pub input_last_drop: String,
    #[serde(default)]
    pub metrics: ClientMetrics,
    #[serde(default)]
    pub client_report: Option<ClientReport>,
}

#[derive(Clone, Debug)]
pub struct ClientInfo {
    pub id: u64,
    pub tab_id: String,
    pub ip: String,
    pub user_agent: String,
    pub connected_at_ms: u64,
    pub spectate: bool,
    pub reconnect_count: u32,
    pub last_activity_ms: u64,
    pub input_connected: bool,
    pub input_connected_at_ms: u64,
    pub input_socket_gen: u64,
    pub input_connects: u32,
    pub input_drops: u32,
    pub input_last_drop: String,
    pub frames_sent: u64,
    pub bytes_sent: u64,
    pub input_packets: u64,
    pub keyframe_requests: u64,
    pub metrics: ClientMetrics,
    pub last_client_report: Option<ClientReport>,
}

/// Live pause state of the running game (see `AppState::pause_running_game`).
#[derive(Clone, Debug, Default)]
pub struct GamePauseState {
    pub paused: bool,
    /// `client_disconnect` (automatic, lifted on reconnect) or `manual`.
    pub reason: String,
    pub since_ms: u64,
    pub game_id: String,
    /// Timestamp identity of the paused game, used to ignore stale exit notifications.
    game_started_at: i64,
    /// Process ids whose suspend count was incremented and must be resumed.
    pub pids: Vec<u32>,
    pub error: String,
}

const MAX_CONNECTION_HISTORY: usize = 200;
const RECONNECT_WINDOW_MS: u64 = 10 * 60 * 1000;

pub struct AppState {
    pub data_dir: PathBuf,
    pub settings: RwLock<Settings>,
    pub games: RwLock<Vec<GameEntry>>,
    pub pairing_code: RwLock<String>,
    pub server: RwLock<ServerInfo>,
    pub capture: Arc<CaptureManager>,
    pub audio: Arc<crate::audio::AudioStream>,
    pub input: Arc<InputController>,
    pub recorder: Arc<Recorder>,
    pub clients: AtomicUsize,
    pub client_list: Mutex<HashMap<u64, ClientInfo>>,
    next_client_id: AtomicU64,
    next_input_gen: AtomicU64,
    latest_input_gen: AtomicU64,
    /// Finished connection records, oldest first (capped at MAX_CONNECTION_HISTORY).
    pub connection_history: Mutex<VecDeque<ConnectionRecord>>,
    /// Client reports that arrived before the server noticed the old socket had died.
    pending_reports: Mutex<HashMap<u64, ClientReport>>,
    /// Broadcasts a single client id to disconnect; handle_socket watches this alongside `kick_tx`.
    pub kick_one_tx: broadcast::Sender<u64>,
    pub events: broadcast::Sender<String>,
    pub kick_tx: watch::Sender<u64>,
    pub running: RwLock<Option<RunningGame>>,
    pub pause: Mutex<GamePauseState>,
    /// `(running.started_at, pid)` of the game's top-level window; preferred suspend target.
    game_window_pid: Mutex<Option<(i64, u32)>>,
    /// One-shot `(message, is_error)` surfaced by the native GUI as a toast.
    pause_notice: Mutex<Option<(String, bool)>>,
    auth_failures: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    /// Port requested on the command line (overrides settings for this run).
    pub cli_port_override: Option<u16>,
}

pub fn new_pairing_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let id = uuid::Uuid::new_v4();
    let bytes = id.as_bytes();
    let mut code = String::with_capacity(6);
    for &b in bytes.iter().take(6) {
        code.push(ALPHABET[(b as usize) & 31] as char);
    }
    code
}

impl AppState {
    pub fn new(data_dir: PathBuf, cli_port_override: Option<u16>) -> Arc<Self> {
        let _ = std::fs::create_dir_all(data_dir.join("covers"));
        let history_path = data_dir.join("connection_history.json");
        let mut history: VecDeque<ConnectionRecord> = std::fs::read(&history_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<ConnectionRecord>>(&b).ok())
            .map(|v| v.into_iter().collect())
            .unwrap_or_default();
        while history.len() > MAX_CONNECTION_HISTORY {
            history.pop_front();
        }
        let mut settings = library::load_settings(&data_dir);
        settings.sanitize();
        let games = library::load_games(&data_dir);
        let (events, _) = broadcast::channel::<String>(256);
        let (kick_tx, _) = watch::channel(0u64);
        let (kick_one_tx, _) = broadcast::channel::<u64>(32);

        let default_target = winutil::primary_monitor_info()
            .map(|m| CaptureTarget::Monitor { device: m.id })
            .or_else(|| winutil::list_monitors().into_iter().next().map(|m| CaptureTarget::Monitor { device: m.id }));
        let capture_enabled = default_target.is_some();
        let capture = Arc::new(CaptureManager::new(
            events.clone(),
            EncoderConfig::from_settings(&settings),
            settings.capture_cursor,
            default_target,
            capture_enabled,
        ));
        let input = Arc::new(InputController::new(settings.gamepad_mode));
        let audio = crate::audio::AudioStream::start();
        let recorder = Recorder::start(
            data_dir.join("recordings"),
            events.clone(),
            capture.subscribe_stream(),
        );

        Arc::new(Self {
            data_dir,
            settings: RwLock::new(settings),
            games: RwLock::new(games),
            pairing_code: RwLock::new(new_pairing_code()),
            server: RwLock::new(ServerInfo {
                port: 0,
                lan_ips: winutil::lan_ips(),
                hostname: winutil::hostname(),
            }),
            capture,
            audio,
            input,
            recorder,
            clients: AtomicUsize::new(0),
            client_list: Mutex::new(HashMap::new()),
            next_client_id: AtomicU64::new(1),
            next_input_gen: AtomicU64::new(1),
            latest_input_gen: AtomicU64::new(0),
            connection_history: Mutex::new(history),
            pending_reports: Mutex::new(HashMap::new()),
            kick_one_tx,
            events,
            kick_tx,
            running: RwLock::new(None),
            pause: Mutex::new(GamePauseState::default()),
            game_window_pid: Mutex::new(None),
            pause_notice: Mutex::new(None),
            auth_failures: Mutex::new(HashMap::new()),
            cli_port_override,
        })
    }

    // ------------------------------------------------------------------
    // Pairing / auth
    // ------------------------------------------------------------------

    pub fn refresh_pairing_code(&self) -> String {
        let code = new_pairing_code();
        *self.pairing_code.write() = code.clone();
        code
    }

    pub fn verify_key(&self, key: &str, ip: IpAddr) -> Result<(), AuthError> {
        let now = Instant::now();
        let normalized = key.trim().to_ascii_uppercase();
        let expected = self.pairing_code.read().clone();
        {
            let mut map = self.auth_failures.lock();
            map.retain(|_, (_, t)| now.duration_since(*t) < Duration::from_secs(60));
            // The current pairing code is always accepted (and clears the IP's failure
            // streak). A stale browser tab retrying an old code from the same NAT must not
            // rate-limit the legitimate device that has the correct code.
            if normalized == expected {
                map.remove(&ip);
                return Ok(());
            }
            if let Some((count, _)) = map.get(&ip) {
                if *count >= 12 {
                    return Err(AuthError::RateLimited);
                }
            }
            let entry = map.entry(ip).or_insert((0, now));
            entry.0 += 1;
            entry.1 = now;
        }
        Err(AuthError::Invalid)
    }

    pub fn urls(&self) -> Vec<String> {
        let code = self.pairing_code.read().clone();
        let info = self.server.read().clone();
        if info.port == 0 {
            return Vec::new();
        }
        let mut urls = Vec::new();
        for ip in &info.lan_ips {
            urls.push(format!("http://{}:{}/?key={}", ip, info.port, code));
        }
        urls.push(format!("http://127.0.0.1:{}/?key={}", info.port, code));
        urls
    }

    pub fn primary_url(&self) -> String {
        self.urls().into_iter().next().unwrap_or_default()
    }

    // ------------------------------------------------------------------
    // Library
    // ------------------------------------------------------------------

    pub fn add_game(&self, path: &str, name: Option<&str>) -> Result<(GameEntry, bool), String> {
        let mut games = self.games.write();
        library::add_game(&self.data_dir, &mut games, path, name)
    }

    pub fn update_game(&self, id: &str, patch: &Value) -> Result<GameEntry, String> {
        let mut games = self.games.write();
        let game = games.iter_mut().find(|g| g.id == id).ok_or_else(|| "游戏不存在".to_string())?;
        library::apply_game_patch(game, patch);
        let updated = game.clone();
        library::save_games(&self.data_dir, &games)?;
        Ok(updated)
    }

    pub fn set_cover(&self, id: &str, image_path: &Path) -> Result<GameEntry, String> {
        let mut games = self.games.write();
        let idx = games.iter().position(|g| g.id == id).ok_or_else(|| "游戏不存在".to_string())?;
        let filename = library::import_cover(&self.data_dir, id, image_path)?;
        let old_cover = games[idx].cover.clone();
        games[idx].cover = Some(filename.clone());
        library::save_games(&self.data_dir, &games)?;
        if let Some(old) = old_cover {
            if old != filename && old.starts_with("cover_") {
                let _ = std::fs::remove_file(library::cover_path(&self.data_dir, &old));
            }
        }
        // If the previous cover was an extracted icon, remove it only when it is no longer referenced.
        let _ = std::fs::remove_file(library::cover_path(&self.data_dir, &format!("icon_{}.png", id)));
        Ok(games[idx].clone())
    }

    /// Import an uploaded image (raw PNG / JPEG / WebP bytes) as the game's cover.
    pub fn set_cover_bytes(&self, id: &str, bytes: &[u8]) -> Result<GameEntry, String> {
        let mut games = self.games.write();
        let idx = games.iter().position(|g| g.id == id).ok_or_else(|| "游戏不存在".to_string())?;
        let filename = library::import_cover_bytes(&self.data_dir, id, bytes)?;
        let old_cover = games[idx].cover.clone();
        games[idx].cover = Some(filename.clone());
        let updated = games[idx].clone();
        library::save_games(&self.data_dir, &games)?;
        if let Some(old) = old_cover {
            if old != filename && old.starts_with("cover_") {
                let _ = std::fs::remove_file(library::cover_path(&self.data_dir, &old));
            }
        }
        let _ = std::fs::remove_file(library::cover_path(&self.data_dir, &format!("icon_{}.png", id)));
        Ok(updated)
    }

    /// Removes the custom cover (or extracted icon) and falls back to the generated gradient card.
    pub fn clear_cover(&self, id: &str) -> Result<GameEntry, String> {
        let mut games = self.games.write();
        let idx = games.iter().position(|g| g.id == id).ok_or_else(|| "游戏不存在".to_string())?;
        let old_cover = games[idx].cover.take();
        if let Some(old) = old_cover {
            if old.starts_with("cover_") || old.starts_with("icon_") {
                let _ = std::fs::remove_file(library::cover_path(&self.data_dir, &old));
            }
        }
        let _ = std::fs::remove_file(library::cover_path(&self.data_dir, &format!("icon_{}.png", id)));
        library::save_games(&self.data_dir, &games)?;
        Ok(games[idx].clone())
    }

    pub fn remove_game(&self, id: &str) -> Result<(), String> {
        let mut games = self.games.write();
        let idx = games.iter().position(|g| g.id == id).ok_or_else(|| "游戏不存在".to_string())?;
        let removed = games.remove(idx);
        library::remove_cover_files(&self.data_dir, &removed);
        library::save_games(&self.data_dir, &games)?;
        Ok(())
    }

    pub fn default_monitor_target(&self) -> Option<CaptureTarget> {
        winutil::primary_monitor_info()
            .map(|m| CaptureTarget::Monitor { device: m.id })
            .or_else(|| winutil::list_monitors().into_iter().next().map(|m| CaptureTarget::Monitor { device: m.id }))
    }

    // ------------------------------------------------------------------
    // Settings & stream config
    // ------------------------------------------------------------------

    pub fn apply_settings(&self, mut new_settings: Settings) -> Result<(), String> {
        new_settings.sanitize();
        let old_cursor;
        let old_mode;
        {
            let mut s = self.settings.write();
            old_cursor = s.capture_cursor;
            old_mode = s.gamepad_mode;
            *s = new_settings.clone();
        }
        library::save_settings(&self.data_dir, &new_settings)?;
        let cfg = self.capture.set_config(EncoderConfig::from_settings(&new_settings));
        if old_cursor != new_settings.capture_cursor {
            let _ = self.capture.set_cursor(new_settings.capture_cursor);
        }
        // Re-detect the gamepad backend when the mode changes, and also re-probe ViGEmBus
        // when saving Auto/Vigem settings so installing the driver takes effect immediately.
        let want_redetect = new_settings.gamepad_mode != old_mode
            || (matches!(new_settings.gamepad_mode, GamepadMode::Auto | GamepadMode::Vigem)
                && self.input.backend() != GamepadBackend::Vigem);
        if want_redetect {
            self.input.set_mode(new_settings.gamepad_mode);
        }
        // Turning the option off should immediately unfreeze a game paused by a disconnect.
        if !new_settings.pause_on_disconnect {
            let should_resume = {
                let p = self.pause.lock();
                p.paused && p.reason == "client_disconnect"
            };
            if should_resume {
                let _ = self.resume_running_game();
            }
        }
        self.broadcast_config(&cfg);
        self.broadcast_status();
        Ok(())
    }

    /// Stream settings coming from a browser client: apply to the live capture, do not persist.
    pub fn set_live_config(&self, cfg: EncoderConfig) -> EncoderConfig {
        let cfg = self.capture.set_config(cfg);
        self.broadcast_config(&cfg);
        cfg
    }

    pub fn broadcast_config(&self, cfg: &EncoderConfig) {
        let msg = protocol::config_message(cfg).to_string();
        let _ = self.events.send(msg);
    }

    pub fn broadcast_status(&self) {
        let msg = protocol::status_json(self).to_string();
        let _ = self.events.send(msg);
    }

    pub fn kick_all_clients(&self) {
        self.input.on_client_disconnect();
        let current = *self.kick_tx.borrow();
        let _ = self.kick_tx.send(current.wrapping_add(1));
    }

    pub fn register_client(&self, ip: String, user_agent: String, spectate: bool, tab_id: String) -> u64 {
        let id = self.next_client_id.fetch_add(1, Ordering::Relaxed);
        let now = library::now_ms() as u64;
        // Count how many times this browser tab reconnected within the recent window.
        let reconnect_count = {
            let hist = self.connection_history.lock();
            hist.iter()
                .filter(|r| {
                    now.saturating_sub(r.disconnected_at_ms) <= RECONNECT_WINDOW_MS
                        && if !tab_id.is_empty() {
                            r.tab_id == tab_id
                        } else {
                            r.ip == ip && r.user_agent == user_agent
                        }
                })
                .count() as u32
        };
        self.client_list.lock().insert(
            id,
            ClientInfo {
                id,
                tab_id: tab_id.clone(),
                ip: ip.clone(),
                user_agent,
                connected_at_ms: now,
                spectate,
                reconnect_count,
                last_activity_ms: now,
                input_connected: false,
                input_connected_at_ms: 0,
                input_socket_gen: 0,
                input_connects: 0,
                input_drops: 0,
                input_last_drop: String::new(),
                frames_sent: 0,
                bytes_sent: 0,
                input_packets: 0,
                keyframe_requests: 0,
                metrics: ClientMetrics::default(),
                last_client_report: None,
            },
        );
        tracing::info!(
            "client #{id} connected from {ip} spectate={spectate} tab={} reconnects_10m={reconnect_count}",
            if tab_id.is_empty() { "-" } else { tab_id.as_str() }
        );
        if !spectate {
            // A reconnecting controller lifts an automatic pause-on-disconnect freeze.
            self.on_controller_connected();
        }
        id
    }

    /// Marks any inbound traffic / protocol pong from the browser as liveness.
    pub fn mark_client_activity(&self, id: u64) {
        if let Some(info) = self.client_list.lock().get_mut(&id) {
            info.last_activity_ms = library::now_ms() as u64;
        }
    }

    pub fn record_client_output(&self, id: u64, frame: bool, bytes: u64) {
        if let Some(info) = self.client_list.lock().get_mut(&id) {
            info.bytes_sent += bytes;
            if frame {
                info.frames_sent += 1;
            }
        }
    }

    pub fn record_client_input(&self, id: u64) {
        if let Some(info) = self.client_list.lock().get_mut(&id) {
            info.input_packets += 1;
        }
    }

    pub fn record_keyframe_request(&self, id: u64) {
        if let Some(info) = self.client_list.lock().get_mut(&id) {
            info.keyframe_requests += 1;
        }
    }

    pub fn update_client_feedback(&self, id: u64, v: &Value) {
        let mut map = self.client_list.lock();
        let Some(info) = map.get_mut(&id) else { return };
        let m = &mut info.metrics;
        if let Some(x) = v.get("rtt").and_then(Value::as_f64) {
            m.rtt_ms = Some(x);
        }
        if let Some(x) = v.get("fps").and_then(Value::as_f64) {
            m.fps = Some(x);
        }
        if let Some(x) = v.get("targetFps").and_then(Value::as_f64) {
            m.target_fps = Some(x);
        }
        if let Some(x) = v.get("bitrateMbps").and_then(Value::as_f64) {
            m.bitrate_mbps = Some(x);
        }
        if let Some(x) = v.get("queue").and_then(Value::as_u64) {
            m.queue = Some(x);
        }
        if let Some(x) = v.get("ageMs").and_then(Value::as_f64) {
            m.age_ms = Some(x);
        }
        if let Some(x) = v.get("mode").and_then(Value::as_str) {
            m.mode = x.chars().take(24).collect();
        }
        if let Some(x) = v.get("autoBitrate").and_then(Value::as_bool) {
            m.auto_bitrate = Some(x);
        }
        if let Some(x) = v.get("resync").and_then(Value::as_bool) {
            m.resync = Some(x);
        }
        m.updated_at_ms = library::now_ms() as u64;
    }

    /// Assigns a generation number to a new `/api/input` socket and links it to the stream
    /// client so the Hub can show whether the low-latency input channel is up.
    pub fn begin_input_socket(&self, client_id: Option<u64>) -> u64 {
        let epoch = self.next_input_gen.fetch_add(1, Ordering::Relaxed);
        self.latest_input_gen.store(epoch, Ordering::Relaxed);
        if let Some(id) = client_id {
            if let Some(info) = self.client_list.lock().get_mut(&id) {
                info.input_connected = true;
                info.input_connected_at_ms = library::now_ms() as u64;
                info.input_socket_gen = epoch;
                info.input_connects += 1;
                info.last_activity_ms = info.input_connected_at_ms;
            }
        }
        epoch
    }

    /// Finalizes an input socket. Returns true only when this socket was the client's active
    /// input channel and therefore its held keys/mouse/buttons must be released. A stale
    /// half-open socket closing late must not release input held by a newer reconnected one.
    pub fn finish_input_socket(&self, epoch: u64, client_id: Option<u64>, reason: &str) -> bool {
        let release = if let Some(id) = client_id {
            let mut map = self.client_list.lock();
            match map.get_mut(&id) {
                Some(info) if info.input_socket_gen == epoch => {
                    info.input_connected = false;
                    // A deliberate close (main session ending / host kick) is not an input
                    // drop. Only abnormal losses (read/write error, half-open timeout, lost)
                    // are counted and surfaced in Hub / history.
                    let normal = matches!(reason, "input_client_close" | "input_kicked" | "input_server_shutdown");
                    if !normal {
                        info.input_drops += 1;
                        info.input_last_drop = reason.chars().take(64).collect();
                    }
                    true
                }
                _ => false,
            }
        } else {
            self.latest_input_gen.load(Ordering::Relaxed) == epoch
        };
        tracing::info!(
            "input socket gen={epoch} client={} closed: reason={reason} release={release}",
            client_id.map(|v| v.to_string()).unwrap_or_else(|| "-".to_string())
        );
        release
    }

    /// Stores a client-observed close report against its session record. If the server has not
    /// yet noticed the old socket died, the report is held until that session is finalized.
    pub fn record_client_report(&self, session_id: u64, report: ClientReport) {
        let mut updated = false;
        {
            let mut hist = self.connection_history.lock();
            if let Some(rec) = hist.iter_mut().rev().find(|r| r.id == session_id) {
                rec.client_report = Some(report.clone());
                updated = true;
            }
        }
        if let Some(info) = self.client_list.lock().get_mut(&session_id) {
            info.last_client_report = Some(report.clone());
            updated = true;
        }
        if updated {
            let recs: Vec<ConnectionRecord> = self.connection_history.lock().iter().cloned().collect();
            self.save_history(&recs);
            return;
        }
        let mut pending = self.pending_reports.lock();
        if pending.len() >= 64 {
            pending.clear();
        }
        pending.insert(session_id, report);
    }

    fn save_history(&self, records: &[ConnectionRecord]) {
        let path = self.data_dir.join("connection_history.json");
        let tmp = path.with_extension("json.tmp");
        match serde_json::to_vec_pretty(records) {
            Ok(data) => {
                if let Err(e) = std::fs::write(&tmp, &data).and_then(|_| std::fs::rename(&tmp, &path)) {
                    tracing::warn!("failed to persist connection history: {e}");
                }
            }
            Err(e) => tracing::warn!("failed to serialize connection history: {e}"),
        }
    }

    /// Removes the online entry, appends a completed record to history and persists it.
    pub fn finish_client(
        &self,
        id: u64,
        end_reason: &str,
        end_detail: String,
        ws_close_code: Option<u16>,
    ) -> Option<ConnectionRecord> {
        let info = self.client_list.lock().remove(&id)?;
        let now = library::now_ms() as u64;
        let client_report = self.pending_reports.lock().remove(&id).or(info.last_client_report);
        let record = ConnectionRecord {
            id,
            tab_id: info.tab_id,
            ip: info.ip,
            user_agent: info.user_agent,
            spectate: info.spectate,
            reconnect_count: info.reconnect_count,
            connected_at_ms: info.connected_at_ms,
            disconnected_at_ms: now,
            duration_ms: now.saturating_sub(info.connected_at_ms),
            end_reason: end_reason.to_string(),
            end_detail: end_detail.chars().take(300).collect(),
            ws_close_code,
            frames_sent: info.frames_sent,
            bytes_sent: info.bytes_sent,
            input_packets: info.input_packets,
            input_connects: info.input_connects,
            input_drops: info.input_drops,
            input_last_drop: info.input_last_drop,
            metrics: info.metrics,
            client_report,
        };
        let snapshot = {
            let mut hist = self.connection_history.lock();
            hist.push_back(record.clone());
            while hist.len() > MAX_CONNECTION_HISTORY {
                hist.pop_front();
            }
            hist.iter().cloned().collect::<Vec<_>>()
        };
        self.save_history(&snapshot);
        tracing::info!(
            "client #{} disconnected: reason={} detail={} duration={}ms frames={} bytes={} input_drops={} reconnects_10m={}",
            record.id,
            record.end_reason,
            if record.end_detail.is_empty() { "-" } else { record.end_detail.as_str() },
            record.duration_ms,
            record.frames_sent,
            record.bytes_sent,
            record.input_drops,
            record.reconnect_count
        );
        Some(record)
    }

    /// Snapshot of currently connected clients sorted by session id (oldest first).
    pub fn clients_snapshot(&self) -> Vec<ClientInfo> {
        let mut list: Vec<ClientInfo> = self.client_list.lock().values().cloned().collect();
        list.sort_by_key(|c| c.id);
        list
    }

    pub fn clients_json(&self) -> Vec<Value> {
        let now = library::now_ms() as u64;
        self.clients_snapshot()
            .into_iter()
            .map(|c| {
                let metrics = serde_json::to_value(&c.metrics).unwrap_or(Value::Null);
                serde_json::json!({
                    "id": c.id,
                    "session_id": c.id,
                    "tab_id": c.tab_id,
                    "ip": c.ip,
                    "user_agent": c.user_agent,
                    "connected_at_ms": c.connected_at_ms,
                    "duration_ms": now.saturating_sub(c.connected_at_ms),
                    "spectate": c.spectate,
                    "reconnect_count": c.reconnect_count,
                    "last_activity_ms": c.last_activity_ms,
                    "idle_ms": now.saturating_sub(c.last_activity_ms),
                    "input_connected": c.input_connected,
                    "input_connected_at_ms": c.input_connected_at_ms,
                    "input_connects": c.input_connects,
                    "input_drops": c.input_drops,
                    "input_last_drop": c.input_last_drop,
                    "frames_sent": c.frames_sent,
                    "bytes_sent": c.bytes_sent,
                    "input_packets": c.input_packets,
                    "keyframe_requests": c.keyframe_requests,
                    "metrics": metrics,
                    "client_report": c.last_client_report,
                })
            })
            .collect()
    }

    pub fn clients_history_json(&self, limit: usize) -> Vec<Value> {
        let hist = self.connection_history.lock();
        hist.iter()
            .rev()
            .take(limit)
            .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
            .collect()
    }

    pub fn clients_summary(&self) -> Value {
        let online = self.client_list.lock().len();
        let now = library::now_ms() as u64;
        let hist = self.connection_history.lock();
        let mut recent_disconnects = 0u32;
        let mut recent_reconnects = 0u32;
        let mut recent_abnormal = 0u32;
        let mut abnormal_total = 0u32;
        for rec in hist.iter() {
            let normal = matches!(
                rec.end_reason.as_str(),
                "client_close" | "client_disconnect" | "kicked" | "kick_all" | "host_shutdown" | "server_shutdown"
            );
            if !normal {
                abnormal_total += 1;
            }
            if now.saturating_sub(rec.disconnected_at_ms) <= RECONNECT_WINDOW_MS {
                recent_disconnects += 1;
                if rec.reconnect_count > 0 {
                    recent_reconnects += 1;
                }
                if !normal {
                    recent_abnormal += 1;
                }
            }
        }
        serde_json::json!({
            "online": online,
            "history_total": hist.len(),
            "recent_window_ms": RECONNECT_WINDOW_MS,
            "recent_disconnects": recent_disconnects,
            "recent_reconnects": recent_reconnects,
            "recent_abnormal": recent_abnormal,
            "abnormal_total": abnormal_total,
        })
    }

    pub fn clear_client_history(&self) {
        self.connection_history.lock().clear();
        self.pending_reports.lock().clear();
        self.save_history(&[]);
    }

    /// Disconnect one browser client (by id from `/api/clients`). Returns false if unknown.
    pub fn disconnect_client(&self, id: u64) -> bool {
        if !self.client_list.lock().contains_key(&id) {
            return false;
        }
        let _ = self.kick_one_tx.send(id);
        true
    }

    // ------------------------------------------------------------------
    // Capture target control
    // ------------------------------------------------------------------

    pub fn set_capture_target(&self, target: CaptureTarget) -> Result<(), String> {
        let res = self.capture.set_target(target);
        self.broadcast_status();
        res
    }

    pub fn set_capture_enabled(&self, enabled: bool) -> Result<(), String> {
        let res = self.capture.set_enabled(enabled);
        if let Err(e) = res {
            // If the previous target window disappeared, fall back to the primary monitor.
            if enabled {
                if let Some(monitor) = self.default_monitor_target() {
                    let retry = self.capture.set_target(monitor);
                    self.broadcast_status();
                    return retry.map_err(|e2| format!("{e}；回退到主显示器也失败：{e2}"));
                }
            }
            self.broadcast_status();
            return Err(e);
        }
        self.broadcast_status();
        Ok(())
    }

    // ------------------------------------------------------------------
    // Launching games
    // ------------------------------------------------------------------

    pub fn launch_game(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let game = self
            .games
            .read()
            .iter()
            .find(|g| g.id == id)
            .cloned()
            .ok_or_else(|| "游戏不存在".to_string())?;
        let mut stale_started = None;
        {
            let mut running = self.running.write();
            if let Some(r) = running.as_ref() {
                let alive = r.pid.map(winutil::process_alive).unwrap_or(true);
                if alive {
                    return Err(format!("「{}」正在运行，请先停止它", r.name));
                }
                stale_started = Some(r.started_at);
                *running = None;
            }
        }
        if let Some(started) = stale_started {
            self.clear_pause_for_exited_game(started);
            self.clear_game_window_pid(started);
        }

        let baseline = winutil::window_baseline();
        let launched = winutil::launch_process(&game.path, &game.args, &game.working_dir, game.run_as_admin)?;
        // Per-game profile: temporarily override the live stream settings for this session.
        let mut restore_config: Option<EncoderConfig> = None;
        if let Some(profile) = game.profile.as_ref() {
            if !profile.is_empty() {
                let before = self.capture.config();
                let mut next = before;
                if let Some(fps) = profile.fps {
                    next.fps = fps;
                }
                if let Some(w) = profile.max_width {
                    next.max_width = w;
                }
                if let Some(q) = profile.quality {
                    next.quality = q;
                }
                if let Some(abr) = profile.auto_bitrate {
                    next.auto_bitrate = abr;
                }
                let applied = self.set_live_config(next);
                if applied != before {
                    restore_config = Some(before);
                }
            }
        }
        {
            let mut games = self.games.write();
            if let Some(g) = games.iter_mut().find(|g| g.id == id) {
                g.last_played = Some(library::now_ms());
                g.play_count = g.play_count.saturating_add(1);
            }
            let _ = library::save_games(&self.data_dir, &games);
        }
        let running = RunningGame {
            game_id: game.id.clone(),
            name: game.name.clone(),
            exe_name: launched.exe_name.clone(),
            pid: launched.pid,
            started_at: library::now_ms(),
        };
        *self.running.write() = Some(running.clone());
        *self.game_window_pid.lock() = None;
        self.broadcast_status();

        let state = self.clone();
        let auto_capture = game.auto_capture;
        let _ = std::thread::Builder::new()
            .name("luma-game-tracker".to_string())
            .spawn(move || {
                state.track_running_game(running, auto_capture, baseline, restore_config);
            });
        Ok(())
    }

    fn track_running_game(
        self: Arc<Self>,
        running: RunningGame,
        auto_capture: bool,
        baseline: HashSet<i64>,
        restore_config: Option<EncoderConfig>,
    ) {
        let mut target_hwnd: Option<i64> = None;
        let mut ticks: u32 = 0;
        let mut died_at: Option<u32> = None;
        let mut restore_config = restore_config;
        let restore_profile = |state: &AppState, restore: &mut Option<EncoderConfig>| {
            if let Some(base) = restore.take() {
                state.set_live_config(base);
                tracing::info!("per-game stream profile restored");
            }
        };
        let restore_monitor_if_tracked = |target_hwnd: Option<i64>| {
            let is_tracked = match (self.capture.target(), target_hwnd) {
                (Some(CaptureTarget::Window { hwnd, .. }), Some(tracked)) => hwnd == tracked,
                _ => false,
            };
            if is_tracked && self.capture.enabled() {
                if let Some(monitor) = self.default_monitor_target() {
                    if self.capture.set_target(monitor).is_ok() {
                        tracing::info!("auto capture restored to primary monitor");
                    }
                }
            }
            self.broadcast_status();
        };
        loop {
            std::thread::sleep(Duration::from_millis(250));
            ticks += 1;
            let still_current = self
                .running
                .read()
                .as_ref()
                .map(|r| r.game_id == running.game_id && r.started_at == running.started_at)
                .unwrap_or(false);
            if !still_current {
                // The game was stopped through the UI/API before the tracker noticed the exit.
                restore_monitor_if_tracked(target_hwnd);
                restore_profile(&self, &mut restore_config);
                break;
            }

            let pid_alive = running.pid.map(winutil::process_alive);

            // Locate the game's window: always record its pid for pause-on-disconnect, and
            // switch capture to it when auto capture is enabled.
            let auto_switch = auto_capture && self.settings.read().auto_capture_game;
            let need_window = target_hwnd.is_none()
                && (auto_switch || self.game_window_pid_for(running.started_at).is_none());
            if need_window && ticks <= 96 {
                let search_started = Instant::now();
                let search = winutil::find_game_window(running.pid, &running.exe_name, &baseline);
                let search_ms = search_started.elapsed().as_millis();
                if let Some(w) = search {
                    *self.game_window_pid.lock() = Some((running.started_at, w.pid));
                    if auto_switch {
                        let fg_started = Instant::now();
                        let _ = winutil::ensure_foreground(w.hwnd as isize);
                        let fg_ms = fg_started.elapsed().as_millis();
                        let target = CaptureTarget::Window {
                            hwnd: w.hwnd,
                            pid: w.pid,
                            title: w.title.clone(),
                        };
                        let switch_started = Instant::now();
                        match self.capture.set_target(target) {
                            Ok(()) => {
                                tracing::info!(
                                    "auto capture switched to game window: hwnd={} pid={} title={:?} tick={ticks} search={search_ms}ms foreground={fg_ms}ms switch={}ms",
                                    w.hwnd,
                                    w.pid,
                                    w.title,
                                    switch_started.elapsed().as_millis()
                                );
                                target_hwnd = Some(w.hwnd);
                                self.broadcast_status();
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "auto capture could not capture game window {} ({:?}): {e}",
                                    w.hwnd,
                                    w.title
                                );
                            }
                        }
                    } else {
                        tracing::debug!(
                            "game window located for pause tracking: hwnd={} pid={} tick={ticks} search={search_ms}ms",
                            w.hwnd,
                            w.pid
                        );
                    }
                } else {
                    tracing::debug!("waiting for game window (tick {ticks}, search={search_ms}ms)");
                }
            }

            // Detect exit.
            if pid_alive == Some(false) && died_at.is_none() && ticks >= 2 {
                died_at = Some(ticks);
            }
            let exited = if let Some(hwnd) = target_hwnd {
                // Track the window itself once found: handles launchers that spawn a child.
                if winutil::window_geometry(hwnd as isize).is_none() {
                    true
                } else if pid_alive == Some(false) {
                    // A bootstrapper may exit while its game window is still owned by another process.
                    died_at.map(|d| ticks.saturating_sub(d) > 16).unwrap_or(false)
                } else {
                    false
                }
            } else if let Some(d) = died_at {
                ticks.saturating_sub(d) > 12
            } else if pid_alive.is_none() {
                // Shell-launched shortcut: we cannot observe its process, give up after 20s.
                ticks > 80
            } else {
                false
            };

            if exited {
                {
                    let mut r = self.running.write();
                    if r.as_ref().map(|x| x.started_at == running.started_at && x.game_id == running.game_id).unwrap_or(false) {
                        *r = None;
                    }
                }
                self.clear_pause_for_exited_game(running.started_at);
                self.clear_game_window_pid(running.started_at);
                restore_monitor_if_tracked(target_hwnd);
                restore_profile(&self, &mut restore_config);
                break;
            }
        }
    }

    pub fn stop_running_game(&self) -> Result<(), String> {
        let mut pause = self.pause.lock();
        if pause.paused {
            // Try to unfreeze first so termination always acts on a runnable process.
            let _ = self.resume_locked(&mut pause);
        }
        let running = self.running.read().clone();
        let Some(r) = running else {
            *pause = GamePauseState::default();
            return Ok(());
        };
        if let Some(pid) = r.pid {
            if winutil::process_alive(pid) {
                winutil::terminate_process(pid);
            }
        }
        // For shell-launched shortcuts or when termination failed, clear the state manually.
        if let Some(pid) = r.pid {
            for _ in 0..8 {
                if !winutil::process_alive(pid) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(60));
            }
        }
        {
            let mut running = self.running.write();
            if running.as_ref().map(|x| x.started_at == r.started_at).unwrap_or(false) {
                *running = None;
            }
        }
        *pause = GamePauseState::default();
        self.clear_game_window_pid(r.started_at);
        drop(pause);
        self.broadcast_status();
        Ok(())
    }

    // ------------------------------------------------------------------
    // Pause / resume running game (client disconnect)
    // ------------------------------------------------------------------

    pub fn pause_snapshot(&self) -> GamePauseState {
        self.pause.lock().clone()
    }

    pub fn pause_json(&self) -> Value {
        let p = self.pause.lock();
        serde_json::json!({
            "paused": p.paused,
            "reason": p.reason,
            "since_ms": p.since_ms,
            "game_id": p.game_id,
            "pids": p.pids,
            "error": p.error,
        })
    }

    fn push_pause_notice(&self, message: impl Into<String>, is_error: bool) {
        *self.pause_notice.lock() = Some((message.into(), is_error));
    }

    /// One-shot notice for the native GUI toast (auto pause, auto resume, failure).
    pub fn take_pause_notice(&self) -> Option<(String, bool)> {
        self.pause_notice.lock().take()
    }

    fn game_window_pid_for(&self, started_at: i64) -> Option<u32> {
        self.game_window_pid
            .lock()
            .and_then(|(st, pid)| (st == started_at).then_some(pid))
    }

    fn clear_game_window_pid(&self, started_at: i64) {
        let mut window = self.game_window_pid.lock();
        if window.as_ref().map(|(st, _)| *st == started_at).unwrap_or(false) {
            *window = None;
        }
    }

    fn try_pause_locked(&self, pause: &mut GamePauseState, reason: &str) -> Result<bool, String> {
        if pause.paused {
            return Ok(false);
        }
        let Some(running) = self.running.read().clone() else {
            return Ok(false);
        };
        let target = self
            .game_window_pid_for(running.started_at)
            .or(running.pid)
            .ok_or_else(|| "找不到游戏进程（可能是快捷方式启动，且尚未定位到游戏窗口）".to_string())?;
        if !winutil::process_alive(target) {
            return Err("游戏进程已结束".to_string());
        }
        let pids = match winutil::suspend_process_tree(target) {
            Ok(pids) => pids,
            Err(e) => {
                pause.error = e.clone();
                return Err(e);
            }
        };
        let still_same = self
            .running
            .read()
            .as_ref()
            .map(|r| r.game_id == running.game_id && r.started_at == running.started_at)
            .unwrap_or(false);
        if !still_same {
            let _ = winutil::resume_processes(&pids);
            return Ok(false);
        }
        pause.paused = true;
        pause.reason = reason.to_string();
        pause.since_ms = library::now_ms().max(0) as u64;
        pause.game_id = running.game_id.clone();
        pause.game_started_at = running.started_at;
        pause.pids = pids;
        pause.error.clear();
        tracing::info!(
            "game paused: reason={reason} game={} pids={:?}",
            pause.game_id,
            pause.pids
        );
        Ok(true)
    }

    fn resume_locked(&self, pause: &mut GamePauseState) -> Result<bool, String> {
        if !pause.paused {
            return Ok(false);
        }
        let failed = winutil::resume_processes(&pause.pids);
        if !failed.is_empty() {
            pause.pids = failed.clone();
            pause.error = format!("恢复游戏进程失败：{failed:?}");
            return Err(pause.error.clone());
        }
        let game_id = pause.game_id.clone();
        *pause = GamePauseState::default();
        tracing::info!("game resumed: game={game_id}");
        Ok(true)
    }

    /// Pause the currently running game (manual UI/API call or automatic on disconnect).
    pub fn pause_running_game(&self, reason: &str) -> Result<bool, String> {
        let mut pause = self.pause.lock();
        if self.running.read().is_none() {
            return Err("当前没有正在运行的游戏".to_string());
        }
        let res = self.try_pause_locked(&mut pause, reason);
        drop(pause);
        if matches!(res, Ok(true)) || res.is_err() {
            self.broadcast_status();
        }
        res
    }

    /// Resume a paused game. Returns `Ok(false)` when the game was not paused.
    pub fn resume_running_game(&self) -> Result<bool, String> {
        let mut pause = self.pause.lock();
        let res = self.resume_locked(&mut pause);
        drop(pause);
        if matches!(res, Ok(true)) || res.is_err() {
            self.broadcast_status();
        }
        res
    }

    /// Called from client cleanup after the session was removed from `client_list`.
    pub fn on_client_disconnected_for_pause(&self, end_reason: &str) {
        if matches!(end_reason, "server_shutdown" | "host_shutdown") {
            return;
        }
        if !self.settings.read().pause_on_disconnect {
            return;
        }
        let mut pause = self.pause.lock();
        if pause.paused {
            return;
        }
        // Only pause when no controlling (non-spectator) client remains.
        if self.client_list.lock().values().any(|c| !c.spectate) {
            return;
        }
        let res = self.try_pause_locked(&mut pause, "client_disconnect");
        drop(pause);
        match res {
            Ok(true) => {
                self.push_pause_notice("客户端已断开，已自动暂停正在运行的游戏", false);
                self.broadcast_status();
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!("auto pause on client disconnect failed: {e}");
                self.push_pause_notice(format!("客户端已断开，但自动暂停游戏失败：{e}"), true);
                self.broadcast_status();
            }
        }
    }

    /// Called after a controlling client registers. A pause caused by disconnect is lifted
    /// automatically; a manual pause stays until the host explicitly resumes it.
    pub fn on_controller_connected(&self) {
        let mut pause = self.pause.lock();
        if !pause.paused || pause.reason != "client_disconnect" {
            return;
        }
        let res = self.resume_locked(&mut pause);
        drop(pause);
        match res {
            Ok(true) => {
                self.push_pause_notice("客户端已重新连接，游戏已恢复运行", false);
                self.broadcast_status();
            }
            Err(e) => {
                self.push_pause_notice(format!("客户端已连接，但恢复游戏失败：{e}"), true);
                self.broadcast_status();
            }
            Ok(false) => {}
        }
    }

    fn clear_pause_for_exited_game(&self, started_at: i64) {
        let mut pause = self.pause.lock();
        if pause.game_started_at == started_at && (pause.paused || !pause.pids.is_empty()) {
            if pause.paused {
                let _ = winutil::resume_processes(&pause.pids);
            }
            *pause = GamePauseState::default();
        }
    }

    /// Resume any paused game before the launcher exits (otherwise the game would stay frozen).
    pub fn resume_paused_for_shutdown(&self) {
        let mut pause = self.pause.lock();
        if pause.paused {
            let _ = self.resume_locked(&mut pause);
        }
    }
}

impl Drop for AppState {
    fn drop(&mut self) {
        let pause = self.pause.lock();
        if pause.paused && !pause.pids.is_empty() {
            // Safety net for abnormal/other exit paths that never reach resume_paused_for_shutdown.
            let _ = winutil::resume_processes(&pause.pids);
        }
    }
}