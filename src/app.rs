//! Shared application state and game-launch orchestration.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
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

#[derive(Clone, Debug)]
pub struct ClientInfo {
    pub id: u64,
    pub ip: String,
    pub user_agent: String,
    pub connected_at_ms: u64,
    pub spectate: bool,
}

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
    /// Broadcasts a single client id to disconnect; handle_socket watches this alongside `kick_tx`.
    pub kick_one_tx: broadcast::Sender<u64>,
    pub events: broadcast::Sender<String>,
    pub kick_tx: watch::Sender<u64>,
    pub running: RwLock<Option<RunningGame>>,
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
            kick_one_tx,
            events,
            kick_tx,
            running: RwLock::new(None),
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
        {
            let mut map = self.auth_failures.lock();
            map.retain(|_, (_, t)| now.duration_since(*t) < Duration::from_secs(60));
            if let Some((count, _)) = map.get(&ip) {
                if *count >= 12 {
                    return Err(AuthError::RateLimited);
                }
            }
            let normalized = key.trim().to_ascii_uppercase();
            let expected = self.pairing_code.read().clone();
            if normalized == expected {
                map.remove(&ip);
                return Ok(());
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

    pub fn register_client(&self, ip: String, user_agent: String, spectate: bool) -> u64 {
        let id = self.next_client_id.fetch_add(1, Ordering::Relaxed);
        self.client_list.lock().insert(
            id,
            ClientInfo {
                id,
                ip,
                user_agent,
                connected_at_ms: library::now_ms() as u64,
                spectate,
            },
        );
        id
    }

    pub fn unregister_client(&self, id: u64) {
        self.client_list.lock().remove(&id);
    }

    pub fn clients_json(&self) -> Vec<Value> {
        let mut list: Vec<ClientInfo> = self.client_list.lock().values().cloned().collect();
        list.sort_by_key(|c| c.id);
        list.into_iter()
            .map(|c| {
                serde_json::json!({
                    "id": c.id,
                    "ip": c.ip,
                    "user_agent": c.user_agent,
                    "connected_at_ms": c.connected_at_ms,
                    "spectate": c.spectate,
                })
            })
            .collect()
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
        {
            let mut running = self.running.write();
            if let Some(r) = running.as_ref() {
                let alive = r.pid.map(winutil::process_alive).unwrap_or(true);
                if alive {
                    return Err(format!("「{}」正在运行，请先停止它", r.name));
                }
                *running = None;
            }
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

            // Look for the game's window and switch capture to it.
            if target_hwnd.is_none() && auto_capture && self.settings.read().auto_capture_game && ticks <= 96 {
                let search_started = Instant::now();
                let search = winutil::find_game_window(running.pid, &running.exe_name, &baseline);
                let search_ms = search_started.elapsed().as_millis();
                if let Some(w) = search {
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
                restore_monitor_if_tracked(target_hwnd);
                restore_profile(&self, &mut restore_config);
                break;
            }
        }
    }

    pub fn stop_running_game(&self) -> Result<(), String> {
        let running = self.running.read().clone();
        let Some(r) = running else {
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
        self.broadcast_status();
        Ok(())
    }
}