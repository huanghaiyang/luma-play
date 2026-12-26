//! Embedded HTTP + WebSocket server. Serves the browser client and the LAN API.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path as AxPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::serve::ListenerExt;
use axum::{Json, Router};
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};

use crate::app::{AppState, AuthError, ClientReport};
use crate::capture::{ClientBacklog, EncodedFrame, StreamEvent, StreamInit};
use crate::models::{CaptureTarget, EncoderConfig};
use crate::protocol;
use crate::winutil;

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const OPUS_DECODER_JS: &str = include_str!("../web/vendor/opus-decoder.min.js");
const STYLE_CSS: &str = include_str!("../web/style.css");
const FAVICON_SVG: &str = include_str!("../web/favicon.svg");
const MANIFEST: &str = include_str!("../web/manifest.webmanifest");
const SW_JS: &str = include_str!("../web/sw.js");
const ICON_192: &[u8] = include_bytes!("../web/icon-192.png");
const ICON_512: &[u8] = include_bytes!("../web/icon-512.png");
const APPLE_ICON: &[u8] = include_bytes!("../web/apple-touch-icon.png");

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/assets/app.js", get(app_js))
        .route("/assets/opus-decoder.min.js", get(opus_decoder_js))
        .route("/assets/style.css", get(style_css))
        .route("/favicon.svg", get(favicon))
        .route("/manifest.webmanifest", get(manifest))
        .route("/sw.js", get(service_worker))
        .route("/icon-192.png", get(icon_192))
        .route("/icon-512.png", get(icon_512))
        .route("/apple-touch-icon.png", get(apple_icon))
        .route("/api/connect", get(api_connect))
        .route("/api/status", get(api_status))
        .route("/api/audio", get(api_audio).post(api_audio_control))
        .route("/api/wol", get(api_wol_info).post(api_wol_send))
        .route("/api/games", get(api_games).post(api_add_game))
        .route("/api/games/{id}", patch(api_update_game).delete(api_delete_game))
        .route("/api/games/{id}/launch", post(api_launch_game))
        .route("/api/games/{id}/stop", post(api_stop_game))
        .route("/api/games/{id}/pause", post(api_pause_game))
        .route("/api/games/{id}/resume", post(api_resume_game))
        .route("/api/games/{id}/cover", get(api_game_cover).post(api_game_cover_upload).delete(api_game_cover_delete).layer(DefaultBodyLimit::max(12 * 1024 * 1024)))
        .route("/api/targets", get(api_targets))
        .route("/api/target", post(api_set_target))
        .route("/api/config", post(api_set_config))
        .route("/api/capture", post(api_set_capture))
        .route("/api/clients/disconnect", post(api_kick_clients))
        .route("/api/clients", get(api_clients))
        .route("/api/clients/history/clear", post(api_clear_client_history))
        .route("/api/clients/{id}/disconnect", post(api_kick_client))
        .route("/api/pairing/rotate", post(api_rotate_pairing))
        .route("/api/host/startup", get(api_startup_get).post(api_startup_set))
        .route("/api/host/monitor-off", post(api_monitor_off))
        .route("/api/recording", get(api_recording_status))
        .route("/api/recording/start", post(api_recording_start))
        .route("/api/recording/stop", post(api_recording_stop))
        .route("/api/recording/replay", post(api_recording_replay))
        .route("/api/recordings", get(api_recordings_list))
        .route("/api/recordings/{name}", get(api_recording_file).delete(api_recording_delete))
        .route("/api/clipboard", get(api_clipboard_get).post(api_clipboard_set))
        .route("/api/text", post(api_send_text))
        .route("/api/ws", get(ws_handler))
        .route("/api/input", get(input_ws_handler))
        .with_state(state)
}

// ----------------------------------------------------------------------
// Static assets
// ----------------------------------------------------------------------

fn asset_response(body: &'static str, content_type: &'static str) -> Response {
    let mut resp = ([(header::CONTENT_TYPE, content_type)], body).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store, max-age=0"));
    resp
}

async fn index() -> Response {
    asset_response(INDEX_HTML, "text/html; charset=utf-8")
}
async fn app_js() -> Response {
    asset_response(APP_JS, "application/javascript; charset=utf-8")
}
async fn opus_decoder_js() -> Response {
    asset_response(OPUS_DECODER_JS, "application/javascript; charset=utf-8")
}
async fn style_css() -> Response {
    asset_response(STYLE_CSS, "text/css; charset=utf-8")
}
async fn favicon() -> Response {
    let mut resp = ([(header::CONTENT_TYPE, "image/svg+xml")], FAVICON_SVG).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600"));
    resp
}
fn bytes_response(body: &'static [u8], content_type: &'static str, cache: &'static str) -> Response {
    let mut resp = body.into_response();
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    resp
}
async fn manifest() -> Response {
    asset_response(MANIFEST, "application/manifest+json; charset=utf-8")
}
async fn service_worker() -> Response {
    let mut resp = ([(header::CONTENT_TYPE, "application/javascript; charset=utf-8")], SW_JS).into_response();
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp.headers_mut()
        .insert("service-worker-allowed", HeaderValue::from_static("/"));
    resp
}
async fn icon_192() -> Response {
    bytes_response(ICON_192, "image/png", "public, max-age=86400")
}
async fn icon_512() -> Response {
    bytes_response(ICON_512, "image/png", "public, max-age=86400")
}
async fn apple_icon() -> Response {
    bytes_response(APPLE_ICON, "image/png", "public, max-age=86400")
}

// ----------------------------------------------------------------------
// Auth helpers
// ----------------------------------------------------------------------

fn extract_key(headers: &HeaderMap, q: &HashMap<String, String>) -> String {
    q.get("key")
        .cloned()
        .or_else(|| headers.get("x-luma-key").and_then(|v| v.to_str().ok()).map(|s| s.to_string()))
        .unwrap_or_default()
}

fn auth_error_response(e: AuthError) -> Response {
    match e {
        AuthError::Invalid => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"ok": false, "error": "配对码不正确，请查看 Windows 启动器上的 6 位配对码"})),
        )
            .into_response(),
        AuthError::RateLimited => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"ok": false, "error": "尝试次数过多，请 1 分钟后再试"})),
        )
            .into_response(),
    }
}

fn check_auth(state: &AppState, headers: &HeaderMap, q: &HashMap<String, String>, ip: IpAddr) -> Result<(), Response> {
    state.verify_key(&extract_key(headers, q), ip).map_err(auth_error_response)
}

fn bad_request(msg: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": msg.into()}))).into_response()
}

// ----------------------------------------------------------------------
// REST API
// ----------------------------------------------------------------------

async fn api_connect(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let mut v = protocol::hello_json(&state);
    if let Some(o) = v.as_object_mut() {
        o.insert("ok".to_string(), json!(true));
    }
    Json(v).into_response()
}

async fn api_status(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let mut v = protocol::status_json(&state);
    let m = state.input.metrics();
    if let Some(o) = v.as_object_mut() {
        o.insert(
            "input_metrics".to_string(),
            json!({
                "keys_injected": m.keys_injected,
                "mouse_injected": m.mouse_injected,
                "gamepad_packets": m.gamepad_packets,
                "input_packets": m.input_packets,
                "binary_packets": m.binary_packets,
                "input_events": m.input_events,
                "sendinput_batches": m.sendinput_batches,
                "backend": m.backend.as_str(),
            }),
        );
    }
    Json(v).into_response()
}

async fn api_audio(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    Json(state.audio.api_json()).into_response()
}

async fn api_audio_control(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    match state.audio.handle_control(&body) {
        Ok(v) => Json(v).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn api_wol_info(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    Json(crate::wol::info_json()).into_response()
}

async fn api_wol_send(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let mac_input = body.get("mac").and_then(Value::as_str).unwrap_or("");
    let mac = match crate::wol::parse_mac(mac_input) {
        Ok(m) => m,
        Err(e) => return bad_request(e),
    };
    let broadcast_input = body.get("broadcast").and_then(Value::as_str);
    let broadcast = match crate::wol::parse_broadcast(broadcast_input) {
        Ok(b) => b,
        Err(e) => return bad_request(e),
    };
    let port_input = match body.get("port") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64().and_then(|p| u16::try_from(p).ok()) {
            Some(p) => Some(p),
            None => return bad_request("无效的端口号（应为 1–65535）".to_string()),
        },
    };
    let port = match crate::wol::parse_port(port_input) {
        Ok(p) => p,
        Err(e) => return bad_request(e),
    };
    let password_input = body.get("password").and_then(Value::as_str).unwrap_or("");
    let password = match crate::wol::parse_password(password_input) {
        Ok(p) => p,
        Err(e) => return bad_request(e),
    };
    let repeat = match body.get("repeat") {
        None | Some(Value::Null) => crate::wol::DEFAULT_WOL_REPEAT,
        Some(v) => match v.as_u64().and_then(|n| u8::try_from(n).ok()) {
            Some(n) if (1..=10).contains(&n) => n,
            _ => return bad_request("重复次数需在 1–10 之间".to_string()),
        },
    };
    // UDP send is quick but blocking; keep it off the async executor's core threads.
    let wake_mac = mac;
    let pw = password.clone();
    let result = tokio::task::spawn_blocking(move || {
        crate::wol::wake_and_record(wake_mac, broadcast, port, pw.as_deref(), repeat)
    })
    .await;
    match result {
        Ok(Ok(report)) => Json(json!({
            "ok": true,
            "mac": report.mac,
            "broadcast": report.broadcast,
            "port": report.port,
            "packet_bytes": report.packet_bytes,
            "packets_sent": report.packets_sent,
            "secure_on": report.secure_on,
            "last": crate::wol::last_wake_json(),
        }))
        .into_response(),
        Ok(Err(e)) => bad_request(e),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("网络唤醒任务异常：{e}")})),
        )
            .into_response(),
    }
}

async fn api_games(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let games = state.games.read().clone();
    Json(json!({"ok": true, "games": games})).into_response()
}

async fn api_add_game(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let Some(path) = body.get("path").and_then(Value::as_str) else {
        return bad_request("缺少 path 字段");
    };
    let name = body.get("name").and_then(Value::as_str);
    match state.add_game(path, name) {
        Ok((game, added)) => Json(json!({"ok": true, "game": game, "added": added})).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn api_update_game(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    match state.update_game(&id, &body) {
        Ok(game) => Json(json!({"ok": true, "game": game})).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn api_delete_game(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    match state.remove_game(&id) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn api_launch_game(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    match state.launch_game(&id) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn api_stop_game(
    State(state): State<Arc<AppState>>,
    AxPath(_id): AxPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    match state.stop_running_game() {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn api_pause_game(
    State(state): State<Arc<AppState>>,
    AxPath(_id): AxPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    match state.pause_running_game("manual") {
        Ok(changed) => Json(json!({
            "ok": true,
            "changed": changed,
            "pause": state.pause_json(),
            "running": state.running.read().clone(),
        }))
        .into_response(),
        Err(e) => bad_request(e),
    }
}

async fn api_resume_game(
    State(state): State<Arc<AppState>>,
    AxPath(_id): AxPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    match state.resume_running_game() {
        Ok(changed) => Json(json!({
            "ok": true,
            "changed": changed,
            "pause": state.pause_json(),
            "running": state.running.read().clone(),
        }))
        .into_response(),
        Err(e) => bad_request(e),
    }
}

async fn api_set_target(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let target: CaptureTarget = match serde_json::from_value(body) {
        Ok(t) => t,
        Err(e) => return bad_request(format!("无效的采集目标：{e}")),
    };
    match state.set_capture_target(target) {
        Ok(()) => Json(json!({"ok": true, "status": protocol::status_json(&state)})).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn api_set_config(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let cfg = config_from_value(&state.capture.config(), &body);
    let cfg = state.set_live_config(cfg);
    Json(json!({"ok": true, "config": cfg})).into_response()
}

async fn api_set_capture(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    match state.set_capture_enabled(enabled) {
        Ok(()) => Json(json!({"ok": true, "status": protocol::status_json(&state)})).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn api_kick_clients(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    state.kick_all_clients();
    Json(json!({"ok": true})).into_response()
}

async fn api_game_cover(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let cover = state
        .games
        .read()
        .iter()
        .find(|g| g.id == id)
        .and_then(|g| g.cover.clone());
    let Some(filename) = cover else {
        return (StatusCode::NOT_FOUND, Json(json!({"ok": false, "error": "没有封面"}))).into_response();
    };
    let path = crate::library::cover_path(&state.data_dir, &filename);
    let Ok(bytes) = tokio::fs::read(&path).await else {
        return (StatusCode::NOT_FOUND, Json(json!({"ok": false, "error": "封面文件不存在"}))).into_response();
    };
    let ct = match path.extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        _ => "image/png",
    };
    let mut resp = bytes.into_response();
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=3600"));
    resp
}

async fn api_game_cover_upload(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    if body.is_empty() {
        return bad_request("没有收到图片数据");
    }
    if body.len() > 10 * 1024 * 1024 {
        return bad_request("图片过大（上限 10 MB）");
    }
    let st = state.clone();
    let gid = id.clone();
    match tokio::task::spawn_blocking(move || st.set_cover_bytes(&gid, &body)).await {
        Ok(Ok(game)) => Json(json!({"ok": true, "game": game})).into_response(),
        Ok(Err(e)) => bad_request(e),
        Err(e) => bad_request(format!("保存封面失败：{e}")),
    }
}

async fn api_game_cover_delete(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    match state.clear_cover(&id) {
        Ok(game) => Json(json!({"ok": true, "game": game})).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn api_targets(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let current = state.capture.target();
    let monitors: Vec<Value> = winutil::list_monitors()
        .into_iter()
        .map(|m| {
            json!({
                "kind": "monitor",
                "device": m.id,
                "label": m.label(),
                "name": m.name,
                "width": m.width,
                "height": m.height,
                "primary": m.primary,
            })
        })
        .collect();
    let mut windows: Vec<Value> = winutil::list_windows()
        .into_iter()
        .map(|w| {
            json!({
                "kind": "window",
                "hwnd": w.hwnd,
                "pid": w.pid,
                "title": w.title,
                "process_name": w.process_name,
                "width": w.width,
                "height": w.height,
            })
        })
        .collect();
    windows.truncate(80);
    Json(json!({"ok": true, "current": current, "monitors": monitors, "windows": windows})).into_response()
}

async fn api_clients(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    Json(json!({
        "ok": true,
        "clients": state.clients_json(),
        "history": state.clients_history_json(50),
        "summary": state.clients_summary(),
    }))
    .into_response()
}

async fn api_clear_client_history(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    state.clear_client_history();
    Json(json!({"ok": true})).into_response()
}

async fn api_kick_client(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let Ok(id) = id.parse::<u64>() else {
        return bad_request("无效的客户端编号");
    };
    if state.disconnect_client(id) {
        Json(json!({"ok": true})).into_response()
    } else {
        (StatusCode::NOT_FOUND, Json(json!({"ok": false, "error": "客户端不存在或已断开"}))).into_response()
    }
}

async fn api_rotate_pairing(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let key = state.refresh_pairing_code();
    Json(json!({"ok": true, "key": key, "url": state.primary_url(), "urls": state.urls()})).into_response()
}

async fn api_startup_get(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let enabled = tokio::task::spawn_blocking(winutil::startup_enabled).await.unwrap_or(false);
    Json(json!({"ok": true, "enabled": enabled, "keep_awake": winutil::stream_keep_awake_active()})).into_response()
}

async fn api_startup_set(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    match tokio::task::spawn_blocking(move || winutil::set_startup_enabled(enabled)).await {
        Ok(Ok(now)) => Json(json!({"ok": true, "enabled": now})).into_response(),
        Ok(Err(e)) => bad_request(e),
        Err(e) => bad_request(format!("系统调用失败：{e}")),
    }
}

async fn api_monitor_off(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    // Small delay lets the HTTP response reach the browser before the display sleeps.
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(350)).await;
        winutil::turn_off_monitor();
    });
    Json(json!({"ok": true})).into_response()
}

async fn api_recording_status(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    Json(json!({
        "ok": true,
        "recording": state.recorder.status_json(),
        "items": state.recorder.list_recordings(),
    }))
    .into_response()
}

async fn api_recording_start(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    match state.recorder.start_recording() {
        Ok(rec) => Json(json!({"ok": true, "recording": rec})).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn api_recording_stop(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    match state.recorder.stop_recording() {
        Ok(rec) => Json(json!({"ok": true, "recording": rec})).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn api_recording_replay(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    match state.recorder.save_replay() {
        Ok(name) => Json(json!({
            "ok": true,
            "name": name,
            "url": format!("/api/recordings/{name}"),
            "recording": state.recorder.status_json(),
        }))
        .into_response(),
        Err(e) => bad_request(e),
    }
}

async fn api_recordings_list(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    Json(json!({"ok": true, "items": state.recorder.list_recordings(), "recording": state.recorder.status_json()}))
        .into_response()
}

/// Parses a single HTTP byte range (`bytes=start-end`, `bytes=start-`, `bytes=-suffix`).
/// Returns inclusive `(start, end)` clamped to the file length.
fn parse_byte_range(spec: &str, len: u64) -> Result<(u64, u64), ()> {
    if len == 0 {
        return Err(());
    }
    let spec = spec.trim();
    let rest = spec.strip_prefix("bytes=").ok_or(())?;
    let part = rest.split(',').next().unwrap_or("").trim();
    let (a, b) = part.split_once('-').ok_or(())?;
    if a.is_empty() {
        let suffix: u64 = b.trim().parse().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        let start = len.saturating_sub(suffix);
        return Ok((start, len - 1));
    }
    let start: u64 = a.trim().parse().map_err(|_| ())?;
    if start >= len {
        return Err(());
    }
    let end = if b.trim().is_empty() {
        len - 1
    } else {
        b.trim().parse::<u64>().map_err(|_| ())?.min(len - 1)
    };
    if end < start {
        return Err(());
    }
    Ok((start, end))
}

async fn api_recording_file(
    State(state): State<Arc<AppState>>,
    AxPath(name): AxPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let Some(path) = state.recorder.file_path(&name) else {
        return bad_request("无效的文件名");
    };
    let Ok(bytes) = tokio::fs::read(&path).await else {
        return (StatusCode::NOT_FOUND, Json(json!({"ok": false, "error": "录制文件不存在"}))).into_response();
    };
    let total = bytes.len() as u64;
    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    if let Some(spec) = range_header {
        let Ok((start, end)) = parse_byte_range(spec, total) else {
            let mut resp = (
                StatusCode::RANGE_NOT_SATISFIABLE,
                Json(json!({"ok": false, "error": "请求的字节范围无效"})),
            )
                .into_response();
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{total}")) {
                resp.headers_mut().insert(header::CONTENT_RANGE, v);
            }
            resp.headers_mut().insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            return resp;
        };
        let slice = bytes[start as usize..=end as usize].to_vec();
        let mut resp = slice.into_response();
        *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
        if let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")) {
            resp.headers_mut().insert(header::CONTENT_RANGE, v);
        }
        if let Ok(v) = HeaderValue::from_str(&(end - start + 1).to_string()) {
            resp.headers_mut().insert(header::CONTENT_LENGTH, v);
        }
        resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
        resp.headers_mut()
            .insert(header::CONTENT_DISPOSITION, HeaderValue::from_static("inline"));
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        resp.headers_mut().insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        return resp;
    }
    let mut resp = bytes.into_response();
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
    resp.headers_mut()
        .insert(header::CONTENT_DISPOSITION, HeaderValue::from_static("inline"));
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut().insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    resp
}

async fn api_recording_delete(
    State(state): State<Arc<AppState>>,
    AxPath(name): AxPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    match state.recorder.delete_recording(&name) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => bad_request(e),
    }
}

async fn api_clipboard_get(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    match tokio::task::spawn_blocking(winutil::read_clipboard_text).await {
        Ok(Ok(text)) => Json(json!({"ok": true, "text": text})).into_response(),
        Ok(Err(e)) => bad_request(e),
        Err(e) => bad_request(format!("读取剪贴板失败：{e}")),
    }
}

async fn api_clipboard_set(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let text = body.get("text").and_then(Value::as_str).unwrap_or("").to_string();
    let text2 = text.clone();
    match tokio::task::spawn_blocking(move || winutil::write_clipboard_text(&text2)).await {
        Ok(Ok(())) => Json(json!({"ok": true, "length": text.chars().count()})).into_response(),
        Ok(Err(e)) => bad_request(e),
        Err(e) => bad_request(format!("写入剪贴板失败：{e}")),
    }
}

async fn api_send_text(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let text = body.get("text").and_then(Value::as_str).unwrap_or("");
    if text.is_empty() {
        return bad_request("缺少 text 字段");
    }
    let Some(geom) = state.capture.geometry_for_input() else {
        return bad_request("当前没有可输入的采集目标");
    };
    state.input.handle_text(text, &geom);
    Json(json!({"ok": true, "length": text.chars().count()})).into_response()
}

fn config_from_value(current: &EncoderConfig, v: &Value) -> EncoderConfig {
    let mut cfg = *current;
    if let Some(x) = v.get("fps").and_then(Value::as_u64) {
        cfg.fps = x as u32;
    }
    if let Some(x) = v.get("max_width").and_then(Value::as_u64) {
        cfg.max_width = x as u32;
    }
    if let Some(x) = v.get("quality").and_then(Value::as_u64) {
        cfg.quality = x as u8;
    }
    if let Some(x) = v.get("auto_bitrate").and_then(Value::as_bool) {
        cfg.auto_bitrate = x;
    }
    if let Some(x) = v.get("encoder").and_then(Value::as_str).and_then(crate::models::EncoderPreference::from_str) {
        cfg.encoder = x;
    }
    cfg.sanitize()
}

// ----------------------------------------------------------------------
// WebSocket streaming
// ----------------------------------------------------------------------

async fn ws_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let spectate = q
        .get("spectate")
        .map(|s| s == "1" || s.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let ip = addr.ip().to_string();
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(160)
        .collect::<String>();
    let tab_id = q
        .get("tab")
        .map(|s| s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(48).collect::<String>())
        .unwrap_or_default();
    ws.max_message_size(16 * 1024 * 1024)
        .max_frame_size(16 * 1024 * 1024)
        .on_upgrade(move |socket| handle_socket(socket, state, ip, user_agent, spectate, tab_id))
}

/// H.264 stream initialization message (little endian):
///   magic "LMI1" | stream_id u32 | width u16 | height u16 | fps u16 | bitrate_kbps u16
///   followed by the fMP4 initialization segment (`ftyp` + `moov`).
fn init_message(init: &StreamInit) -> Message {
    let mut buf = Vec::with_capacity(16 + init.init.len());
    buf.extend_from_slice(b"LMI1");
    buf.extend_from_slice(&init.stream_id.to_le_bytes());
    buf.extend_from_slice(&init.width.to_le_bytes());
    buf.extend_from_slice(&init.height.to_le_bytes());
    buf.extend_from_slice(&(init.fps.min(u16::MAX as u32) as u16).to_le_bytes());
    buf.extend_from_slice(&((init.bitrate / 1000).min(u16::MAX as u32) as u16).to_le_bytes());
    buf.extend_from_slice(&init.init);
    Message::Binary(buf.into())
}

/// H.264 fragment message (little endian):
///   magic "LMF1" | stream_id u32 | seq u32 | ts_ms u64 | flags u32
///   followed by one `moof` + `mdat` fragment. flags bit 0 = keyframe.
fn binary_message(frame: &EncodedFrame) -> Message {
    let mut buf = Vec::with_capacity(24 + frame.payload.len());
    buf.extend_from_slice(b"LMF1");
    buf.extend_from_slice(&frame.stream_id.to_le_bytes());
    buf.extend_from_slice(&frame.seq.to_le_bytes());
    buf.extend_from_slice(&frame.ts_ms.to_le_bytes());
    buf.extend_from_slice(&(if frame.keyframe { 1u32 } else { 0u32 }).to_le_bytes());
    buf.extend_from_slice(&frame.payload);
    Message::Binary(buf.into())
}

const AUDIO_CODEC_PCM: u8 = 0;
const AUDIO_CODEC_OPUS: u8 = 1;

/// Builds the `audio_config` text for the codec this client selected. Falls back to PCM
/// when Opus is unavailable (endpoint loopback mode or encoder init failure).
fn audio_config_text(state: &Arc<AppState>, codec: u8) -> Option<String> {
    state.audio.config_json_for(codec == AUDIO_CODEC_OPUS)
}

enum NextOut {
    Text(String),
    Init(Arc<StreamInit>),
    Frame(Arc<EncodedFrame>),
    Audio(Arc<Vec<u8>>),
    /// Raw Opus packet (`LMA2`, 10 ms stereo frame).
    AudioOpus(Arc<Vec<u8>>),
    Ping,
    Kick(String, &'static str),
}

/// Send the cached init (if not already current) and a decodable keyframe-led GOP.
/// Returns Ok(true) when at least one keyframe-led chain was written.
async fn replay_backlog(
    sender: &mut SplitSink<WebSocket, Message>,
    backlog: ClientBacklog,
    last_stream_id: &mut u32,
    last_seq: &mut u32,
) -> Result<bool, ClientEnd> {
    let mut sent_key = false;
    if let Some(init) = backlog.init {
        let sid = init.stream_id;
        if *last_stream_id != sid {
            send_ws(sender, init_message(&init)).await?;
            *last_stream_id = sid;
            *last_seq = 0;
        }
        let mut started = false;
        for frame in backlog.frames {
            if frame.stream_id != *last_stream_id || frame.seq <= *last_seq {
                continue;
            }
            if !started {
                // A live decoder can only enter the GOP at its leading IDR.
                if !frame.keyframe {
                    continue;
                }
                started = true;
                sent_key = true;
            }
            *last_seq = frame.seq;
            send_ws(sender, binary_message(&frame)).await?;
        }
    }
    Ok(sent_key)
}

async fn handle_client_text(
    state: &Arc<AppState>,
    text: &str,
    reply_tx: Option<&mpsc::Sender<String>>,
    client_id: Option<u64>,
) {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return;
    };
    match v.get("type").and_then(Value::as_str).unwrap_or("") {
        "input" => {
            if let Some(id) = client_id {
                state.record_client_input(id);
            }
            if let Some(geom) = state.capture.geometry_for_input() {
                state.input.handle_message_for_client(&v, &geom, client_id);
            }
        }
        "gamepad_claim" => {
            // Browser requests a controller slot (P1–P4) for one physical/virtual gamepad.
            // `slot: null` asks for automatic assignment; an explicit 1-based slot overrides.
            let Some(id) = client_id else { return };
            let pad = v.get("pad").and_then(Value::as_u64).unwrap_or(0).min(15) as u8;
            let requested = v.get("slot").and_then(Value::as_u64).map(|s| s as u8);
            let label = v.get("label").and_then(Value::as_str).unwrap_or("手柄");
            let current = state.input.gamepad_claim_for(id, pad);
            let reply = match state.input.claim_gamepad_slot(id, pad, requested, label) {
                Ok(slot) => json!({
                    "type": "gamepad_slot",
                    "ok": true,
                    "pad": pad,
                    "slot": slot,
                    "auto": requested.is_none(),
                    "slots": state.input.gamepad_slots_json(),
                }),
                Err(error) => json!({
                    "type": "gamepad_slot",
                    "ok": false,
                    "pad": pad,
                    "slot": current,
                    "error": error,
                    "slots": state.input.gamepad_slots_json(),
                }),
            }
            .to_string();
            if let Some(tx) = reply_tx {
                let _ = tx.try_send(reply);
            }
            state.broadcast_status();
        }
        "gamepad_release" => {
            let Some(id) = client_id else { return };
            let pad = v.get("pad").and_then(Value::as_u64).unwrap_or(0).min(15) as u8;
            if let Some(slot) = state.input.release_gamepad_claim(id, pad) {
                if let Some(tx) = reply_tx {
                    let _ = tx.try_send(
                        json!({
                            "type": "gamepad_released",
                            "ok": true,
                            "pad": pad,
                            "slot": slot,
                            "slots": state.input.gamepad_slots_json(),
                        })
                        .to_string(),
                    );
                }
                state.broadcast_status();
            }
        }
        "config" => {
            let cur = state.capture.config();
            let cfg = config_from_value(&cur, &v);
            state.set_live_config(cfg);
        }
        "ping" => {
            let msg = protocol::pong_message(v.get("t").cloned().unwrap_or(Value::Null)).to_string();
            if let Some(tx) = reply_tx {
                let _ = tx.try_send(msg);
            }
        }
        "focus" => {
            if let Some(geom) = state.capture.geometry_for_input() {
                if let Some(hwnd) = geom.hwnd {
                    winutil::ensure_foreground(hwnd);
                }
            }
        }
        "keyframe" => {
            if let Some(id) = client_id {
                state.record_keyframe_request(id);
            }
            state.capture.request_keyframe();
        }
        "feedback" => {
            // Client-side congestion telemetry (WebCodecs decoder backlog, stale
            // frames, resync bursts). React before kernel TCP buffers overflow.
            if let Some(id) = client_id {
                state.update_client_feedback(id, &v);
            }
            let queue = v.get("queue").and_then(Value::as_u64).unwrap_or(0);
            let age_ms = v.get("ageMs").and_then(Value::as_f64).unwrap_or(-1.0);
            let mode = v.get("mode").and_then(Value::as_str).unwrap_or("");
            let resync = v.get("resync").and_then(Value::as_bool).unwrap_or(false);
            let client_fps = v.get("fps").and_then(Value::as_f64).unwrap_or(0.0);
            let target_fps = state.capture.config().fps as f64;
            let starved_fps = client_fps > 1.0
                && target_fps >= 30.0
                && client_fps < target_fps * 0.62
                && (queue >= 2 || age_ms >= 90.0);
            if resync || queue >= 6 || (mode == "webcodecs" && age_ms >= 120.0) || starved_fps {
                state.capture.note_congestion();
            }
        }
        "client_report" => {
            // The browser's own observation of why its PREVIOUS socket closed (close
            // code, last-receive age, visibility/online state). Sent after reconnecting.
            let Some(session_id) = v.get("session_id").and_then(Value::as_u64) else { return };
            if let Ok(report) = serde_json::from_value::<ClientReport>(v.clone()) {
                state.record_client_report(session_id, report);
            }
        }
        "release_all" => state.input.release_all(),
        "text" => {
            if let Some(text) = v.get("text").and_then(Value::as_str) {
                if !text.is_empty() {
                    if let Some(geom) = state.capture.geometry_for_input() {
                        state.input.handle_text(text, &geom);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Decode a `LUI1` binary input packet once per WebSocket frame and feed it to the
/// batched `SendInput` path. Malformed packets are ignored safely by `InputController`.
fn handle_input_binary(state: &Arc<AppState>, bytes: &[u8], client_id: Option<u64>) {
    if !bytes.starts_with(crate::input::BINARY_MAGIC) {
        return;
    }
    if let Some(id) = client_id {
        state.record_client_input(id);
    }
    if let Some(geom) = state.capture.geometry_for_input() {
        state.input.handle_binary_for_client(bytes, &geom, client_id);
    }
}

/// Dedicated low-latency input WebSocket upgrade.
///
/// Keeping input on its own TCP connection means keyboard / mouse / gamepad packets never
/// queue behind large H.264 frames or audio writes in the main stream socket, and a slow
/// video write can never delay reading input from the browser.
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const WS_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const WS_IDLE_TIMEOUT: Duration = Duration::from_secs(25);

/// Why a WebSocket session ended, recorded in connection history.
#[derive(Clone, Debug)]
struct ClientEnd {
    reason: &'static str,
    detail: String,
    close_code: Option<u16>,
}

impl ClientEnd {
    fn new(reason: &'static str, detail: impl Into<String>) -> Self {
        Self { reason, detail: detail.into(), close_code: None }
    }
    fn with_close(mut self, code: u16) -> Self {
        self.close_code = Some(code);
        self
    }
}

fn describe_error(e: &(dyn std::error::Error + 'static)) -> String {
    let mut s = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        let next = c.to_string();
        if !next.is_empty() && !s.contains(&next) {
            s.push_str(": ");
            s.push_str(&next);
        }
        cur = c.source();
    }
    s
}

fn simple_hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn handshake_end(e: ClientEnd) -> ClientEnd {
    if e.reason == "write_timeout" {
        ClientEnd::new("handshake_timeout", format!("握手阶段发送超时：{}", e.detail))
    } else {
        ClientEnd::new("handshake_error", format!("握手阶段发送失败：{}", e.detail))
    }
}

/// Sends one WebSocket message with a hard deadline. Without this a blocked TCP send
/// (slow Wi-Fi / sleeping laptop / full kernel buffer) hangs the writer forever and the
/// server keeps a dead "online" client while the browser has already given up.
async fn send_ws(sender: &mut SplitSink<WebSocket, Message>, msg: Message) -> Result<(), ClientEnd> {
    match tokio::time::timeout(WS_SEND_TIMEOUT, sender.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(ClientEnd::new("write_error", describe_error(&e))),
        Err(_) => Err(ClientEnd::new(
            "write_timeout",
            format!("发送阻塞超过 {} 秒（链路停滞或接收端无响应）", WS_SEND_TIMEOUT.as_secs()),
        )),
    }
}

async fn input_ws_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &q, addr.ip()) {
        return resp;
    }
    let client_id = q.get("client").and_then(|s| s.parse::<u64>().ok());
    ws.max_message_size(64 * 1024)
        .max_frame_size(64 * 1024)
        .on_upgrade(move |socket| handle_input_socket(socket, state, client_id))
}

async fn handle_input_socket(socket: WebSocket, state: Arc<AppState>, client_id: Option<u64>) {
    enum InputStep {
        Msg(Option<Result<Message, axum::Error>>),
        Ping,
        Check,
        Kicked,
    }
    let mut socket = socket;
    let epoch = state.begin_input_socket(client_id);
    let mut kick_rx = state.kick_tx.subscribe();
    let mut last_activity = tokio::time::Instant::now();
    let mut ping_tick = tokio::time::interval(WS_HEARTBEAT_INTERVAL);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_tick.tick().await;
    let mut check_tick = tokio::time::interval(Duration::from_secs(1));
    check_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    check_tick.tick().await;

    // Protocol-level ping/pong keeps the idle input socket alive through NAT/Wi-Fi
    // idle timers (browsers answer pings in the network stack even in background tabs)
    // and detects half-open sockets that would otherwise linger for minutes.
    let reason: String = loop {
        let step = tokio::select! {
            msg = socket.next() => InputStep::Msg(msg),
            _ = ping_tick.tick() => InputStep::Ping,
            _ = check_tick.tick() => InputStep::Check,
            _ = kick_rx.changed() => InputStep::Kicked,
        };
        match step {
            InputStep::Msg(Some(Ok(Message::Binary(buf)))) => {
                last_activity = tokio::time::Instant::now();
                handle_input_binary(&state, &buf, client_id);
            }
            InputStep::Msg(Some(Ok(Message::Text(text)))) => {
                last_activity = tokio::time::Instant::now();
                handle_client_text(&state, text.as_str(), None, client_id).await;
            }
            InputStep::Msg(Some(Ok(Message::Pong(_)))) => {
                last_activity = tokio::time::Instant::now();
            }
            InputStep::Msg(Some(Ok(Message::Close(_)))) => break "input_client_close".to_string(),
            InputStep::Msg(None) => break "input_connection_lost".to_string(),
            InputStep::Msg(Some(Err(e))) => break format!("input_read_error: {}", describe_error(&e)),
            InputStep::Msg(Some(Ok(_))) => {}
            InputStep::Ping => {
                // Protocol Ping keeps the server's liveness check happy (browsers auto-pong
                // in the network stack); the tiny JSON text right after it is visible to
                // page JS so the browser can also detect a dead input channel.
                let ping_ok = tokio::time::timeout(WS_SEND_TIMEOUT, socket.send(Message::Ping(Vec::new().into())))
                    .await
                    .map(|r| r.is_ok())
                    .unwrap_or(false);
                let keep_ok = ping_ok
                    && tokio::time::timeout(
                        WS_SEND_TIMEOUT,
                        socket.send(Message::Text(json!({"type": "input_keepalive"}).to_string().into())),
                    )
                    .await
                    .map(|r| r.is_ok())
                    .unwrap_or(false);
                if !keep_ok {
                    break "input_write_error".to_string();
                }
            }
            InputStep::Check => {
                if last_activity.elapsed() > WS_IDLE_TIMEOUT {
                    break format!("input_idle_timeout: {} 秒无心跳响应", WS_IDLE_TIMEOUT.as_secs());
                }
            }
            InputStep::Kicked => break "input_kicked".to_string(),
        }
    };
    // Release anything this control channel may have left held. Do not unplug a virtual
    // gamepad here: the browser automatically reconnects the input channel (falling back
    // to the main socket in the meantime), so a brief drop should not reset ViGEm.
    // A stale half-open input socket closing late must NOT release keys held by a newer
    // reconnected input socket: finish_input_socket only returns true for the active one.
    let release = state.finish_input_socket(epoch, client_id, &reason);
    if release {
        state.input.release_all();
    }
}

async fn handle_socket(
    socket: WebSocket,
    state: Arc<AppState>,
    ip: String,
    user_agent: String,
    spectate: bool,
    tab_id: String,
) {
    let client_no = state.clients.fetch_add(1, Ordering::Relaxed) + 1;
    if client_no == 1 {
        winutil::set_stream_keep_awake(true);
    }
    let mut kick_one_rx = state.kick_one_tx.subscribe();
    let mut tab_id = tab_id;
    if tab_id.is_empty() {
        // Non-browser clients (tests, curl scripts) have no tab id; derive a stable
        // pseudo-tab from IP + User-Agent so their reconnects are still grouped.
        tab_id = format!("legacy-{:x}", simple_hash(&format!("{ip}|{user_agent}")));
    }
    let client_id = state.register_client(ip, user_agent, spectate, tab_id);
    state.broadcast_status();

    let (mut sender, mut receiver) = socket.split();
    let mut events_rx = state.events.subscribe();
    // Subscribe before registering the client so no init/frame published concurrently is missed.
    let mut stream_rx = state.capture.subscribe_stream();
    let mut audio_rx = state.audio.subscribe();
    // Per-client audio codec: legacy clients start on PCM until they negotiate Opus (`LMA2`).
    let audio_codec = Arc::new(AtomicU8::new(AUDIO_CODEC_PCM));
    let backlog = state.capture.on_client_connected();
    let mut kick_rx = state.kick_tx.subscribe();
    let (reply_tx, mut reply_rx) = mpsc::channel::<String>(64);

    // Greeting + cached init segment and GOP so the first frame renders immediately.
    let hello = protocol::hello_json_for(&state, Some(client_id)).to_string();
    if let Err(e) = send_ws(&mut sender, Message::Text(hello.into())).await {
        cleanup_client(&state, client_id, handshake_end(e)).await;
        return;
    }
    // Late joiners need the current audio format before the first LMA1/LMA2 packet.
    if let Some(cfg_text) = audio_config_text(&state, AUDIO_CODEC_PCM) {
        if let Err(e) = send_ws(&mut sender, Message::Text(cfg_text.into())).await {
            cleanup_client(&state, client_id, handshake_end(e)).await;
            return;
        }
    }
    let mut last_stream_id: u32 = 0;
    let mut last_seq: u32 = 0;
    // A decoder may only start at an IDR. Live joiners ask the encoder for a fresh IDR
    // and skip stale frames; if no frame arrives promptly (static screen) the cached
    // keyframe-led GOP is replayed so the current screen still renders immediately.
    let mut awaiting_key = true;
    let mut join_wait = false;
    if let Some(init) = backlog.init.as_ref() {
        last_stream_id = init.stream_id;
        if let Err(e) = send_ws(&mut sender, init_message(init)).await {
            cleanup_client(&state, client_id, handshake_end(e)).await;
            return;
        }
        if state.capture.recently_active(Duration::from_millis(250)) {
            state.capture.request_keyframe();
            join_wait = true;
        } else {
            match replay_backlog(&mut sender, backlog, &mut last_stream_id, &mut last_seq).await {
                Ok(sent_key) => awaiting_key = !sent_key,
                Err(e) => {
                    cleanup_client(&state, client_id, handshake_end(e)).await;
                    return;
                }
            }
        }
    }
    if join_wait {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(120);
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            match tokio::time::timeout(deadline - now, stream_rx.recv()).await {
                Ok(Ok(StreamEvent::Init(init))) => {
                    if init.stream_id == last_stream_id && last_stream_id != 0 {
                        continue;
                    }
                    last_stream_id = init.stream_id;
                    last_seq = 0;
                    awaiting_key = true;
                    if let Err(e) = send_ws(&mut sender, init_message(&init)).await {
                        cleanup_client(&state, client_id, handshake_end(e)).await;
                        return;
                    }
                }
                Ok(Ok(StreamEvent::Frame(frame))) => {
                    if last_stream_id == 0 || frame.stream_id != last_stream_id || frame.seq <= last_seq {
                        continue;
                    }
                    if awaiting_key && !frame.keyframe {
                        continue;
                    }
                    awaiting_key = false;
                    last_seq = frame.seq;
                    if let Err(e) = send_ws(&mut sender, binary_message(&frame)).await {
                        cleanup_client(&state, client_id, handshake_end(e)).await;
                        return;
                    }
                    break;
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                    state.capture.note_congestion();
                    state.capture.request_keyframe();
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => break,
                Err(_) => break,
            }
        }
        if awaiting_key {
            let fresh = state.capture.client_backlog();
            match replay_backlog(&mut sender, fresh, &mut last_stream_id, &mut last_seq).await {
                Ok(sent_key) => awaiting_key = !sent_key,
                Err(e) => {
                    cleanup_client(&state, client_id, handshake_end(e)).await;
                    return;
                }
            }
        }
    }

    let writer = async {
        let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
        stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        stats_tick.tick().await;
        let mut heartbeat = tokio::time::interval(WS_HEARTBEAT_INTERVAL);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await;
        let end: ClientEnd = 'writer: loop {
            let next = tokio::select! {
                biased;
                r = reply_rx.recv() => match r {
                    Some(t) => NextOut::Text(t),
                    None => break 'writer ClientEnd::new("writer_event_closed", "回复通道关闭"),
                },
                r = events_rx.recv() => match r {
                    Ok(t) => NextOut::Text(t),
                    Err(broadcast::error::RecvError::Lagged(_)) => NextOut::Text(protocol::status_json(&state).to_string()),
                    Err(broadcast::error::RecvError::Closed) => break 'writer ClientEnd::new("server_shutdown", "事件通道关闭"),
                },
                // Audio is tiny and latency-critical: service it before video even when
                // both are queued, so sound never waits behind a large frame write.
                r = audio_rx.recv() => match r {
                    Ok(crate::audio::AudioEvent::Config(_cfg)) => {
                        if audio_codec.load(Ordering::Relaxed) == AUDIO_CODEC_OPUS && !state.audio.opus_available() {
                            audio_codec.store(AUDIO_CODEC_PCM, Ordering::Relaxed);
                        }
                        match audio_config_text(&state, audio_codec.load(Ordering::Relaxed)) {
                            Some(t) => NextOut::Text(t),
                            None => continue 'writer,
                        }
                    }
                    // Each client only receives the codec it negotiated; the other stream is
                    // skipped without touching the shared broadcast channel.
                    Ok(crate::audio::AudioEvent::Frame(pcm)) => {
                        if audio_codec.load(Ordering::Relaxed) == AUDIO_CODEC_OPUS {
                            continue 'writer;
                        }
                        NextOut::Audio(pcm)
                    }
                    Ok(crate::audio::AudioEvent::Opus(pkt)) => {
                        if audio_codec.load(Ordering::Relaxed) != AUDIO_CODEC_OPUS {
                            continue 'writer;
                        }
                        NextOut::AudioOpus(pkt)
                    }
                    // Dropping stale audio is preferable to stalling the connection.
                    Err(broadcast::error::RecvError::Lagged(_)) => continue 'writer,
                    Err(broadcast::error::RecvError::Closed) => break 'writer ClientEnd::new("server_shutdown", "音频通道关闭"),
                },
                r = stream_rx.recv() => match r {
                    Ok(StreamEvent::Init(init)) => {
                        if init.stream_id == last_stream_id && last_stream_id != 0 {
                            continue 'writer;
                        }
                        last_stream_id = init.stream_id;
                        last_seq = 0;
                        awaiting_key = true;
                        NextOut::Init(init)
                    }
                    Ok(StreamEvent::Frame(frame)) => {
                        if last_stream_id == 0 || frame.stream_id != last_stream_id {
                            continue 'writer;
                        }
                        if frame.seq <= last_seq {
                            continue 'writer;
                        }
                        if awaiting_key {
                            if !frame.keyframe {
                                // Skip stale deltas; a fresh IDR has been requested.
                                continue 'writer;
                            }
                            awaiting_key = false;
                        }
                        last_seq = frame.seq;
                        NextOut::Frame(frame)
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // The TCP link could not drain the live ring: jump straight to a
                        // fresh IDR at the live edge instead of replaying a stale GOP,
                        // and step the adaptive encoder bitrate down.
                        awaiting_key = true;
                        state.capture.note_congestion();
                        state.capture.request_keyframe();
                        continue 'writer;
                    }
                    Err(broadcast::error::RecvError::Closed) => break 'writer ClientEnd::new("server_shutdown", "视频流通道关闭"),
                },
                r = kick_rx.changed() => {
                    if r.is_err() {
                        break 'writer ClientEnd::new("host_shutdown", "主机已断开连接");
                    }
                    NextOut::Kick("主机已断开连接".to_string(), "kick_all")
                },
                r = kick_one_rx.recv() => match r {
                    Ok(id) if id == client_id => NextOut::Kick("你已被主机移出串流".to_string(), "kicked"),
                    Ok(_) => continue 'writer,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue 'writer,
                    Err(broadcast::error::RecvError::Closed) => continue 'writer,
                },
                _ = heartbeat.tick() => NextOut::Ping,
                _ = stats_tick.tick() => NextOut::Text(protocol::stats_json(&state).to_string()),
            };
            let is_frame = matches!(&next, NextOut::Frame(_));
            let is_audio = matches!(&next, NextOut::Audio(_) | NextOut::AudioOpus(_));
            let send_started = tokio::time::Instant::now();
            let (msg, out_bytes) = match next {
                NextOut::Text(t) => {
                    let n = t.len() as u64;
                    (Message::Text(t.into()), n)
                }
                NextOut::Init(init) => {
                    let n = (16 + init.init.len()) as u64;
                    (init_message(&init), n)
                }
                NextOut::Frame(frame) => {
                    let n = (24 + frame.payload.len()) as u64;
                    (binary_message(&frame), n)
                }
                NextOut::Audio(pcm) => {
                    let mut buf = Vec::with_capacity(4 + pcm.len());
                    buf.extend_from_slice(b"LMA1");
                    buf.extend_from_slice(&pcm);
                    let n = buf.len() as u64;
                    (Message::Binary(buf.into()), n)
                }
                NextOut::AudioOpus(pkt) => {
                    let mut buf = Vec::with_capacity(4 + pkt.len());
                    buf.extend_from_slice(b"LMA2");
                    buf.extend_from_slice(&pkt);
                    let n = buf.len() as u64;
                    (Message::Binary(buf.into()), n)
                }
                NextOut::Ping => (Message::Ping(Vec::new().into()), 0),
                NextOut::Kick(message, reason) => {
                    let msg = json!({"type": "notice", "message": message, "fatal": true}).to_string();
                    let _ = send_ws(&mut sender, Message::Text(msg.into())).await;
                    let _ = send_ws(
                        &mut sender,
                        Message::Close(Some(CloseFrame {
                            code: 4001,
                            reason: "kicked".into(),
                        })),
                    )
                    .await;
                    break 'writer ClientEnd::new(reason, message).with_close(4001);
                }
            };
            match send_ws(&mut sender, msg).await {
                Ok(()) => {
                    if is_frame || is_audio {
                        state.record_client_output(client_id, is_frame, out_bytes);
                    }
                    // A video write that stalls against TCP backpressure is the early warning
                    // of bufferbloat: step the target bitrate down before the ring overflows.
                    if is_frame && send_started.elapsed() > Duration::from_millis(30) {
                        tracing::info!(
                            "video write stalled {} ms: stepping adaptive bitrate down",
                            send_started.elapsed().as_millis()
                        );
                        state.capture.note_congestion();
                    }
                }
                Err(e) => break 'writer e,
            }
        };
        end
    };

    let reader = async {
        enum ReadStep {
            Msg(Option<Result<Message, axum::Error>>),
            Tick,
        }
        let mut last_activity = tokio::time::Instant::now();
        let mut check_tick = tokio::time::interval(Duration::from_secs(1));
        check_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        check_tick.tick().await;
        loop {
            let step = tokio::select! {
                msg = receiver.next() => ReadStep::Msg(msg),
                _ = check_tick.tick() => ReadStep::Tick,
            };
            match step {
                ReadStep::Tick => {
                    if last_activity.elapsed() > WS_IDLE_TIMEOUT {
                        return ClientEnd::new(
                            "idle_timeout",
                            format!("{} 秒未收到心跳响应（半开连接）", WS_IDLE_TIMEOUT.as_secs()),
                        );
                    }
                }
                ReadStep::Msg(Some(Ok(msg))) => {
                    last_activity = tokio::time::Instant::now();
                    state.mark_client_activity(client_id);
                    match msg {
                        Message::Text(text) => {
                            let mut handled_codec = false;
                            if let Ok(v) = serde_json::from_str::<Value>(text.as_str()) {
                                if v.get("type").and_then(Value::as_str) == Some("audio_codec") {
                                    let want = v.get("codec").and_then(Value::as_str).unwrap_or("pcm");
                                    let want_opus = want.eq_ignore_ascii_case("opus") && state.audio.opus_available();
                                    let sel = if want_opus { AUDIO_CODEC_OPUS } else { AUDIO_CODEC_PCM };
                                    audio_codec.store(sel, Ordering::Relaxed);
                                    if let Some(cfg_text) = audio_config_text(&state, sel) {
                                        let _ = reply_tx.try_send(cfg_text);
                                    }
                                    handled_codec = true;
                                }
                            }
                            if handled_codec {
                                // Per-client codec negotiation is allowed for spectators too;
                                // it only changes which audio packets this socket receives.
                            } else if spectate {
                                // Spectators are read-only: only keepalive / keyframe requests are honoured.
                                if let Ok(v) = serde_json::from_str::<Value>(text.as_str()) {
                                    match v.get("type").and_then(Value::as_str).unwrap_or("") {
                                        "ping" => {
                                            let msg = protocol::pong_message(v.get("t").cloned().unwrap_or(Value::Null)).to_string();
                                            let _ = reply_tx.try_send(msg);
                                        }
                                        "keyframe" => {
                                            state.record_keyframe_request(client_id);
                                            state.capture.request_keyframe();
                                        }
                                        _ => {}
                                    }
                                }
                            } else {
                                handle_client_text(&state, text.as_str(), Some(&reply_tx), Some(client_id)).await;
                            }
                        }
                        // Binary input packets are mainly used on the dedicated `/api/input`
                        // channel, but accepting `LUI1` here keeps the main socket a complete
                        // fallback (and lets single-socket clients batch input too).
                        Message::Binary(buf) => {
                            if !spectate {
                                handle_input_binary(&state, &buf, Some(client_id));
                            }
                        }
                        Message::Close(frame) => {
                            let code = frame.as_ref().map(|f| f.code);
                            let reason = frame.as_ref().map(|f| f.reason.to_string()).unwrap_or_default();
                            let detail = if reason.is_empty() {
                                "浏览器发送关闭帧".to_string()
                            } else {
                                format!("浏览器关闭：{reason}")
                            };
                            return ClientEnd { reason: "client_close", detail, close_code: code };
                        }
                        // Pong replies from our protocol-level heartbeat keep liveness fresh.
                        _ => {}
                    }
                }
                ReadStep::Msg(Some(Err(e))) => {
                    return ClientEnd::new("read_error", describe_error(&e));
                }
                ReadStep::Msg(None) => {
                    return ClientEnd::new(
                        "connection_lost",
                        "浏览器未发送关闭帧即断开（网络中断、Wi-Fi 漫游或设备休眠）",
                    );
                }
            }
        }
    };

    let mut writer = Box::pin(writer);
    let mut reader = Box::pin(reader);
    let end = tokio::select! {
        end = &mut writer => end,
        end = &mut reader => end,
    };
    drop(writer);
    drop(reader);
    cleanup_client(&state, client_id, end).await;
    tracing::debug!("stream client #{client_no} finished");
}

async fn cleanup_client(state: &Arc<AppState>, client_id: u64, end: ClientEnd) {
    let end_reason = end.reason;
    state.capture.on_client_disconnected();
    let _ = state.finish_client(client_id, end.reason, end.detail, end.close_code);
    let prev = state.clients.fetch_sub(1, Ordering::Relaxed);
    if prev <= 1 {
        state.clients.store(0, Ordering::Relaxed);
        winutil::set_stream_keep_awake(false);
    }
    // Release only this session's controller slots; other players keep their gamepads.
    state.input.on_client_disconnect_for(client_id);
    // Pause the running game when the last controlling (non-spectator) client is gone.
    state.on_client_disconnected_for_pause(&end_reason);
    state.broadcast_status();
}

// ----------------------------------------------------------------------
// Backend thread
// ----------------------------------------------------------------------

async fn bind_with_fallback(requested: u16) -> Result<(TcpListener, u16), String> {
    if requested == 0 {
        let listener = TcpListener::bind(("0.0.0.0", 0))
            .await
            .map_err(|e| format!("绑定随机端口失败：{e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        return Ok((listener, port));
    }
    for offset in 0..20u16 {
        let port = requested.saturating_add(offset);
        if port == 0 {
            continue;
        }
        match TcpListener::bind(("0.0.0.0", port)).await {
            Ok(listener) => return Ok((listener, port)),
            Err(_) => continue,
        }
    }
    Err(format!("端口 {} 及后续 19 个端口均被占用，请修改端口设置", requested))
}

/// Start the HTTP/WebSocket backend on its own thread + Tokio runtime.
/// `ready_tx` receives the actual bound port (or an error message).
pub fn spawn_backend(state: Arc<AppState>, requested_port: u16, ready_tx: std::sync::mpsc::Sender<Result<u16, String>>) {
    let _ = std::thread::Builder::new()
        .name("luma-backend".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .thread_name("luma-tokio")
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("创建异步运行时失败：{e}")));
                    return;
                }
            };
            rt.block_on(async move {
                let (listener, port) = match bind_with_fallback(requested_port).await {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                {
                    let mut srv = state.server.write();
                    srv.port = port;
                    srv.lan_ips = winutil::lan_ips();
                }
                let _ = ready_tx.send(Ok(port));
                tracing::info!("LumaPlay LAN server listening on 0.0.0.0:{port}");

                let house_state = state.clone();
                tokio::spawn(async move {
                    let mut iv = tokio::time::interval(Duration::from_millis(400));
                    loop {
                        iv.tick().await;
                        house_state.input.housekeeping();
                    }
                });

                // Forward Xbox controller rumble notifications to browsers.
                let rumble_state = state.clone();
                tokio::spawn(async move {
                    let mut rx = rumble_state.input.subscribe_rumble();
                    loop {
                        match rx.recv().await {
                            Ok(r) => {
                                let msg = json!({
                                    "type": "rumble",
                                    "slot": r.slot,
                                    "left": (r.left * 1000.0).round() / 1000.0,
                                    "right": (r.right * 1000.0).round() / 1000.0,
                                })
                                .to_string();
                                let _ = rumble_state.events.send(msg);
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                });

                let app = router(state.clone());
                // Disable Nagle so WebSocket frame bursts go out immediately (lower latency and
                // higher sustained throughput on LAN).
                let listener = listener.tap_io(|stream| {
                    if let Err(e) = stream.set_nodelay(true) {
                        tracing::debug!("failed to set TCP_NODELAY: {e}");
                    }
                });
                let serve = axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                );
                if let Err(e) = serve.await {
                    tracing::error!("HTTP server stopped: {e}");
                }
            });
        });
}
#[cfg(test)]
mod tests {
    use super::{config_from_value, parse_byte_range};
    use crate::models::{EncoderConfig, EncoderPreference};

    #[test]
    fn config_patch_accepts_encoder_preference_and_ignores_unknown() {
        let base = EncoderConfig::default();
        assert_eq!(base.encoder, EncoderPreference::Auto);
        let next = config_from_value(&base, &serde_json::json!({"encoder": "nvenc"}));
        assert_eq!(next.encoder, EncoderPreference::Nvenc);
        let amf = config_from_value(&next, &serde_json::json!({"encoder": "AMF"}));
        assert_eq!(amf.encoder, EncoderPreference::Amf);
        let compat = config_from_value(&amf, &serde_json::json!({"encoder": "software"}));
        assert_eq!(compat.encoder, EncoderPreference::Mft);
        let unknown = config_from_value(&compat, &serde_json::json!({"encoder": "vulkan"}));
        assert_eq!(unknown.encoder, EncoderPreference::Mft);
        let unchanged = config_from_value(&unknown, &serde_json::json!({"fps": 120}));
        assert_eq!(unchanged.fps, 120);
        assert_eq!(unchanged.encoder, EncoderPreference::Mft);
    }

    #[test]
    fn byte_range_parsing_handles_open_suffix_and_invalid_ranges() {
        assert_eq!(parse_byte_range("bytes=0-99", 1000), Ok((0, 99)));
        assert_eq!(parse_byte_range("bytes=500-", 1000), Ok((500, 999)));
        assert_eq!(parse_byte_range("bytes=-120", 1000), Ok((880, 999)));
        assert_eq!(parse_byte_range("bytes=900-5000", 1000), Ok((900, 999)));
        assert_eq!(parse_byte_range("bytes=0-0, 5-10", 1000), Ok((0, 0)));
        assert!(parse_byte_range("bytes=1000-", 1000).is_err());
        assert!(parse_byte_range("bytes=20-10", 1000).is_err());
        assert!(parse_byte_range("bytes=-0", 1000).is_err());
        assert!(parse_byte_range("items=0-10", 1000).is_err());
        assert!(parse_byte_range("bytes=0-10", 0).is_err());
    }
}
