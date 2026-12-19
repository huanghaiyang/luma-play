//! Embedded HTTP + WebSocket server. Serves the browser client and the LAN API.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path as AxPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::serve::ListenerExt;
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};

use crate::app::{AppState, AuthError};
use crate::capture::EncodedFrame;
use crate::models::{CaptureTarget, EncoderConfig};
use crate::protocol;
use crate::winutil;

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const STYLE_CSS: &str = include_str!("../web/style.css");
const FAVICON_SVG: &str = include_str!("../web/favicon.svg");

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/assets/app.js", get(app_js))
        .route("/assets/style.css", get(style_css))
        .route("/favicon.svg", get(favicon))
        .route("/api/connect", get(api_connect))
        .route("/api/status", get(api_status))
        .route("/api/games", get(api_games).post(api_add_game))
        .route("/api/games/{id}", patch(api_update_game).delete(api_delete_game))
        .route("/api/games/{id}/launch", post(api_launch_game))
        .route("/api/games/{id}/stop", post(api_stop_game))
        .route("/api/target", post(api_set_target))
        .route("/api/config", post(api_set_config))
        .route("/api/capture", post(api_set_capture))
        .route("/api/clients/disconnect", post(api_kick_clients))
        .route("/api/ws", get(ws_handler))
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
async fn style_css() -> Response {
    asset_response(STYLE_CSS, "text/css; charset=utf-8")
}
async fn favicon() -> Response {
    let mut resp = ([(header::CONTENT_TYPE, "image/svg+xml")], FAVICON_SVG).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600"));
    resp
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
                "backend": m.backend.as_str(),
            }),
        );
    }
    Json(v).into_response()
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
    ws.max_message_size(4 * 1024 * 1024)
        .max_frame_size(4 * 1024 * 1024)
        .on_upgrade(move |socket| handle_socket(socket, state))
}

fn binary_message(frame: &EncodedFrame) -> Message {
    // Header (24 bytes, little endian):
    //   magic "LMF2" | seq u32 | width u16 | height u16 | ts_ms u64 | tile_count u16 | reserved u16
    // Followed by `tile_count` descriptors (8 bytes each):
    //   y u16 | height u16 | jpeg_len u32
    // Followed by the concatenated JPEG bitstreams (one complete JPEG per strip).
    let table_len = frame.tiles.len() * 8;
    let payload_len: usize = frame.tiles.iter().map(|t| t.data.len()).sum();
    let mut buf = Vec::with_capacity(24 + table_len + payload_len);
    buf.extend_from_slice(b"LMF2");
    buf.extend_from_slice(&(frame.seq as u32).to_le_bytes());
    buf.extend_from_slice(&frame.width.to_le_bytes());
    buf.extend_from_slice(&frame.height.to_le_bytes());
    buf.extend_from_slice(&frame.ts_ms.to_le_bytes());
    buf.extend_from_slice(&(frame.tiles.len() as u16).to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    for tile in &frame.tiles {
        buf.extend_from_slice(&tile.y.to_le_bytes());
        buf.extend_from_slice(&tile.height.to_le_bytes());
        buf.extend_from_slice(&(tile.data.len() as u32).to_le_bytes());
    }
    for tile in &frame.tiles {
        buf.extend_from_slice(&tile.data);
    }
    Message::Binary(buf.into())
}

enum NextOut {
    Text(String),
    Frame,
    Kick,
}

async fn handle_client_text(state: &Arc<AppState>, text: &str, reply_tx: &mpsc::Sender<String>) {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return;
    };
    match v.get("type").and_then(Value::as_str).unwrap_or("") {
        "input" => {
            if let Some(geom) = state.capture.geometry_for_input() {
                state.input.handle_message(&v, &geom);
            }
        }
        "config" => {
            let cur = state.capture.config();
            let cfg = config_from_value(&cur, &v);
            state.set_live_config(cfg);
        }
        "ping" => {
            let msg = protocol::pong_message(v.get("t").cloned().unwrap_or(Value::Null)).to_string();
            let _ = reply_tx.try_send(msg);
        }
        "focus" => {
            if let Some(geom) = state.capture.geometry_for_input() {
                if let Some(hwnd) = geom.hwnd {
                    winutil::ensure_foreground(hwnd);
                }
            }
        }
        "release_all" => state.input.release_all(),
        _ => {}
    }
}

async fn handle_socket(socket: WebSocket, state: Arc<AppState>) {
    let initial = state.capture.on_client_connected();
    let client_no = state.clients.fetch_add(1, Ordering::Relaxed) + 1;
    state.broadcast_status();

    let (mut sender, mut receiver) = socket.split();
    let mut events_rx = state.events.subscribe();
    let mut frame_rx = state.capture.subscribe_frames();
    let mut kick_rx = state.kick_tx.subscribe();
    let (reply_tx, mut reply_rx) = mpsc::channel::<String>(64);

    // Greeting + first frame (if one is already cached).
    let hello = protocol::hello_json(&state).to_string();
    if sender.send(Message::Text(hello.into())).await.is_err() {
        cleanup_client(&state).await;
        return;
    }
    if let Some(frame) = initial.or_else(|| state.capture.latest_frame()) {
        if sender.send(binary_message(&frame)).await.is_err() {
            cleanup_client(&state).await;
            return;
        }
    }

    let writer = async {
        let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
        stats_tick.tick().await;
        loop {
            let next = tokio::select! {
                biased;
                r = reply_rx.recv() => match r {
                    Some(t) => NextOut::Text(t),
                    None => break,
                },
                r = events_rx.recv() => match r {
                    Ok(t) => NextOut::Text(t),
                    Err(broadcast::error::RecvError::Lagged(_)) => NextOut::Text(protocol::status_json(&state).to_string()),
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                r = frame_rx.changed() => {
                    if r.is_err() { break; }
                    NextOut::Frame
                },
                r = kick_rx.changed() => {
                    if r.is_err() { break; }
                    NextOut::Kick
                },
                _ = stats_tick.tick() => NextOut::Text(protocol::stats_json(&state).to_string()),
            };
            let ok = match next {
                NextOut::Text(t) => sender.send(Message::Text(t.into())).await.is_ok(),
                NextOut::Frame => match state.capture.latest_frame() {
                    Some(frame) => sender.send(binary_message(&frame)).await.is_ok(),
                    None => true,
                },
                NextOut::Kick => {
                    let msg = json!({"type": "notice", "message": "主机已断开连接", "fatal": true}).to_string();
                    let _ = sender.send(Message::Text(msg.into())).await;
                    let _ = sender
                        .send(Message::Close(Some(CloseFrame {
                            code: 4001,
                            reason: "kicked".into(),
                        })))
                        .await;
                    false
                }
            };
            if !ok {
                break;
            }
        }
    };

    let reader = async {
        while let Some(msg) = receiver.next().await {
            match msg {
                Ok(Message::Text(text)) => handle_client_text(&state, text.as_str(), &reply_tx).await,
                Ok(Message::Close(_)) => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
    };

    tokio::select! {
        _ = writer => {},
        _ = reader => {},
    }

    cleanup_client(&state).await;
    tracing::debug!("stream client #{client_no} disconnected");
}

async fn cleanup_client(state: &Arc<AppState>) {
    state.capture.on_client_disconnected();
    let prev = state.clients.fetch_sub(1, Ordering::Relaxed);
    if prev <= 1 {
        state.clients.store(0, Ordering::Relaxed);
    }
    state.input.on_client_disconnect();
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