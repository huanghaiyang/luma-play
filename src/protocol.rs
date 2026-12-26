//! JSON messages shared between the Rust host and the browser client.

use serde_json::{json, Value};

use crate::app::AppState;
use crate::capture::timestamp_ms;
use crate::models::{EncoderConfig, APP_VERSION, PROTOCOL_VERSION};

pub fn config_json(cfg: &EncoderConfig) -> Value {
    json!({
        "fps": cfg.fps,
        "max_width": cfg.max_width,
        "quality": cfg.quality,
        "auto_bitrate": cfg.auto_bitrate,
        "encoder": cfg.encoder.as_str(),
    })
}

pub fn target_json(state: &AppState) -> Value {
    if let Some(g) = state.capture.geometry_for_input() {
        json!({
            "kind": if g.hwnd.is_some() { "window" } else { "monitor" },
            "label": g.label,
            "width": g.rect.width,
            "height": g.rect.height,
        })
    } else {
        Value::Null
    }
}

pub fn gamepad_json(state: &AppState) -> Value {
    let backend = state.input.backend();
    json!({
        "backend": backend.as_str(),
        "label": backend.label(),
        "reason": state.input.backend_reason(),
        "vigem_available": backend == crate::models::GamepadBackend::Vigem,
        "max_slots": crate::input::MAX_GAMEPAD_SLOTS,
    })
}

pub fn status_json(state: &AppState) -> Value {
    let cfg = state.capture.config();
    let running = state.running.read().clone();
    json!({
        "type": "status",
        "host": state.server.read().hostname,
        "version": APP_VERSION,
        "protocol": PROTOCOL_VERSION,
        "clients": state.clients.load(std::sync::atomic::Ordering::Relaxed),
        "capture": value_or_null(state.capture.snapshot_json()),
        "target": target_json(state),
        "config": config_json(&cfg),
        "gamepad": gamepad_json(state),
        "gamepad_slots": state.input.gamepad_slots_json(),
        "audio": state.audio.status_json(),
        "running": running,
        "pause": state.pause_json(),
        "server_time": timestamp_ms(),
    })
}

pub fn hello_json(state: &AppState) -> Value {
    hello_json_for(state, None)
}

/// Hello payload for a concrete stream session. `/api/connect` has no session yet (None);
/// `/api/ws` passes the registered client id so browsers can bind input sockets to it and
/// report their own close observations for connection history.
pub fn hello_json_for(state: &AppState, client_id: Option<u64>) -> Value {
    let mut v = status_json(state);
    if let Some(obj) = v.as_object_mut() {
        obj.insert("type".to_string(), json!("hello"));
        obj.insert(
            "message".to_string(),
            json!("Connected. Input events are injected on the Windows host."),
        );
        if let Some(id) = client_id {
            obj.insert("client_id".to_string(), json!(id));
        }
    }
    v
}

pub fn stats_json(state: &AppState) -> Value {
    let cfg = state.capture.config();
    json!({
        "type": "stats",
        "clients": state.clients.load(std::sync::atomic::Ordering::Relaxed),
        "capture": value_or_null(state.capture.snapshot_json()),
        "config": config_json(&cfg),
        "gamepad_slots": state.input.gamepad_slots_json(),
        "audio": state.audio.status_json(),
        "pause": state.pause_json(),
        "server_time": timestamp_ms(),
    })
}

pub fn config_message(cfg: &EncoderConfig) -> Value {
    json!({
        "type": "config",
        "config": config_json(cfg),
    })
}

pub fn pong_message(t: Value) -> Value {
    json!({
        "type": "pong",
        "t": t,
        "server_time": timestamp_ms(),
    })
}

fn value_or_null(v: Value) -> Value {
    v
}