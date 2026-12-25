//! Stream recording + instant replay.
//!
//! A background thread mirrors the live H.264 init segment and encoded fMP4 fragments
//! into a 30 second ring buffer and optionally writes them to disk. Because the host
//! already emits one self-contained `moof`+`mdat` fragment per access unit, a replay is
//! simply the current init segment followed by fragments starting at the newest keyframe.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::capture::{EncodedFrame, StreamEvent, StreamInit};

const RING_SECONDS: u64 = 30;

enum Cmd {
    Start,
    Stop,
    SaveReplay,
    Shutdown,
}

struct RingEntry {
    at: Instant,
    frame: Arc<EncodedFrame>,
}

struct ActiveRecording {
    file: File,
    name: String,
    started: Instant,
    bytes: u64,
    frames: u64,
}

struct State {
    dir: PathBuf,
    want_record: bool,
    active: Option<ActiveRecording>,
    init: Option<Arc<StreamInit>>,
    ring: VecDeque<RingEntry>,
    last_saved: Option<String>,
    last_error: Option<String>,
    last_emit: Instant,
}

impl State {
    fn recording(&self) -> bool {
        self.want_record || self.active.is_some()
    }

    fn status_json(&self) -> Value {
        let (duration_ms, bytes, frames) = match &self.active {
            Some(a) => (a.started.elapsed().as_millis() as u64, a.bytes, a.frames),
            None => (0, 0, 0),
        };
        let ring_span_ms = match (self.ring.front(), self.ring.back()) {
            (Some(a), Some(b)) => b.at.duration_since(a.at).as_millis() as u64,
            _ => 0,
        };
        let ring_bytes: u64 = self.ring.iter().map(|e| e.frame.payload.len() as u64).sum();
        json!({
            "recording": self.recording(),
            "preparing": self.want_record && self.active.is_none(),
            "duration_ms": duration_ms,
            "bytes": bytes,
            "frames": frames,
            "replay_ms": ring_span_ms,
            "replay_bytes": ring_bytes,
            "last_saved": self.last_saved,
            "last_error": self.last_error,
            "ring_seconds": RING_SECONDS,
        })
    }

    fn emit(&self, events: &broadcast::Sender<String>) {
        let msg = json!({ "type": "recording", "recording": self.status_json() }).to_string();
        let _ = events.send(msg);
    }

    fn finish_active(&mut self) -> Option<String> {
        if let Some(active) = self.active.take() {
            let _ = active.file.sync_data();
            self.last_saved = Some(active.name.clone());
            return Some(active.name);
        }
        None
    }

    fn start_file(&mut self, init: &StreamInit, frame: &EncodedFrame) -> Result<(), String> {
        let _ = std::fs::create_dir_all(&self.dir);
        let name = format!("recording_{}.mp4", frame.ts_ms);
        let path = self.dir.join(&name);
        let mut file = File::create(&path).map_err(|e| format!("创建录制文件失败：{e}"))?;
        file.write_all(&init.init).map_err(|e| format!("写入初始化段失败：{e}"))?;
        file.write_all(&frame.payload).map_err(|e| format!("写入视频帧失败：{e}"))?;
        self.active = Some(ActiveRecording {
            file,
            name,
            started: Instant::now(),
            bytes: (init.init.len() + frame.payload.len()) as u64,
            frames: 1,
        });
        Ok(())
    }

    fn ingest(&mut self, ev: StreamEvent) {
        match ev {
            StreamEvent::Init(init) => {
                // New encoder session: old ring belongs to a different SPS/PPS timeline.
                self.ring.clear();
                self.init = Some(init);
                if self.active.is_some() {
                    self.finish_active();
                }
            }
            StreamEvent::Frame(frame) => {
                if self.init.is_none() {
                    return;
                }
                let now = Instant::now();
                if self.want_record && self.active.is_none() && frame.keyframe {
                    if let Some(init) = self.init.clone() {
                        if let Err(e) = self.start_file(&init, &frame) {
                            self.last_error = Some(e);
                            self.want_record = false;
                        }
                    }
                }
                if let Some(active) = self.active.as_mut() {
                    if let Err(e) = active.file.write_all(&frame.payload) {
                        self.last_error = Some(format!("写入录制文件失败：{e}"));
                        self.finish_active();
                        self.want_record = false;
                    } else {
                        active.bytes += frame.payload.len() as u64;
                        active.frames += 1;
                    }
                }
                self.ring.push_back(RingEntry { at: now, frame });
                let max_age = Duration::from_secs(RING_SECONDS);
                while self.ring.front().map(|e| now.duration_since(e.at) > max_age).unwrap_or(false) {
                    self.ring.pop_front();
                }
            }
        }
    }
}

pub struct Recorder {
    state: Arc<Mutex<State>>,
    cmd_tx: Mutex<Option<Sender<Cmd>>>,
    events: broadcast::Sender<String>,
}

impl Recorder {
    pub fn start(dir: PathBuf, events: broadcast::Sender<String>, mut rx: broadcast::Receiver<StreamEvent>) -> Arc<Self> {
        let _ = std::fs::create_dir_all(&dir);
        let state = Arc::new(Mutex::new(State {
            dir,
            want_record: false,
            active: None,
            init: None,
            ring: VecDeque::new(),
            last_saved: None,
            last_error: None,
            last_emit: Instant::now(),
        }));
        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
        let thread_state = state.clone();
        let thread_events = events.clone();
        let _ = std::thread::Builder::new()
            .name("luma-recorder".to_string())
            .spawn(move || {
                loop {
                    let mut shutdown = false;
                    match cmd_rx.recv_timeout(Duration::from_millis(12)) {
                        Ok(Cmd::Start) => {
                            let mut st = thread_state.lock();
                            if st.want_record || st.active.is_some() {
                                // Already recording; just refresh status.
                            } else {
                                st.want_record = true;
                                st.last_error = None;
                            }
                            st.emit(&thread_events);
                        }
                        Ok(Cmd::Stop) => {
                            let mut st = thread_state.lock();
                            st.want_record = false;
                            st.finish_active();
                            st.emit(&thread_events);
                        }
                        Ok(Cmd::SaveReplay) => {
                            let result = save_replay_locked(&mut thread_state.lock());
                            let mut st = thread_state.lock();
                            match result {
                                Ok(name) => {
                                    st.last_saved = Some(name);
                                    st.last_error = None;
                                }
                                Err(e) => st.last_error = Some(e),
                            }
                            st.emit(&thread_events);
                        }
                        Ok(Cmd::Shutdown) => shutdown = true,
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => shutdown = true,
                    }
                    // Drain all pending stream events.
                    loop {
                        match rx.try_recv() {
                            Ok(ev) => thread_state.lock().ingest(ev),
                            Err(broadcast::error::TryRecvError::Empty) => break,
                            Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                                let mut st = thread_state.lock();
                                st.ring.clear();
                                if st.active.is_some() {
                                    st.finish_active();
                                    st.last_error = Some(format!("录制丢帧过多（跳过 {skipped} 帧），已自动保存分段"));
                                }
                                st.emit(&thread_events);
                            }
                            Err(broadcast::error::TryRecvError::Closed) => {
                                shutdown = true;
                                break;
                            }
                        }
                    }
                    {
                        let mut st = thread_state.lock();
                        if st.last_emit.elapsed() >= Duration::from_millis(500) {
                            st.last_emit = Instant::now();
                            if st.recording() || !st.ring.is_empty() {
                                st.emit(&thread_events);
                            }
                        }
                    }
                    if shutdown {
                        let mut st = thread_state.lock();
                        st.want_record = false;
                        st.finish_active();
                        break;
                    }
                }
            });
        Arc::new(Self {
            state,
            cmd_tx: Mutex::new(Some(cmd_tx)),
            events,
        })
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = self.cmd_tx.lock().as_ref() {
            let _ = tx.send(cmd);
        }
    }

    pub fn start_recording(&self) -> Result<Value, String> {
        let mut st = self.state.lock();
        if st.want_record || st.active.is_some() {
            return Err("已经在录制中".to_string());
        }
        if st.init.is_none() {
            return Err("主机还没有可录制的画面".to_string());
        }
        st.last_error = None;
        st.want_record = true;
        let status = st.status_json();
        st.emit(&self.events);
        Ok(status)
    }

    pub fn stop_recording(&self) -> Result<Value, String> {
        let mut st = self.state.lock();
        if !st.want_record && st.active.is_none() {
            return Err("当前没有进行中的录制".to_string());
        }
        st.want_record = false;
        st.finish_active();
        let status = st.status_json();
        st.emit(&self.events);
        Ok(status)
    }

    /// Save the last ≤30 s (starting at the newest keyframe) to a file.
    pub fn save_replay(&self) -> Result<String, String> {
        let mut st = self.state.lock();
        let result = save_replay_locked(&mut st);
        match &result {
            Ok(name) => {
                st.last_saved = Some(name.clone());
                st.last_error = None;
            }
            Err(e) => st.last_error = Some(e.clone()),
        }
        let status = st.status_json();
        st.emit(&self.events);
        drop(st);
        result
    }

    /// Public wrapper so the HTTP layer gets an immediate, accurate file name.
    pub fn request_replay(&self) -> Result<String, String> {
        self.save_replay()
    }

    pub fn status_json(&self) -> Value {
        self.state.lock().status_json()
    }

    pub fn list_recordings(&self) -> Vec<Value> {
        let dir = self.state.lock().dir.clone();
        list_dir(&dir)
    }

    pub fn recordings_dir(&self) -> PathBuf {
        self.state.lock().dir.clone()
    }

    pub fn file_path(&self, name: &str) -> Option<PathBuf> {
        if !is_safe_name(name) {
            return None;
        }
        Some(self.recordings_dir().join(name))
    }

    pub fn delete_recording(&self, name: &str) -> Result<(), String> {
        if !is_safe_name(name) {
            return Err("无效的文件名".to_string());
        }
        let path = self.recordings_dir().join(name);
        if !path.is_file() {
            return Err("录制文件不存在".to_string());
        }
        std::fs::remove_file(&path).map_err(|e| format!("删除失败：{e}"))?;
        Ok(())
    }

    pub fn shutdown(&self) {
        self.send(Cmd::Shutdown);
    }
}

fn is_safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 96
        && name.ends_with(".mp4")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
        && !name.contains("..")
}

fn save_replay_locked(st: &mut State) -> Result<String, String> {
    let init = st.init.clone().ok_or_else(|| "暂时没有可回放的画面".to_string())?;
    let skip = st
        .ring
        .iter()
        .rposition(|e| e.frame.keyframe)
        .ok_or_else(|| "缓冲区里还没有关键帧".to_string())?;
    let _ = std::fs::create_dir_all(&st.dir);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let name = format!("replay_{ts}.mp4");
    let path = st.dir.join(&name);
    let mut file = File::create(&path).map_err(|e| format!("创建回放文件失败：{e}"))?;
    file.write_all(&init.init).map_err(|e| format!("写入初始化段失败：{e}"))?;
    let mut frames = 0usize;
    for entry in st.ring.iter().skip(skip) {
        file.write_all(&entry.frame.payload).map_err(|e| format!("写入回放数据失败：{e}"))?;
        frames += 1;
    }
    let _ = file.sync_data();
    if frames == 0 {
        return Err("缓冲区里还没有视频帧".to_string());
    }
    Ok(name)
}

fn list_dir(dir: &Path) -> Vec<Value> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()).map(|s| s.to_string()) else {
            continue;
        };
        if !is_safe_name(&name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        out.push(json!({
            "name": name,
            "bytes": meta.len(),
            "modified_ms": modified_ms,
            "url": format!("/api/recordings/{name}"),
        }));
    }
    out.sort_by(|a, b| b["modified_ms"].as_u64().cmp(&a["modified_ms"].as_u64()));
    out
}