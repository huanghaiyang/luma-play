//! Host audio capture for browser streaming.
//!
//! Historically LumaPlay captured the default render endpoint with shared WASAPI
//! loopback. That path is **post-mute**: when Windows mutes the default speakers (or the
//! endpoint volume is 0), every captured sample is zero even though the game is rendering
//! audio. Browsers therefore received a stream of silence.
//!
//! On Windows 10 2004+ we instead capture **per-process loopback** (`VAD\Process_Loopback`)
//! for every process that owns an audio session. Windows mixes the process tree *before*
//! the endpoint mute/volume stage, so:
//!   * audio reaches the browser even when the host PC is muted / volume 0;
//!   * browser volume stays completely independent from Windows volume;
//!   * each process is an independently adjustable stem (gain / mute), and all stems are
//!     mixed into one 48 kHz stereo s16le stream (`LMA1`) for the browser AudioWorklet.
//!
//! If process loopback is unavailable (older Windows builds) we transparently fall back to
//! the endpoint loopback capture, which also keeps the code path tested on older hosts.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::num::NonZeroU32;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use opus1::{Application, Bitrate, Channels, OpusEncoder, SampleRate};
use parking_lot::RwLock;
use serde_json::{json, Value};
use tokio::sync::broadcast;

use windows::core::{implement, Interface, Ref, GUID, HRESULT};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eConsole, eRender, ActivateAudioInterfaceAsync, AudioSessionStateExpired,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
    IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemAlloc, CoTaskMemFree, CoUninitialize, BLOB,
    CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;

const PROCESS_SAMPLE_RATE: u32 = 48_000;
const PROCESS_CHANNELS: u16 = 2;
const PROCESS_FRAME_BYTES: usize = 4; // stereo i16
const MIX_FRAMES_PER_TICK: usize = 480; // 10 ms @ 48 kHz
const TICK_MS: u64 = 10;
const SESSION_REFRESH: Duration = Duration::from_millis(400);
const MAX_QUEUE_FRAMES: usize = 2_400; // 50 ms; oldest frames are dropped to bound latency
const MAX_SOURCES: usize = 16;
const MAX_GAIN: f32 = 2.0;
/// Opus compression for browsers that support WebCodecs `AudioDecoder`.
const OPUS_BITRATE_BPS: u32 = 96_000;
const OPUS_FRAME_MS: u64 = 10;
const OPUS_MAX_PACKET_BYTES: usize = 4000;

/// Minimal RAII wrapper for a Win32 HANDLE.
struct HandleGuard(HANDLE);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_u128(0x0000_0001_0000_0010_8000_00aa00389b71);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x0000_0003_0000_0010_8000_00aa00389b71);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioConfig {
    pub sample_rate: u32,
    pub channels: u16,
}

impl AudioConfig {
    pub fn to_json(&self) -> Value {
        json!({
            "type": "audio_config",
            "sample_rate": self.sample_rate,
            "channels": self.channels,
            "format": "s16le",
        })
    }

    /// Per-client configuration: `codec` is either `"pcm"` (`LMA1`) or `"opus"` (`LMA2`,
    /// 10 ms stereo packets decoded by WebCodecs `AudioDecoder` in the browser).
    pub fn to_json_for(&self, codec: &str, opus_available: bool) -> Value {
        json!({
            "type": "audio_config",
            "sample_rate": self.sample_rate,
            "channels": self.channels,
            "format": if codec == "opus" { "opus" } else { "s16le" },
            "codec": codec,
            "opus_available": opus_available,
            "opus_frame_ms": OPUS_FRAME_MS,
            "opus_bitrate_kbps": OPUS_BITRATE_BPS / 1000,
        })
    }
}

#[derive(Clone)]
pub enum AudioEvent {
    Config(AudioConfig),
    /// Interleaved stereo i16 little-endian PCM (`LMA1`).
    Frame(Arc<Vec<u8>>),
    /// Raw Opus packet for one 10 ms stereo block (`LMA2`).
    Opus(Arc<Vec<u8>>),
}

#[derive(Clone)]
struct StemControl {
    gain: f32,
    muted: bool,
}

/// Per-process capture state shared between the capture worker, the mixer and the API.
struct SourceShared {
    pid: u32,
    name: String,
    started_at: Instant,
    stop: AtomicBool,
    alive: AtomicBool,
    gain_bits: AtomicU32,
    muted: AtomicBool,
    packets: AtomicU64,
    bytes: AtomicU64,
    peak_bits: AtomicU32,
}

impl SourceShared {
    fn new(pid: u32, name: String, control: StemControl) -> Self {
        Self {
            pid,
            name,
            started_at: Instant::now(),
            stop: AtomicBool::new(false),
            alive: AtomicBool::new(false),
            gain_bits: AtomicU32::new(control.gain.clamp(0.0, MAX_GAIN).to_bits()),
            muted: AtomicBool::new(control.muted),
            packets: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            peak_bits: AtomicU32::new(0f32.to_bits()),
        }
    }
    fn gain(&self) -> f32 {
        f32::from_bits(self.gain_bits.load(Ordering::Relaxed))
    }
    fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "name": self.name,
            "gain": (self.gain() * 100.0).round() / 100.0,
            "muted": self.muted.load(Ordering::Relaxed),
            "alive": self.alive.load(Ordering::Relaxed),
            "packets": self.packets.load(Ordering::Relaxed),
            "bytes": self.bytes.load(Ordering::Relaxed),
            "peak": f32::from_bits(self.peak_bits.load(Ordering::Relaxed)),
            "age_ms": self.started_at.elapsed().as_millis() as u64,
        })
    }
}

struct Shared {
    tx: broadcast::Sender<AudioEvent>,
    config: RwLock<Option<AudioConfig>>,
    packets: AtomicU64,
    bytes: AtomicU64,
    mode: RwLock<String>,
    sources: RwLock<HashMap<u32, Arc<SourceShared>>>,
    /// Stem settings persisted by executable name so restarting a game keeps its mix.
    controls: RwLock<HashMap<String, StemControl>>,
    host_endpoint_muted: AtomicBool,
    host_endpoint_volume_bits: AtomicU32,
    process_loopback: AtomicBool,
    opus_available: AtomicBool,
    opus_packets: AtomicU64,
    opus_bytes: AtomicU64,
}

/// Broadcasts host audio captured via WASAPI (per-process stems with endpoint fallback).
pub struct AudioStream {
    shared: Arc<Shared>,
}

impl AudioStream {
    pub fn start() -> Arc<Self> {
        let (tx, _) = broadcast::channel::<AudioEvent>(256);
        let shared = Arc::new(Shared {
            tx,
            config: RwLock::new(None),
            packets: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            mode: RwLock::new("starting".to_string()),
            sources: RwLock::new(HashMap::new()),
            controls: RwLock::new(HashMap::new()),
            host_endpoint_muted: AtomicBool::new(false),
            host_endpoint_volume_bits: AtomicU32::new(1.0f32.to_bits()),
            process_loopback: AtomicBool::new(false),
            opus_available: AtomicBool::new(false),
            opus_packets: AtomicU64::new(0),
            opus_bytes: AtomicU64::new(0),
        });
        let thread_shared = shared.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("luma-audio".to_string())
            .spawn(move || audio_thread(thread_shared))
        {
            tracing::warn!("无法启动音频采集线程: {e}");
        }
        Arc::new(Self { shared })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AudioEvent> {
        self.shared.tx.subscribe()
    }

    pub fn config(&self) -> Option<AudioConfig> {
        *self.shared.config.read()
    }

    /// True while the host mixer is encoding Opus packets (`LMA2`) alongside PCM.
    pub fn opus_available(&self) -> bool {
        self.shared.opus_available.load(Ordering::Relaxed)
    }

    /// Audio config JSON tailored to a client's negotiated codec (`"pcm"` or `"opus"`).
    pub fn config_json_for(&self, want_opus: bool) -> Option<String> {
        let cfg = self.config()?;
        let opus = self.opus_available();
        let codec = if want_opus && opus { "opus" } else { "pcm" };
        Some(cfg.to_json_for(codec, opus).to_string())
    }

    pub fn status_json(&self) -> Value {
        let mode = self.shared.mode.read().clone();
        let sources = self.shared.sources.read();
        let mut list: Vec<Value> = sources.values().map(|s| s.to_json()).collect();
        list.sort_by(|a, b| {
            a["name"].as_str().unwrap_or("").cmp(b["name"].as_str().unwrap_or(""))
                .then_with(|| a["pid"].as_u64().cmp(&b["pid"].as_u64()))
        });
        let available = self.config().is_some();
        json!({
            "available": available,
            "mode": mode,
            "process_loopback": self.shared.process_loopback.load(Ordering::Relaxed),
            "sample_rate": if available { PROCESS_SAMPLE_RATE } else { 0 },
            "channels": if available { PROCESS_CHANNELS } else { 0 },
            "format": "s16le",
            "packets": self.shared.packets.load(Ordering::Relaxed),
            "bytes": self.shared.bytes.load(Ordering::Relaxed),
            "host_endpoint": {
                "muted": self.shared.host_endpoint_muted.load(Ordering::Relaxed),
                "volume": f32::from_bits(self.shared.host_endpoint_volume_bits.load(Ordering::Relaxed)),
            },
            "opus_available": self.shared.opus_available.load(Ordering::Relaxed),
            "opus": {
                "available": self.shared.opus_available.load(Ordering::Relaxed),
                "bitrate_kbps": OPUS_BITRATE_BPS / 1000,
                "frame_ms": OPUS_FRAME_MS,
                "packets": self.shared.opus_packets.load(Ordering::Relaxed),
                "bytes": self.shared.opus_bytes.load(Ordering::Relaxed),
            },
            "sources": list,
        })
    }

    /// GET /api/audio payload: adds `ok` so it follows the other REST endpoints.
    pub fn api_json(&self) -> Value {
        let mut v = self.status_json();
        if let Some(o) = v.as_object_mut() {
            o.insert("ok".to_string(), json!(true));
        }
        v
    }

    /// POST /api/audio: adjust one process stem (`pid` or `name` + `gain` / `muted`),
    /// or reset all stems with `{"reset": true}`.
    pub fn handle_control(&self, body: &Value) -> Result<Value, String> {
        if body.get("reset").and_then(Value::as_bool) == Some(true) {
            self.shared.controls.write().clear();
            for s in self.shared.sources.read().values() {
                s.gain_bits.store(1.0f32.to_bits(), Ordering::Relaxed);
                s.muted.store(false, Ordering::Relaxed);
            }
            return Ok(self.api_json());
        }
        let pid = body.get("pid").and_then(Value::as_u64).map(|v| v as u32);
        let name = body.get("name").and_then(Value::as_str).map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
        if pid.is_none() && name.is_none() {
            return Err("缺少 pid 或 name 字段".into());
        }
        let gain_in = body.get("gain").and_then(Value::as_f64).map(|v| v as f32);
        let muted_in = body.get("muted").and_then(Value::as_bool);
        if gain_in.is_none() && muted_in.is_none() {
            return Err("缺少 gain 或 muted 字段".into());
        }
        let mut targets: Vec<Arc<SourceShared>> = Vec::new();
        if let Some(pid) = pid {
            if let Some(s) = self.shared.sources.read().get(&pid) {
                targets.push(s.clone());
            }
        }
        if let Some(name) = &name {
            for s in self.shared.sources.read().values() {
                if s.name.to_lowercase() == *name && !targets.iter().any(|t| t.pid == s.pid) {
                    targets.push(s.clone());
                }
            }
        }
        if targets.is_empty() {
            return Err("未找到对应的音频进程（可能已退出）".into());
        }
        let mut control_updates: Vec<(String, StemControl)> = Vec::new();
        for s in &targets {
            let cur_gain = s.gain();
            let cur_muted = s.muted.load(Ordering::Relaxed);
            let gain = gain_in.map(|g| g.clamp(0.0, MAX_GAIN)).unwrap_or(cur_gain);
            let muted = muted_in.unwrap_or(cur_muted);
            s.gain_bits.store(gain.to_bits(), Ordering::Relaxed);
            s.muted.store(muted, Ordering::Relaxed);
            control_updates.push((s.name.to_lowercase(), StemControl { gain, muted }));
        }
        {
            let mut controls = self.shared.controls.write();
            for (key, c) in control_updates {
                controls.insert(key, c);
            }
        }
        Ok(self.api_json())
    }
}

fn update_config(shared: &Arc<Shared>, cfg: AudioConfig) -> bool {
    let changed = {
        let mut cur = shared.config.write();
        if *cur != Some(cfg) {
            *cur = Some(cfg);
            true
        } else {
            false
        }
    };
    if changed {
        let _ = shared.tx.send(AudioEvent::Config(cfg));
    }
    changed
}

fn clear_config(shared: &Arc<Shared>) {
    *shared.config.write() = None;
}

fn stop_all_sources(shared: &Arc<Shared>) {
    let mut map = shared.sources.write();
    for (_, src) in map.drain() {
        src.stop.store(true, Ordering::Relaxed);
        src.alive.store(false, Ordering::Relaxed);
    }
}

fn audio_thread(shared: Arc<Shared>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut last_warn = Instant::now() - Duration::from_secs(60);
    loop {
        // Prefer per-process loopback: it is pre-mute and gives us independent stems.
        *shared.mode.write() = "process".to_string();
        match run_process_mode(shared.clone()) {
            Ok(()) => {}
            Err(e) => {
                stop_all_sources(&shared);
                clear_config(&shared);
                shared.opus_available.store(false, Ordering::Relaxed);
                *shared.mode.write() = "endpoint".to_string();
                shared.process_loopback.store(false, Ordering::Relaxed);
                if last_warn.elapsed() >= Duration::from_secs(5) {
                    last_warn = Instant::now();
                    tracing::info!("进程级音频回环不可用（{}），回退到默认输出设备回环", e);
                }
                loop {
                    match run_endpoint_session(&shared) {
                        Ok(()) => {
                            clear_config(&shared);
                            std::thread::sleep(Duration::from_millis(300));
                            break; // Re-probe process loopback on the next outer iteration.
                        }
                        Err(ee) => {
                            clear_config(&shared);
                            if last_warn.elapsed() >= Duration::from_secs(5) {
                                last_warn = Instant::now();
                                tracing::warn!("WASAPI 音频回环采集不可用: {ee}");
                            }
                            std::thread::sleep(Duration::from_millis(1500));
                        }
                    }
                }
            }
        }
        stop_all_sources(&shared);
        std::thread::sleep(Duration::from_millis(300));
    }
}

// ======================================================================
// Per-process loopback capture + mixer
// ======================================================================

enum MixMsg {
    Audio(Arc<SourceShared>, Vec<i16>),
    Started(u32),
    Failed(u32, String),
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivationHandler {
    done: Arc<(Mutex<bool>, Condvar)>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        _operation: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let (lock, cv) = &*self.done;
        if let Ok(mut g) = lock.lock() {
            *g = true;
            cv.notify_all();
        }
        Ok(())
    }
}

/// Activates a WASAPI client bound to a single process tree (Windows 10 2004+).
/// Captured audio is pre-endpoint-mute, so it still contains audio while the host is muted.
unsafe fn activate_process_loopback(pid: u32) -> Result<IAudioClient, String> {
    let mut act = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // The OS clears this PROPVARIANT (including freeing the blob) after activation, so the
    // blob MUST live on the COM heap rather than the stack.
    let blob = CoTaskMemAlloc(std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>())
        as *mut AUDIOCLIENT_ACTIVATION_PARAMS;
    if blob.is_null() {
        return Err("CoTaskMemAlloc 失败".into());
    }
    ptr::write(blob, act);
    let mut pv = windows::Win32::System::Com::StructuredStorage::PROPVARIANT::default();
    {
        let inner = &mut *pv.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: blob as *mut u8,
        };
    }
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let handler: IActivateAudioInterfaceCompletionHandler =
        ActivationHandler { done: done.clone() }.into();
    let op = ActivateAudioInterfaceAsync(
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        &IAudioClient::IID,
        Some(&pv),
        &handler,
    )
    .map_err(|e| format!("ActivateAudioInterfaceAsync: {e}"))?;
    {
        let (lock, cv) = &*done;
        let g = lock.lock().map_err(|_| "activation mutex poisoned".to_string())?;
        let (g2, _) = cv
            .wait_timeout_while(g, Duration::from_secs(5), |v| !*v)
            .map_err(|_| "activation wait failed".to_string())?;
        if !*g2 {
            return Err("进程回环激活超时".into());
        }
    }
    let mut hr = HRESULT(0);
    let mut unknown: Option<windows::core::IUnknown> = None;
    op.GetActivateResult(&mut hr, &mut unknown)
        .map_err(|e| format!("GetActivateResult: {e}"))?;
    if hr.is_err() {
        return Err(format!("进程回环激活失败 (0x{:08X})", hr.0 as u32));
    }
    let unknown = unknown.ok_or_else(|| "GetActivateResult 返回空接口".to_string())?;
    let client: IAudioClient = unknown
        .cast()
        .map_err(|e| format!("激活结果不是 IAudioClient: {e}"))?;
    Ok(client)
}

fn spawn_source_worker(pid: u32, source: Arc<SourceShared>, tx: Sender<MixMsg>) {
    let thread_name = format!("luma-audio-p{pid}");
    let worker_tx = tx.clone();
    let res = std::thread::Builder::new().name(thread_name).spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let result = run_source_worker(&source, &worker_tx);
        source.alive.store(false, Ordering::Relaxed);
        if let Err(e) = result {
            if !source.stop.load(Ordering::Relaxed) {
                let _ = worker_tx.send(MixMsg::Failed(pid, e));
            }
        }
        unsafe { CoUninitialize() };
    });
    if let Err(e) = res {
        let _ = tx.send(MixMsg::Failed(pid, format!("无法启动采集线程: {e}")));
    }
}

fn run_source_worker(source: &Arc<SourceShared>, tx: &Sender<MixMsg>) -> Result<(), String> {
    unsafe {
        let client = activate_process_loopback(source.pid)?;
        let pcm = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM,
            nChannels: PROCESS_CHANNELS,
            nSamplesPerSec: PROCESS_SAMPLE_RATE,
            nAvgBytesPerSec: PROCESS_SAMPLE_RATE * PROCESS_FRAME_BYTES as u32,
            nBlockAlign: PROCESS_FRAME_BYTES as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                200_000, // 20 ms process-loopback buffer
                0,
                &pcm,
                None,
            )
            .map_err(|e| format!("ProcessLoopback Initialize: {e}"))?;
        let event_raw = CreateEventW(None, false, false, None).map_err(|e| format!("CreateEventW: {e}"))?;
        let event = HandleGuard(event_raw);
        client.SetEventHandle(event.0).map_err(|e| format!("SetEventHandle: {e}"))?;
        let capture: IAudioCaptureClient = client.GetService().map_err(|e| format!("GetService(IAudioCaptureClient): {e}"))?;
        client.Start().map_err(|e| format!("IAudioClient::Start: {e}"))?;
        source.alive.store(true, Ordering::Relaxed);
        let _ = tx.send(MixMsg::Started(source.pid));
        tracing::info!("进程级音频采集已启动: pid={} name={}", source.pid, source.name);

        while !source.stop.load(Ordering::Relaxed) {
            let _ = WaitForSingleObject(event.0, 15);
            loop {
                let frames = match capture.GetNextPacketSize() {
                    Ok(f) => f,
                    Err(e) => {
                        if source.stop.load(Ordering::Relaxed) { return Ok(()); }
                        return Err(format!("GetNextPacketSize: {e}"));
                    }
                };
                if frames == 0 {
                    break;
                }
                let mut data: *mut u8 = ptr::null_mut();
                let mut got: u32 = 0;
                let mut flags: u32 = 0;
                if let Err(e) = capture.GetBuffer(&mut data, &mut got, &mut flags, None, None) {
                    if source.stop.load(Ordering::Relaxed) { return Ok(()); }
                    return Err(format!("GetBuffer: {e}"));
                }
                let silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                if got > 0 && !silent && !data.is_null() {
                    let samples = std::slice::from_raw_parts(data as *const i16, got as usize * PROCESS_CHANNELS as usize);
                    if samples.iter().any(|&s| s != 0) {
                        let pkt = samples.to_vec();
                        let bytes = (pkt.len() * 2) as u64;
                        source.packets.fetch_add(1, Ordering::Relaxed);
                        source.bytes.fetch_add(bytes, Ordering::Relaxed);
                        let _ = tx.send(MixMsg::Audio(source.clone(), pkt));
                    }
                }
                if got > 0 {
                    let _ = capture.ReleaseBuffer(got);
                }
            }
        }
        let _ = client.Stop();
        Ok(())
    }
}

struct ProcInfo {
    ppid: u32,
    name: String,
}

fn process_snapshot() -> HashMap<u32, ProcInfo> {
    let mut map = HashMap::new();
    unsafe {
        let snap = match CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            Ok(h) => h,
            Err(_) => return map,
        };
        let guard = HandleGuard(snap);
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(guard.0, &mut entry).is_ok() {
            loop {
                let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                map.insert(
                    entry.th32ProcessID,
                    ProcInfo { ppid: entry.th32ParentProcessID, name },
                );
                if Process32NextW(guard.0, &mut entry).is_err() {
                    break;
                }
            }
        }
    }
    map
}

/// PIDs that currently own a non-expired WASAPI render session on the default endpoint.
unsafe fn enumerate_audio_session_pids() -> Result<Vec<u32>, String> {
    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| format!("MMDeviceEnumerator: {e}"))?;
    let device = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .map_err(|e| format!("GetDefaultAudioEndpoint: {e}"))?;
    let mgr: IAudioSessionManager2 = device
        .Activate(CLSCTX_ALL, None)
        .map_err(|e| format!("Activate(IAudioSessionManager2): {e}"))?;
    let sessions = mgr.GetSessionEnumerator().map_err(|e| format!("GetSessionEnumerator: {e}"))?;
    let count = sessions.GetCount().map_err(|e| format!("GetCount: {e}"))?;
    let mut pids = Vec::new();
    let own = std::process::id();
    for i in 0..count {
        let ctrl = match sessions.GetSession(i) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let state = ctrl.GetState().unwrap_or(AudioSessionStateExpired);
        if state == AudioSessionStateExpired {
            continue;
        }
        let ctrl2: IAudioSessionControl2 = match ctrl.cast() {
            Ok(c) => c,
            Err(_) => continue,
        };
        if ctrl2.IsSystemSoundsSession() == windows::Win32::Foundation::S_OK {
            continue;
        }
        let pid = ctrl2.GetProcessId().unwrap_or(0);
        if pid <= 4 || pid == own {
            continue;
        }
        if !pids.contains(&pid) {
            pids.push(pid);
        }
    }
    Ok(pids)
}

/// Reads master mute/volume of the default endpoint purely for diagnostics/UI. Capture does
/// not depend on these values anymore.
unsafe fn probe_endpoint_volume(shared: &Arc<Shared>) {
    let enumerator: IMMDeviceEnumerator = match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
        Ok(e) => e,
        Err(_) => return,
    };
    let device = match enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
        Ok(d) => d,
        Err(_) => return,
    };
    if let Ok(vol) = device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
        if let Ok(muted) = vol.GetMute() {
            shared.host_endpoint_muted.store(muted.as_bool(), Ordering::Relaxed);
        }
        if let Ok(scalar) = vol.GetMasterVolumeLevelScalar() {
            shared.host_endpoint_volume_bits.store(scalar.to_bits(), Ordering::Relaxed);
        }
    }
}

/// Keeps only the minimal set of process-tree roots so a parent/child pair (launcher + game)
/// is not captured twice.
fn prune_process_tree(pids: Vec<u32>, procs: &HashMap<u32, ProcInfo>) -> Vec<u32> {
    let set: HashSet<u32> = pids.iter().copied().collect();
    let mut out: Vec<u32> = pids
        .into_iter()
        .filter(|&pid| {
            let mut cur = procs.get(&pid).map(|p| p.ppid).unwrap_or(0);
            let mut depth = 0;
            while cur > 0 && cur != pid && depth < 32 {
                if set.contains(&cur) {
                    return false;
                }
                cur = procs.get(&cur).map(|p| p.ppid).unwrap_or(0);
                depth += 1;
            }
            true
        })
        .collect();
    out.sort_unstable();
    out.truncate(MAX_SOURCES);
    out
}

fn reconcile_sources(
    shared: &Arc<Shared>,
    mix_tx: &Sender<MixMsg>,
    queues: &mut HashMap<u32, VecDeque<i16>>,
) -> Result<(), String> {
    let procs = process_snapshot();
    let raw_pids = unsafe { enumerate_audio_session_pids()? };
    let keep: Vec<u32> = prune_process_tree(raw_pids, &procs);
    let keep_set: HashSet<u32> = keep.iter().copied().collect();

    // Stop workers whose session disappeared.
    {
        let mut map = shared.sources.write();
        let mut removed = Vec::new();
        map.retain(|pid, src| {
            if keep_set.contains(pid) {
                true
            } else {
                src.stop.store(true, Ordering::Relaxed);
                src.alive.store(false, Ordering::Relaxed);
                removed.push(*pid);
                false
            }
        });
        drop(map);
        for pid in removed {
            queues.remove(&pid);
        }
    }

    // Retry sources that died after a short cooldown; also drop stale failures.
    {
        let mut map = shared.sources.write();
        let stale: Vec<u32> = map
            .iter()
            .filter(|(_, s)| {
                !s.alive.load(Ordering::Relaxed)
                    && (s.stop.load(Ordering::Relaxed) || s.started_at.elapsed() > Duration::from_secs(4))
            })
            .map(|(pid, _)| *pid)
            .collect();
        for pid in stale {
            if let Some(s) = map.remove(&pid) {
                s.stop.store(true, Ordering::Relaxed);
            }
            queues.remove(&pid);
        }
    }

    for pid in keep {
        if shared.sources.read().contains_key(&pid) {
            continue;
        }
        let name = procs
            .get(&pid)
            .map(|p| p.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("process-{pid}"));
        let control = shared
            .controls
            .read()
            .get(&name.to_lowercase())
            .cloned()
            .unwrap_or(StemControl { gain: 1.0, muted: false });
        let src = Arc::new(SourceShared::new(pid, name, control));
        shared.sources.write().insert(pid, src.clone());
        spawn_source_worker(pid, src, mix_tx.clone());
    }
    Ok(())
}

/// Pure-Rust Opus encoder (opus1, a libopus 1.6 port) turning each 10 ms stereo block
/// into a standalone Opus packet for browsers using WebCodecs `AudioDecoder`.
struct OpusStreamEncoder {
    enc: OpusEncoder,
    input: [i16; MIX_FRAMES_PER_TICK * PROCESS_CHANNELS as usize],
    out: Vec<u8>,
}

impl OpusStreamEncoder {
    fn new(bitrate_bps: u32) -> Result<Self, String> {
        let mut enc = OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio)
            .map_err(|e| format!("创建 Opus 编码器失败: {e:?}"))?;
        let bps = NonZeroU32::new(bitrate_bps.clamp(16_000, 256_000)).unwrap_or(NonZeroU32::new(96_000).unwrap());
        enc.set_bitrate(Bitrate::BitsPerSecond(bps));
        enc.set_complexity(5).map_err(|e| format!("设置 Opus 复杂度失败: {e:?}"))?;
        enc.set_vbr(true);
        enc.set_vbr_constraint(false);
        Ok(Self {
            enc,
            input: [0i16; MIX_FRAMES_PER_TICK * PROCESS_CHANNELS as usize],
            out: vec![0u8; OPUS_MAX_PACKET_BYTES],
        })
    }

    /// Encode one 10 ms stereo block (`MIX_FRAMES_PER_TICK * 2` i16le samples).
    fn encode_pcm(&mut self, pcm: &[u8]) -> Result<Option<Vec<u8>>, String> {
        let expected = MIX_FRAMES_PER_TICK * PROCESS_CHANNELS as usize * 2;
        if pcm.len() != expected {
            return Err(format!("Opus 输入长度 {} 无效（期望 {}）", pcm.len(), expected));
        }
        for (i, slot) in self.input.iter_mut().enumerate() {
            *slot = i16::from_le_bytes([pcm[i * 2], pcm[i * 2 + 1]]);
        }
        match self.enc.encode_i16(&self.input, MIX_FRAMES_PER_TICK, &mut self.out) {
            Ok(0) => Ok(None),
            Ok(n) => Ok(Some(self.out[..n].to_vec())),
            Err(e) => Err(format!("Opus 编码失败: {e:?}")),
        }
    }
}

fn run_process_mode(shared: Arc<Shared>) -> Result<(), String> {
    unsafe {
        probe_endpoint_volume(&shared);
    }
    // Process loopback always uses the fixed PCM format we request at Initialize time.
    shared.process_loopback.store(true, Ordering::Relaxed);
    let mut opus_enc = match OpusStreamEncoder::new(OPUS_BITRATE_BPS) {
        Ok(e) => Some(e),
        Err(e) => {
            tracing::warn!("{e}；浏览器将回退到未压缩 PCM 音频");
            None
        }
    };
    shared.opus_available.store(opus_enc.is_some(), Ordering::Relaxed);
    let cfg = AudioConfig { sample_rate: PROCESS_SAMPLE_RATE, channels: PROCESS_CHANNELS };
    let changed = update_config(&shared, cfg);
    if changed {
        tracing::info!(
            "进程级音频分轨已启用: {} Hz 立体声 s16le{}（独立于 Windows 主机静音/音量，支持按进程分轨调节）",
            PROCESS_SAMPLE_RATE,
            if opus_enc.is_some() { " + Opus 96 kbps（每包 10 ms，供支持 WebCodecs AudioDecoder 的浏览器）" } else { "" }
        );
    }

    let (mix_tx, mix_rx) = mpsc::channel::<MixMsg>();
    let mut queues: HashMap<u32, VecDeque<i16>> = HashMap::new();
    let mut last_reconcile = Instant::now() - SESSION_REFRESH - Duration::from_millis(1);
    let mut next_tick = Instant::now() + Duration::from_millis(TICK_MS);
    let mut fail_streak = 0u32;
    let mut started_count = 0u32;
    let mut reconcile_err_streak = 0u32;
    let mut last_reconcile_err = Instant::now() - Duration::from_secs(60);
    let mut last_opus_err = Instant::now() - Duration::from_secs(60);
    let started_at = Instant::now();

    loop {
        let now = Instant::now();
        if now.duration_since(last_reconcile) >= SESSION_REFRESH {
            last_reconcile = now;
            unsafe { probe_endpoint_volume(&shared); }
            if let Err(e) = reconcile_sources(&shared, &mix_tx, &mut queues) {
                if last_reconcile_err.elapsed() >= Duration::from_secs(10) {
                    last_reconcile_err = Instant::now();
                    tracing::warn!("枚举音频会话失败: {e}");
                }
                reconcile_err_streak = reconcile_err_streak.saturating_add(1);
                if reconcile_err_streak >= 3 && started_count == 0 {
                    return Err(e);
                }
            } else {
                reconcile_err_streak = 0;
            }
        }

        while let Ok(msg) = mix_rx.try_recv() {
            match msg {
                MixMsg::Audio(src, pcm) => {
                    let q = queues.entry(src.pid).or_default();
                    q.extend(pcm);
                    let max_len = MAX_QUEUE_FRAMES * PROCESS_CHANNELS as usize;
                    if q.len() > max_len {
                        let drop_n = q.len() - max_len;
                        q.drain(..drop_n);
                    }
                }
                MixMsg::Started(_) => {
                    fail_streak = 0;
                    started_count = started_count.saturating_add(1);
                }
                MixMsg::Failed(pid, reason) => {
                    tracing::warn!("进程级音频采集失败 pid={pid}: {reason}");
                    fail_streak = fail_streak.saturating_add(1);
                    if started_count == 0
                        && fail_streak >= 3
                        && started_at.elapsed() <= Duration::from_secs(20)
                    {
                        return Err(reason);
                    }
                }
            }
        }

        let now = Instant::now();
        if now >= next_tick {
            let source_count = shared.sources.read().len();
            if source_count > 0 {
                let pcm = mix_tick(shared.clone(), &mut queues);
                let bytes = pcm.len() as u64;
                shared.packets.fetch_add(1, Ordering::Relaxed);
                shared.bytes.fetch_add(bytes, Ordering::Relaxed);
                let opus_pkt = match opus_enc.as_mut() {
                    Some(enc) => match enc.encode_pcm(&pcm) {
                        Ok(pkt) => pkt,
                        Err(e) => {
                            if last_opus_err.elapsed() >= Duration::from_secs(10) {
                                last_opus_err = Instant::now();
                                tracing::warn!("{e}");
                            }
                            None
                        }
                    },
                    None => None,
                };
                let _ = shared.tx.send(AudioEvent::Frame(Arc::new(pcm)));
                if let Some(pkt) = opus_pkt {
                    shared.opus_packets.fetch_add(1, Ordering::Relaxed);
                    shared.opus_bytes.fetch_add(pkt.len() as u64, Ordering::Relaxed);
                    let _ = shared.tx.send(AudioEvent::Opus(Arc::new(pkt)));
                }
            }
            next_tick += Duration::from_millis(TICK_MS);
            if next_tick + Duration::from_millis(40) < now {
                // Woke up late (system suspend / stall): resync instead of bursting.
                next_tick = now + Duration::from_millis(TICK_MS);
            }
        }

        let remaining = next_tick.saturating_duration_since(Instant::now());
        let sleep_for = remaining.min(Duration::from_millis(4)).max(Duration::from_millis(1));
        std::thread::sleep(sleep_for);
    }
}

/// Sums one 10 ms stereo block across all active stems with their current gain/mute and
/// applies soft clipping into i16le bytes.
fn mix_tick(shared: Arc<Shared>, queues: &mut HashMap<u32, VecDeque<i16>>) -> Vec<u8> {
    let sources: Vec<Arc<SourceShared>> = shared.sources.read().values().cloned().collect();
    let mut mix = [0i32; MIX_FRAMES_PER_TICK * PROCESS_CHANNELS as usize];
    for src in &sources {
        let muted = src.muted.load(Ordering::Relaxed);
        let gain = src.gain();
        let q = queues.entry(src.pid).or_default();
        if q.len() > MAX_QUEUE_FRAMES * PROCESS_CHANNELS as usize {
            let drop_n = q.len() - MAX_QUEUE_FRAMES * PROCESS_CHANNELS as usize;
            q.drain(..drop_n);
        }
        let take = (q.len() / PROCESS_CHANNELS as usize).min(MIX_FRAMES_PER_TICK);
        let mut peak = 0f32;
        if !muted && gain > 0.0001 && take > 0 {
            for i in 0..take * PROCESS_CHANNELS as usize {
                if let Some(s) = q.pop_front() {
                    let scaled = s as f32 * gain;
                    let a = scaled.abs();
                    if a > peak {
                        peak = a;
                    }
                    mix[i] += scaled.round() as i32;
                }
            }
        } else {
            for _ in 0..take * PROCESS_CHANNELS as usize {
                let _ = q.pop_front();
            }
        }
        // Remaining frames in the tick are silence for this stem (late or idle process).
        src.peak_bits
            .store((peak / 32768.0).min(1.0).to_bits(), Ordering::Relaxed);
    }
    let mut out = Vec::with_capacity(MIX_FRAMES_PER_TICK * PROCESS_FRAME_BYTES);
    for &s in &mix {
        // Soft clip around the rails so summed stems do not harshly wrap.
        let v = s.clamp(-32768, 32767) as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

// ======================================================================
// Endpoint loopback fallback (post-mute, used only when process loopback is unavailable)
// ======================================================================

struct MixInfo {
    sample_rate: u32,
    channels: u16,
    block_align: usize,
    is_float: bool,
    is_pcm: bool,
    bits: u16,
    /// `WAVEFORMATEXTENSIBLE.dwChannelMask` (0 for plain WAVEFORMATEX).
    channel_mask: u32,
}

fn run_endpoint_session(shared: &Arc<Shared>) -> Result<(), String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator): {e}"))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("GetDefaultAudioEndpoint: {e}"))?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("IMMDevice::Activate(IAudioClient): {e}"))?;
        let mix_ptr = client.GetMixFormat().map_err(|e| format!("GetMixFormat: {e}"))?;
        if mix_ptr.is_null() {
            return Err("GetMixFormat 返回空格式".into());
        }
        let fmt = ptr::read_unaligned(mix_ptr as *const WAVEFORMATEX);
        let fmt_tag = fmt.wFormatTag;
        let mut is_float = fmt_tag == WAVE_FORMAT_IEEE_FLOAT;
        let mut is_pcm = fmt_tag == WAVE_FORMAT_PCM;
        let mut bits = fmt.wBitsPerSample;
        let mut channel_mask = 0u32;
        if fmt_tag == WAVE_FORMAT_EXTENSIBLE {
            let ext = ptr::read_unaligned(mix_ptr as *const WAVEFORMATEXTENSIBLE);
            let sub_format = ext.SubFormat;
            is_float = sub_format == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
            is_pcm = sub_format == KSDATAFORMAT_SUBTYPE_PCM;
            channel_mask = ext.dwChannelMask;
            let valid_bits = ext.Samples.wValidBitsPerSample;
            if valid_bits != 0 {
                bits = valid_bits;
            }
        }
        let mix = MixInfo {
            sample_rate: fmt.nSamplesPerSec,
            channels: fmt.nChannels,
            block_align: fmt.nBlockAlign as usize,
            is_float,
            is_pcm,
            bits,
            channel_mask,
        };
        let init = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            1_000_000,
            0,
            mix_ptr,
            None,
        );
        CoTaskMemFree(Some(mix_ptr as *const c_void));
        init.map_err(|e| format!("IAudioClient::Initialize(loopback): {e}"))?;

        if mix.channels == 0 || mix.sample_rate == 0 || mix.block_align == 0 {
            return Err(format!("无效混音格式: {}Hz {}ch", mix.sample_rate, mix.channels));
        }
        let supported = (mix.is_float && mix.bits == 32)
            || (mix.is_pcm && (mix.bits == 16 || mix.bits == 32));
        if !supported {
            return Err(format!(
                "不支持的混音格式 tag={} bits={} (需要 float32 / pcm16 / pcm32)",
                fmt_tag, mix.bits
            ));
        }
        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| format!("IAudioClient::GetService(IAudioCaptureClient): {e}"))?;
        let event_raw = CreateEventW(None, false, false, None).map_err(|e| format!("CreateEventW: {e}"))?;
        let event = HandleGuard(event_raw);
        client
            .SetEventHandle(event.0)
            .map_err(|e| format!("IAudioClient::SetEventHandle: {e}"))?;

        let cfg = AudioConfig { sample_rate: mix.sample_rate, channels: 2 };
        if update_config(shared, cfg) {
            tracing::info!(
                "WASAPI 默认设备回环已启用: {} Hz 立体声 s16le (混音格式 {}ch {}bit {}, mask=0x{:X}{})",
                mix.sample_rate,
                mix.channels,
                mix.bits,
                if mix.is_float { "float" } else { "pcm" },
                mix.channel_mask,
                if mix.channels > 2 { "，多声道已下混为立体声" } else { "" }
            );
        }
        unsafe { probe_endpoint_volume(shared); }
        client.Start().map_err(|e| format!("IAudioClient::Start: {e}"))?;

        loop {
            let _ = WaitForSingleObject(event.0, 20);
            loop {
                let packet_frames = capture.GetNextPacketSize().map_err(|e| format!("GetNextPacketSize: {e}"))?;
                if packet_frames == 0 {
                    break;
                }
                let mut data: *mut u8 = ptr::null_mut();
                let mut frames: u32 = 0;
                let mut flags: u32 = 0;
                capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .map_err(|e| format!("IAudioCaptureClient::GetBuffer: {e}"))?;
                let silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                if frames > 0 && !silent && !data.is_null() && shared.tx.receiver_count() > 0 {
                    let mut packet: Vec<u8> = Vec::with_capacity(frames as usize * 4);
                    convert_packet(&mix, data, frames as usize, &mut packet);
                    if !packet.is_empty() {
                        let bytes = packet.len() as u64;
                        shared.packets.fetch_add(1, Ordering::Relaxed);
                        shared.bytes.fetch_add(bytes, Ordering::Relaxed);
                        let _ = shared.tx.send(AudioEvent::Frame(Arc::new(packet)));
                    }
                }
                if frames > 0 {
                    capture
                        .ReleaseBuffer(frames)
                        .map_err(|e| format!("IAudioCaptureClient::ReleaseBuffer: {e}"))?;
                }
            }
        }
    }
}

#[inline]
fn f32_to_i16(v: f32) -> i16 {
    let s = if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 };
    (s * 32767.0).round() as i16
}

/// Channel map for standard Windows speaker positions. Index order:
/// `[FL, FR, FC, LFE, BL, BR, SL, SR]`.
fn speaker_map(mix: &MixInfo) -> [Option<usize>; 8] {
    let channels = mix.channels as usize;
    let mut mask = mix.channel_mask;
    if mask == 0 {
        mask = match channels {
            4 => 0x33,
            6 => 0x3F,
            8 => 0x63F,
            _ => 0,
        };
    }
    let mut map = [None; 8];
    if mask == 0 {
        if channels > 0 {
            map[0] = Some(0);
        }
        if channels > 1 {
            map[1] = Some(1);
        }
        return map;
    }
    let slots: [(usize, usize); 8] = [(0, 0), (1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, 9), (7, 10)];
    let mut idx = 0usize;
    for bit in 0..11u32 {
        if mask & (1 << bit) == 0 {
            continue;
        }
        if idx >= channels {
            break;
        }
        for (target, mapped_bit) in slots.iter() {
            if *mapped_bit == bit as usize {
                map[*target] = Some(idx);
            }
        }
        idx += 1;
    }
    if map[0].is_none() && channels > 0 {
        map[0] = Some(0);
    }
    if map[1].is_none() && channels > 1 {
        map[1] = Some(1);
    }
    map
}

#[inline]
fn read_sample_f32(base: *const u8, channel: usize, mix: &MixInfo) -> f32 {
    unsafe {
        if mix.is_float && mix.bits == 32 {
            let v = ptr::read_unaligned(base.add(channel * 4) as *const f32);
            if v.is_finite() { v } else { 0.0 }
        } else if mix.is_pcm && mix.bits == 16 {
            let v = ptr::read_unaligned(base.add(channel * 2) as *const i16);
            v as f32 / 32768.0
        } else {
            let v = ptr::read_unaligned(base.add(channel * 4) as *const i32);
            v as f32 / 2147483648.0
        }
    }
}

/// Convert one WASAPI endpoint packet to interleaved stereo i16le bytes.
fn convert_packet(mix: &MixInfo, data: *const u8, frames: usize, out: &mut Vec<u8>) {
    let channels = mix.channels as usize;
    let stride = mix.block_align.max(channels * ((mix.bits as usize + 7) / 8));
    let map = speaker_map(mix);
    let has_extra = mix.channels > 2
        && (map[2].is_some() || map[3].is_some() || map[4].is_some() || map[5].is_some() || map[6].is_some() || map[7].is_some());
    const HALF_SQRT2: f32 = 0.707_106_78;
    const DOWNMIX_GAIN: f32 = 0.8;
    unsafe {
        for i in 0..frames {
            let base = data.add(i * stride);
            let (l, r) = if !has_extra {
                let l = read_sample_f32(base, 0, mix);
                let r = if channels > 1 { read_sample_f32(base, 1, mix) } else { l };
                (f32_to_i16(l), f32_to_i16(r))
            } else {
                let mut l = map[0].map(|i| read_sample_f32(base, i, mix)).unwrap_or(0.0);
                let mut r = map[1].map(|i| read_sample_f32(base, i, mix)).unwrap_or(0.0);
                if let Some(i) = map[2] {
                    let c = read_sample_f32(base, i, mix) * HALF_SQRT2;
                    l += c;
                    r += c;
                }
                if let Some(i) = map[3] {
                    let c = read_sample_f32(base, i, mix) * 0.5;
                    l += c;
                    r += c;
                }
                for i in [map[4], map[6]].into_iter().flatten() {
                    l += read_sample_f32(base, i, mix) * HALF_SQRT2;
                }
                for i in [map[5], map[7]].into_iter().flatten() {
                    r += read_sample_f32(base, i, mix) * HALF_SQRT2;
                }
                (f32_to_i16(l * DOWNMIX_GAIN), f32_to_i16(r * DOWNMIX_GAIN))
            };
            out.extend_from_slice(&l.to_le_bytes());
            out.extend_from_slice(&r.to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_float32_stereo_to_i16le() {
        let mix = MixInfo { sample_rate: 48000, channels: 2, block_align: 8, is_float: true, is_pcm: false, bits: 32, channel_mask: 0x3 };
        let input: [f32; 4] = [0.0, 1.0, -1.0, 0.5];
        let mut out = Vec::new();
        convert_packet(&mix, input.as_ptr() as *const u8, 2, &mut out);
        assert_eq!(out.len(), 8);
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), 0);
        assert_eq!(i16::from_le_bytes([out[2], out[3]]), 32767);
        assert_eq!(i16::from_le_bytes([out[4], out[5]]), -32767);
        assert_eq!(i16::from_le_bytes([out[6], out[7]]), 16384);
    }

    #[test]
    fn mono_pcm16_is_duplicated_to_stereo() {
        let mix = MixInfo { sample_rate: 44100, channels: 1, block_align: 2, is_float: false, is_pcm: true, bits: 16, channel_mask: 0x4 };
        let input: [i16; 2] = [1000, -2000];
        let mut out = Vec::new();
        convert_packet(&mix, input.as_ptr() as *const u8, 2, &mut out);
        assert_eq!(out.len(), 8);
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), 1000);
        assert_eq!(i16::from_le_bytes([out[2], out[3]]), 1000);
        assert_eq!(i16::from_le_bytes([out[4], out[5]]), -2000);
        assert_eq!(i16::from_le_bytes([out[6], out[7]]), -2000);
    }

    #[test]
    fn downmixes_5_1_float_to_stereo_with_center_and_lfe() {
        let mix = MixInfo { sample_rate: 48000, channels: 6, block_align: 24, is_float: true, is_pcm: false, bits: 32, channel_mask: 0x3F };
        let input: [f32; 6] = [0.5, -0.5, 0.25, 0.25, 0.5, -0.25];
        let mut out = Vec::new();
        convert_packet(&mix, input.as_ptr() as *const u8, 1, &mut out);
        let l = i16::from_le_bytes([out[0], out[1]]) as f32 / 32767.0;
        let r = i16::from_le_bytes([out[2], out[3]]) as f32 / 32767.0;
        let expect_l = (0.5 + 0.25 * 0.707_106_78 + 0.25 * 0.5 + 0.5 * 0.707_106_78) * 0.8;
        let expect_r = (-0.5 + 0.25 * 0.707_106_78 + 0.25 * 0.5 - 0.25 * 0.707_106_78) * 0.8;
        assert!((l - expect_l).abs() < 0.002, "L {l} vs {expect_l}");
        assert!((r - expect_r).abs() < 0.002, "R {r} vs {expect_r}");
    }

    #[test]
    fn downmix_uses_side_surrounds_for_7_1_mask() {
        let mix = MixInfo { sample_rate: 48000, channels: 8, block_align: 32, is_float: true, is_pcm: false, bits: 32, channel_mask: 0x63F };
        let input: [f32; 8] = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.5, -0.25];
        let mut out = Vec::new();
        convert_packet(&mix, input.as_ptr() as *const u8, 1, &mut out);
        let l = i16::from_le_bytes([out[0], out[1]]) as f32 / 32767.0;
        let r = i16::from_le_bytes([out[2], out[3]]) as f32 / 32767.0;
        assert!((l - 0.5 * 0.707_106_78 * 0.8).abs() < 0.002, "L {l}");
        assert!((r + 0.25 * 0.707_106_78 * 0.8).abs() < 0.002, "R {r}");
    }

    fn test_shared() -> Arc<Shared> {
        let (tx, _) = broadcast::channel(16);
        Arc::new(Shared {
            tx,
            config: RwLock::new(None),
            packets: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            mode: RwLock::new("process".into()),
            sources: RwLock::new(HashMap::new()),
            controls: RwLock::new(HashMap::new()),
            host_endpoint_muted: AtomicBool::new(true),
            host_endpoint_volume_bits: AtomicU32::new(0f32.to_bits()),
            process_loopback: AtomicBool::new(true),
            opus_available: AtomicBool::new(false),
            opus_packets: AtomicU64::new(0),
            opus_bytes: AtomicU64::new(0),
        })
    }

    #[test]
    fn opus_encoder_produces_compact_decodable_packets() {
        let mut enc = OpusStreamEncoder::new(OPUS_BITRATE_BPS).expect("opus encoder init");
        let mut dec = opus1::OpusDecoder::new(SampleRate::Hz48000, Channels::Stereo).expect("opus decoder init");
        let frames = 60usize; // 600 ms
        let mut total_packet_bytes = 0usize;
        let mut decoded = Vec::<f32>::new();
        for block in 0..frames {
            let mut pcm = vec![0u8; MIX_FRAMES_PER_TICK * PROCESS_CHANNELS as usize * 2];
            for n in 0..MIX_FRAMES_PER_TICK {
                let t = (block * MIX_FRAMES_PER_TICK + n) as f32 / PROCESS_SAMPLE_RATE as f32;
                let s_l = ((t * 440.0 * std::f32::consts::TAU).sin() * 0.4 * 32767.0) as i16;
                let s_r = ((t * 660.0 * std::f32::consts::TAU).sin() * 0.4 * 32767.0) as i16;
                let i = n * 4;
                pcm[i..i + 2].copy_from_slice(&s_l.to_le_bytes());
                pcm[i + 2..i + 4].copy_from_slice(&s_r.to_le_bytes());
            }
            let pkt = enc.encode_pcm(&pcm).expect("encode").expect("packet");
            assert!(pkt.len() > 1, "packet too small: {}", pkt.len());
            assert!(pkt.len() < 600, "10 ms packet should be far smaller than 1920 B PCM, got {}", pkt.len());
            total_packet_bytes += pkt.len();
            let mut out = vec![0f32; MIX_FRAMES_PER_TICK * PROCESS_CHANNELS as usize];
            // `decode` reports frames per channel (480); output holds 480 * 2 floats.
            let samples = dec.decode(&pkt, MIX_FRAMES_PER_TICK, &mut out).expect("decode");
            assert_eq!(samples, MIX_FRAMES_PER_TICK);
            decoded.extend_from_slice(&out);
        }
        // 600 ms @ 48 kHz stereo: ~57.6 kB raw PCM vs ~7.2 kB Opus @ 96 kbps.
        let raw = frames * MIX_FRAMES_PER_TICK * 4;
        assert!(total_packet_bytes * 5 < raw, "opus {} B vs pcm {} B", total_packet_bytes, raw);
        // Skip codec delay / convergence, then verify the decoded signal is audible & aligned.
        let start = 20 * MIX_FRAMES_PER_TICK * 2;
        let tail = &decoded[start..];
        let rms = (tail.iter().map(|v| v * v).sum::<f32>() / tail.len() as f32).sqrt();
        assert!(rms > 0.15, "decoded opus RMS too low: {rms}");
    }

    #[test]
    fn opus_config_json_switches_format_and_keeps_pcm_fields() {
        let cfg = AudioConfig { sample_rate: 48000, channels: 2 };
        let pcm = cfg.to_json_for("pcm", true);
        assert_eq!(pcm["type"], "audio_config");
        assert_eq!(pcm["format"], "s16le");
        assert_eq!(pcm["codec"], "pcm");
        assert_eq!(pcm["opus_available"], true);
        assert_eq!(pcm["opus_frame_ms"], 10);
        assert_eq!(pcm["opus_bitrate_kbps"], 96);
        let opus = cfg.to_json_for("opus", true);
        assert_eq!(opus["format"], "opus");
        assert_eq!(opus["codec"], "opus");
        assert_eq!(opus["sample_rate"], 48000);
        assert_eq!(opus["channels"], 2);
        // Legacy payload remains unchanged for old clients.
        let legacy = cfg.to_json();
        assert_eq!(legacy["format"], "s16le");
        assert!(legacy.get("codec").is_none());
    }

    #[test]
    fn mixer_sums_stems_with_gain_and_mute() {
        let shared = test_shared();
        let a = Arc::new(SourceShared::new(1, "game.exe".into(), StemControl { gain: 1.0, muted: false }));
        let b = Arc::new(SourceShared::new(2, "voice.exe".into(), StemControl { gain: 0.5, muted: false }));
        shared.sources.write().insert(1, a.clone());
        shared.sources.write().insert(2, b.clone());
        let mut queues: HashMap<u32, VecDeque<i16>> = HashMap::new();
        let mut pa = VecDeque::new();
        pa.extend(std::iter::repeat(1000i16).take(MIX_FRAMES_PER_TICK * 2));
        queues.insert(1, pa);
        let mut pb = VecDeque::new();
        pb.extend(std::iter::repeat(2000i16).take(MIX_FRAMES_PER_TICK * 2));
        queues.insert(2, pb);
        let out = mix_tick(shared.clone(), &mut queues);
        assert_eq!(out.len(), MIX_FRAMES_PER_TICK * 4);
        let l = i16::from_le_bytes([out[0], out[1]]);
        assert_eq!(l, 2000); // 1000 + 2000 * 0.5
        assert!(a.peak_bits.load(Ordering::Relaxed) > 0);
        // Muting a stem removes it and leaves the other intact.
        a.muted.store(true, Ordering::Relaxed);
        for q in queues.values_mut() { q.clear(); }
        queues.get_mut(&1).unwrap().extend(std::iter::repeat(1000i16).take(MIX_FRAMES_PER_TICK * 2));
        queues.get_mut(&2).unwrap().extend(std::iter::repeat(2000i16).take(MIX_FRAMES_PER_TICK * 2));
        let out = mix_tick(shared, &mut queues);
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), 1000);
    }

    #[test]
    fn prune_keeps_root_audio_process() {
        let mut procs = HashMap::new();
        procs.insert(10, ProcInfo { ppid: 1, name: "launcher.exe".into() });
        procs.insert(20, ProcInfo { ppid: 10, name: "game.exe".into() });
        procs.insert(30, ProcInfo { ppid: 1, name: "music.exe".into() });
        let kept = prune_process_tree(vec![10, 20, 30], &procs);
        assert_eq!(kept, vec![10, 30]);
    }

    #[test]
    fn control_updates_gain_and_mute() {
        let shared = test_shared();
        let mut s = SourceShared::new(7, "Game.exe".into(), StemControl { gain: 1.0, muted: false });
        s.pid = 7;
        let src = Arc::new(s);
        shared.sources.write().insert(7, src.clone());
        let stream = AudioStream { shared: shared.clone() };
        let v = stream.handle_control(&json!({"pid": 7, "gain": 1.5, "muted": true})).unwrap();
        assert_eq!(v["sources"][0]["gain"], 1.5);
        assert_eq!(v["sources"][0]["muted"], true);
        assert!((src.gain() - 1.5).abs() < 1e-6);
        assert!(src.muted.load(Ordering::Relaxed));
        assert!(stream.handle_control(&json!({"reset": true})).is_ok());
        assert!((src.gain() - 1.0).abs() < 1e-6);
        assert!(!src.muted.load(Ordering::Relaxed));
        assert!(stream.handle_control(&json!({"pid": 999, "gain": 0.5})).is_err());
    }
}