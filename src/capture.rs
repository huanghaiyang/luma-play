//! Screen / window capture pipeline.
//!
//! Frames are captured with Windows Graphics Capture (via `windows-capture`), scaled and
//! converted to NV12 on a dedicated high-priority worker thread, then encoded to H.264 by
//! the Media Foundation encoder MFT. Every encoded access unit is packaged as a single
//! `moof` + `mdat` fragment and broadcast immediately to browser clients, which append
//! fragments to a Media Source Extensions `SourceBuffer`.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Condvar, Mutex, RwLock};
use rayon::prelude::*;
use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::gpu_convert::{GpuNv12Converter, GpuNv12Frame};
use crate::h264::{self, EncodedPacket, H264Encoder};
use crate::hw_encode::{native_backend_for, NativeBackend, NativeH264Encoder};
use crate::models::{CaptureTarget, EncoderConfig, EncoderPreference};
use crate::winutil::{self, TargetGeometry};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, MinimumUpdateIntervalSettings,
    SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

pub type CaptureError = Box<dyn std::error::Error + Send + Sync>;
type SessionControl = CaptureControl<CaptureSession, CaptureError>;

/// Stream initialization segment for a single H.264 encoder session.
pub struct StreamInit {
    /// Monotonic stream id; increments whenever the encoder is recreated.
    pub stream_id: u32,
    pub width: u16,
    pub height: u16,
    pub fps: u32,
    pub bitrate: u32,
    /// `ftyp` + `moov` (including `avcC`) consumed by MSE when opening the SourceBuffer.
    pub init: Vec<u8>,
}

/// One encoded H.264 access unit wrapped in a single-sample fMP4 fragment.
pub struct EncodedFrame {
    pub stream_id: u32,
    /// Monotonic per-stream fragment sequence number.
    pub seq: u32,
    /// Unix epoch milliseconds when the fragment was produced.
    pub ts_ms: u64,
    pub keyframe: bool,
    /// Concatenated `moof` + `mdat` boxes ready to append to a SourceBuffer.
    pub payload: Vec<u8>,
}

#[derive(Clone)]
pub enum StreamEvent {
    Init(Arc<StreamInit>),
    Frame(Arc<EncodedFrame>),
}

pub struct ClientBacklog {
    pub init: Option<Arc<StreamInit>>,
    pub frames: Vec<Arc<EncodedFrame>>,
}

struct StreamCache {
    init: Option<Arc<StreamInit>>,
    /// Fragments from the most recent keyframe up to the newest frame.
    gop: Vec<Arc<EncodedFrame>>,
}

#[derive(Clone, Debug)]
pub struct CaptureSnapshot {
    pub state: String,
    pub message: String,
    pub target_label: String,
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub encode_ms: f32,
    pub readback_ms: f32,
    pub frame_seq: u64,
    pub bitrate_kbps: u32,
    pub encoder: String,
    /// "nvenc" | "amf" | "mft" — which backend produced the latest frame.
    pub encoder_backend: String,
    /// "gpu-zero-copy" when the encoder consumed the D3D11 NV12 texture directly,
    /// "gpu" when the D3D11 shader converts and reads back NV12 for MFT, "cpu" otherwise.
    pub convert_path: String,
    /// Live adaptive bitrate multiplier (1.0 = configured target, drops under congestion).
    pub adaptive_scale: f32,
    /// Number of times a slow client triggered an adaptive bitrate reduction.
    pub congestion_events: u64,
}

impl Default for CaptureSnapshot {
    fn default() -> Self {
        Self {
            state: "idle".to_string(),
            message: "尚未开始画面采集".to_string(),
            target_label: String::new(),
            width: 0,
            height: 0,
            source_width: 0,
            source_height: 0,
            encode_ms: 0.0,
            readback_ms: 0.0,
            frame_seq: 0,
            bitrate_kbps: 0,
            encoder: String::new(),
            encoder_backend: String::new(),
            convert_path: String::new(),
            adaptive_scale: 1.0,
            congestion_events: 0,
        }
    }
}

impl CaptureSnapshot {
    pub fn to_json(&self, cfg: &EncoderConfig) -> Value {
        json!({
            "state": self.state,
            "message": self.message,
            "target_label": self.target_label,
            "width": self.width,
            "height": self.height,
            "source_width": self.source_width,
            "source_height": self.source_height,
            "encode_ms": (self.encode_ms * 10.0).round() / 10.0,
            "readback_ms": (self.readback_ms * 10.0).round() / 10.0,
            "frame_seq": self.frame_seq,
            "codec": "h264",
            "bitrate_kbps": self.bitrate_kbps,
            "encoder": self.encoder,
            "encoder_backend": self.encoder_backend,
            "encoder_preference": cfg.encoder.as_str(),
            "zero_copy": self.convert_path == "gpu-zero-copy",
            "convert": self.convert_path,
            "fps_limit": cfg.fps,
            "max_width": cfg.max_width,
            "quality": cfg.quality,
            "adaptive_scale": (self.adaptive_scale * 100.0).round() / 100.0,
            "congestion_events": self.congestion_events,
            "auto_bitrate": cfg.auto_bitrate,
        })
    }
}

/// Host-side adaptive bitrate state. When a client falls behind the live broadcast queue
/// (slow Wi-Fi / congested link), the target bitrate steps down; after a quiet period it
/// recovers gradually to the configured quality target.
struct AdaptiveRate {
    scale: f32,
    congestion_events: u64,
    last_congestion: Option<Instant>,
    last_step: Instant,
}

impl AdaptiveRate {
    fn new() -> Self {
        Self {
            scale: 1.0,
            congestion_events: 0,
            last_congestion: None,
            last_step: Instant::now(),
        }
    }

    fn reset(&mut self) {
        self.scale = 1.0;
        self.congestion_events = 0;
        self.last_congestion = None;
        self.last_step = Instant::now();
    }

    fn note_congestion(&mut self, now: Instant) -> bool {
        // Collapse bursts of Lagged events from one backlog stall into one reduction step.
        if self.last_congestion.map(|t| now.duration_since(t) < Duration::from_millis(500)).unwrap_or(false) {
            return false;
        }
        self.last_congestion = Some(now);
        let next = (self.scale * 0.78).max(0.35);
        let changed = next < self.scale - 0.001;
        self.scale = next;
        self.last_step = now;
        if changed {
            self.congestion_events += 1;
        }
        changed
    }

    fn tick(&mut self, now: Instant) -> f32 {
        if self.scale < 1.0 {
            let quiet = self.last_congestion.map(|t| now.duration_since(t) >= Duration::from_secs(5)).unwrap_or(true);
            if quiet && now.duration_since(self.last_step) >= Duration::from_millis(500) {
                self.scale = (self.scale + 0.05).min(1.0);
                self.last_step = now;
            }
        }
        self.scale
    }
}

pub struct CaptureShared {
    pub config: RwLock<EncoderConfig>,
    pub active_clients: AtomicUsize,
    stream_tx: broadcast::Sender<StreamEvent>,
    stream_cache: Mutex<StreamCache>,
    next_stream_id: AtomicU32,
    restart_encoder: AtomicBool,
    force_keyframe: AtomicBool,
    /// Rate-limits keyframe requests so a congested client cannot turn every frame into
    /// an IDR (which would spike bitrate and make congestion worse).
    last_keyframe_request: Mutex<Option<Instant>>,
    frame_seq: AtomicU64,
    snapshot: RwLock<CaptureSnapshot>,
    geometry: RwLock<Option<TargetGeometry>>,
    events: broadcast::Sender<String>,
    adaptive: Mutex<AdaptiveRate>,
    last_frame_at: Mutex<Option<Instant>>,
}

impl CaptureShared {
    fn config_snapshot(&self) -> EncoderConfig {
        *self.config.read()
    }

    fn broadcast_capture(&self) {
        let cfg = self.config_snapshot();
        let snap = self.snapshot.read().clone();
        let msg = json!({
            "type": "capture_state",
            "capture": snap.to_json(&cfg),
        });
        let _ = self.events.send(msg.to_string());
    }

    fn publish_init(&self, init: StreamInit) {
        let init = Arc::new(init);
        {
            let mut cache = self.stream_cache.lock();
            cache.init = Some(init.clone());
            cache.gop.clear();
        }
        let _ = self.stream_tx.send(StreamEvent::Init(init));
    }

    fn publish(&self, frame: EncodedFrame) {
        let seq = self.frame_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let frame = Arc::new(frame);
        {
            let mut cache = self.stream_cache.lock();
            if frame.keyframe {
                cache.gop.clear();
            }
            // Bound the cache so a stalled keyframe interval cannot grow memory without limit.
            if cache.gop.len() >= 240 {
                cache.gop.remove(0);
            }
            cache.gop.push(frame.clone());
        }
        *self.last_frame_at.lock() = Some(Instant::now());
        {
            let mut snap = self.snapshot.write();
            snap.frame_seq = seq;
        }
        let _ = self.stream_tx.send(StreamEvent::Frame(frame));
    }

    fn clear_stream(&self) {
        let mut cache = self.stream_cache.lock();
        cache.init = None;
        cache.gop.clear();
        drop(cache);
        self.reset_adaptive();
        self.restart_encoder.store(true, Ordering::Relaxed);
    }

    fn reset_adaptive(&self) {
        self.adaptive.lock().reset();
    }

    fn adaptive_tick(&self) -> (f32, u64) {
        let cfg = self.config_snapshot();
        if !cfg.auto_bitrate {
            let state = self.adaptive.lock();
            return (1.0, state.congestion_events);
        }
        let now = Instant::now();
        let mut state = self.adaptive.lock();
        let before = state.scale;
        let scale = state.tick(now);
        if scale != before {
            if scale >= 1.0 {
                tracing::info!("adaptive bitrate recovered to 100%");
            } else {
                tracing::debug!("adaptive bitrate recover -> {:.0}%", scale * 100.0);
            }
        }
        (scale, state.congestion_events)
    }

    /// A client's broadcast receiver lagged behind: the link cannot keep up with the
    /// configured bitrate. Step the encoder target down for all clients.
    fn note_congestion(&self) -> f32 {
        if !self.config_snapshot().auto_bitrate {
            return 1.0;
        }
        let now = Instant::now();
        let mut state = self.adaptive.lock();
        let changed = state.note_congestion(now);
        let scale = state.scale;
        if changed {
            tracing::info!(
                "adaptive bitrate: congestion #{} -> target {:.0}%",
                state.congestion_events,
                scale * 100.0
            );
        }
        scale
    }

    fn recently_active(&self, window: Duration) -> bool {
        self.last_frame_at
            .lock()
            .map(|t| t.elapsed() < window)
            .unwrap_or(false)
    }

    fn client_backlog(&self) -> ClientBacklog {
        let cache = self.stream_cache.lock();
        ClientBacklog {
            init: cache.init.clone(),
            frames: cache.gop.clone(),
        }
    }

    /// Ask the encode worker to emit an IDR on its next encoded frame. Requests are
    /// coalesced within a 400 ms window to avoid an IDR storm when several lagged
    /// subscriptions or clients ask at once.
    fn request_keyframe(&self) {
        let now = Instant::now();
        {
            let mut last = self.last_keyframe_request.lock();
            if let Some(t) = *last {
                if now.duration_since(t) < Duration::from_millis(400) {
                    return;
                }
            }
            *last = Some(now);
        }
        self.force_keyframe.store(true, Ordering::Relaxed);
    }
}

/// Sampling tables for bilinear downscaling. Rebuilt only when the dimensions change so
/// per-frame work stays focused on pixel blending.
struct ResizePlan {
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    xmap: Vec<(usize, usize, i32)>,
    ymap: Vec<(usize, usize, i32)>,
}

impl ResizePlan {
    fn new(sw: usize, sh: usize, dw: usize, dh: usize) -> Self {
        let build = |src_len: usize, dst_len: usize| -> Vec<(usize, usize, i32)> {
            let scale = src_len as f32 / dst_len as f32;
            (0..dst_len)
                .map(|d| {
                    let s = ((d as f32 + 0.5) * scale - 0.5).clamp(0.0, (src_len - 1) as f32);
                    let i0 = s.floor() as usize;
                    let i1 = (i0 + 1).min(src_len - 1);
                    let f = ((s - i0 as f32) * 256.0).round() as i32;
                    (i0, i1, f)
                })
                .collect()
        };
        Self {
            sw,
            sh,
            dw,
            dh,
            xmap: build(sw, dw),
            ymap: build(sh, dh),
        }
    }
}

#[inline(always)]
fn blend_channel(
    src: &[u8],
    o00: usize,
    o01: usize,
    o10: usize,
    o11: usize,
    ifx: i32,
    fx: i32,
    ify: i32,
    fy: i32,
    c: usize,
) -> u8 {
    // SAFETY: offsets are derived from in-bounds dimensions by `ResizePlan`.
    unsafe {
        let p00 = *src.get_unchecked(o00 + c) as i32;
        let p01 = *src.get_unchecked(o01 + c) as i32;
        let p10 = *src.get_unchecked(o10 + c) as i32;
        let p11 = *src.get_unchecked(o11 + c) as i32;
        let top = p00 * ifx + p01 * fx;
        let bottom = p10 * ifx + p11 * fx;
        ((top * ify + bottom * fy + 32768) >> 16) as u8
    }
}

/// Bilinear RGBA -> RGB downscaler with 8-bit fixed point weights. Writes straight into a
/// fresh output row range so multiple rows can be processed in parallel.
fn resize_rows(src: &[u8], plan: &ResizePlan, dst: &mut [u8], y_start: usize, y_end: usize) {
    let row_stride = plan.sw * 4;
    let out_stride = plan.dw * 3;
    for dy in y_start..y_end {
        let (y0, y1, fy) = plan.ymap[dy];
        let ify = 256 - fy;
        let row0 = y0 * row_stride;
        let row1 = y1 * row_stride;
        let out_row = (dy - y_start) * out_stride;
        for dx in 0..plan.dw {
            let (x0, x1, fx) = plan.xmap[dx];
            let ifx = 256 - fx;
            let o00 = row0 + x0 * 4;
            let o01 = row0 + x1 * 4;
            let o10 = row1 + x0 * 4;
            let o11 = row1 + x1 * 4;
            let out = out_row + dx * 3;
            let r = blend_channel(src, o00, o01, o10, o11, ifx, fx, ify, fy, 0);
            let g = blend_channel(src, o00, o01, o10, o11, ifx, fx, ify, fy, 1);
            let b = blend_channel(src, o00, o01, o10, o11, ifx, fx, ify, fy, 2);
            // SAFETY: `out + 2` is inside the row slice of `dst`.
            unsafe {
                *dst.get_unchecked_mut(out) = r;
                *dst.get_unchecked_mut(out + 1) = g;
                *dst.get_unchecked_mut(out + 2) = b;
            }
        }
    }
}

const MAX_ENC_THREADS: usize = 12;

fn resize_rgb(pool: Option<&rayon::ThreadPool>, src: &[u8], plan: &ResizePlan, dst: &mut Vec<u8>, threads: usize) {
    dst.resize(plan.dw * plan.dh * 3, 0);
    let workers = threads.min(MAX_ENC_THREADS).min(plan.dh / 32).max(1);
    if workers <= 1 {
        resize_rows(src, plan, dst, 0, plan.dh);
        return;
    }
    let rows_per_chunk = (plan.dh + workers - 1) / workers;
    let out_stride = plan.dw * 3;
    if let Some(pool) = pool {
        pool.install(|| {
            dst.par_chunks_mut(rows_per_chunk * out_stride)
                .enumerate()
                .for_each(|(ci, chunk)| {
                    let rows = chunk.len() / out_stride;
                    let start = ci * rows_per_chunk;
                    resize_rows(src, plan, chunk, start, start + rows);
                });
        });
        return;
    }
    // Fallback when no worker pool is available: process chunks sequentially.
    for (ci, chunk) in dst.chunks_mut(rows_per_chunk * out_stride).enumerate() {
        let rows = chunk.len() / out_stride;
        let start = ci * rows_per_chunk;
        resize_rows(src, plan, chunk, start, start + rows);
    }
}

pub fn output_dimensions(sw: u32, sh: u32, max_width: u32) -> (u32, u32) {
    if max_width == 0 || sw <= max_width {
        // H.264 4:2:0 (NV12) requires even frame dimensions.
        return ((sw.max(2)) & !1, (sh.max(2)) & !1);
    }
    let dw = (max_width.max(640) & !1).max(2);
    let dh = (((sh as u64 * dw as u64 + sw as u64 / 2) / sw as u64) as u32).max(2) & !1;
    (dw, dh)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct EncoderKey {
    dw: u32,
    dh: u32,
    fps: u32,
    backend: Option<NativeBackend>,
}

struct EncodedChunk {
    init: Option<StreamInit>,
    frames: Vec<EncodedFrame>,
    width: u16,
    height: u16,
    bitrate: u32,
    encoder_name: String,
    backend: &'static str,
    zero_copy: bool,
    /// Non-empty when the native encoder failed and this frame was skipped while switching to MFT.
    fallback_reason: Option<String>,
}

/// Either the Media Foundation inbox encoder (CPU NV12 input) or a native GPU SDK encoder
/// that consumes the D3D11 NV12 texture directly.
enum ActiveH264Encoder {
    Mft(H264Encoder),
    Native(NativeH264Encoder),
}

impl ActiveH264Encoder {
    fn encoder_name(&self) -> &str {
        match self {
            Self::Mft(e) => e.encoder_name(),
            Self::Native(e) => e.encoder_name(),
        }
    }

    fn backend_str(&self) -> &'static str {
        match self {
            Self::Mft(_) => "mft",
            Self::Native(e) => e.backend().as_str(),
        }
    }

    fn bitrate(&self) -> u32 {
        match self {
            Self::Mft(e) => e.bitrate(),
            Self::Native(e) => e.bitrate(),
        }
    }

    fn set_bitrate(&mut self, bitrate: u32) -> bool {
        match self {
            Self::Mft(e) => e.set_bitrate(bitrate),
            Self::Native(e) => e.set_bitrate(bitrate),
        }
    }

    fn force_keyframe(&mut self) {
        match self {
            Self::Mft(e) => e.force_keyframe(),
            Self::Native(e) => e.force_keyframe(),
        }
    }

    fn frame_dur_ticks(&self) -> u64 {
        match self {
            Self::Mft(e) => e.frame_dur_ticks(),
            Self::Native(e) => e.frame_dur_ticks(),
        }
    }

    fn init_segment_owned(&self) -> Option<Vec<u8>> {
        match self {
            Self::Mft(e) => e.init_segment().map(|s| s.to_vec()),
            Self::Native(e) => e.init_segment(),
        }
    }

    fn codec_string(&self) -> Option<String> {
        match self {
            Self::Mft(e) => e.codec_string(),
            Self::Native(e) => e.codec_string(),
        }
    }
}

/// Scaling + NV12 conversion + H.264 encoding. Owned exclusively by the encode worker thread.
struct VideoFrameEncoder {
    threads: usize,
    pool: Option<rayon::ThreadPool>,
    resized: Vec<u8>,
    plan: Option<ResizePlan>,
    nv12: Vec<u8>,
    encoder: Option<ActiveH264Encoder>,
    key: Option<EncoderKey>,
    stream_id: u32,
    next_seq: u32,
    next_decode_ticks: u64,
    init_published: bool,
    /// Consumed on the next encoded frame so a client can request a fresh IDR.
    force_keyframe_pending: bool,
}

impl VideoFrameEncoder {
    fn new() -> Self {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, MAX_ENC_THREADS);
        let pool = if threads > 1 {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .thread_name(|i| format!("luma-enc-{i}"))
                .build()
                .ok()
        } else {
            None
        };
        Self {
            threads,
            pool,
            resized: Vec::new(),
            plan: None,
            nv12: Vec::new(),
            encoder: None,
            key: None,
            stream_id: 0,
            next_seq: 1,
            next_decode_ticks: 0,
            init_published: false,
            force_keyframe_pending: false,
        }
    }

    fn reset(&mut self) {
        self.encoder = None;
        self.key = None;
        self.init_published = false;
    }

    fn ensure_mft_encoder(
        &mut self,
        dw: u32,
        dh: u32,
        fps: u32,
        bitrate: u32,
        next_stream_id: &AtomicU32,
        force_reset: bool,
    ) -> Result<(), String> {
        let key = EncoderKey {
            dw,
            dh,
            fps,
            backend: None,
        };
        if force_reset || self.key != Some(key) || !matches!(self.encoder, Some(ActiveH264Encoder::Mft(_))) {
            self.reset();
            let sid = next_stream_id.fetch_add(1, Ordering::Relaxed).wrapping_add(1).max(1);
            let enc = H264Encoder::new(dw, dh, fps, bitrate)?;
            tracing::info!(
                "H.264 encoder ready: stream={sid} {}x{}@{fps} {} kbps encoder=\"{}\"",
                dw,
                dh,
                bitrate / 1000,
                enc.encoder_name(),
            );
            self.encoder = Some(ActiveH264Encoder::Mft(enc));
            self.key = Some(key);
            self.stream_id = sid;
            self.next_seq = 1;
            self.next_decode_ticks = 0;
            self.init_published = false;
        } else if let Some(enc) = self.encoder.as_mut() {
            if enc.bitrate() != bitrate && !enc.set_bitrate(bitrate) {
                tracing::warn!("H.264 编码器拒绝在线码率更新到 {} kbps", bitrate / 1000);
            }
        }
        Ok(())
    }

    /// Build the fMP4 init segment and wrap encoded access units into fragments (shared by
    /// the MFT and native GPU encoder paths).
    fn finalize_packets(
        &mut self,
        packets: Vec<EncodedPacket>,
        dw: u32,
        dh: u32,
        fps: u32,
        bitrate: u32,
        backend: &'static str,
        zero_copy: bool,
    ) -> EncodedChunk {
        let enc = self.encoder.as_ref().expect("encoder exists");
        let encoder_name = enc.encoder_name().to_string();
        let mut init_out = None;
        if !self.init_published {
            if let Some(init) = enc.init_segment_owned() {
                init_out = Some(StreamInit {
                    stream_id: self.stream_id,
                    width: dw as u16,
                    height: dh as u16,
                    fps,
                    bitrate,
                    init,
                });
                if let Some(codec) = enc.codec_string() {
                    tracing::info!(
                        "H.264 stream {} ready: codec={} {}x{}@{fps} target={} kbps encoder=\"{}\" zero_copy={zero_copy}",
                        self.stream_id,
                        codec,
                        dw,
                        dh,
                        bitrate / 1000,
                        encoder_name
                    );
                }
                self.init_published = true;
            }
        }
        let dur = enc.frame_dur_ticks();
        let ts_ms = now_ms();
        let mut frames = Vec::with_capacity(packets.len());
        for p in packets {
            let ticks = self.next_decode_ticks;
            self.next_decode_ticks = self.next_decode_ticks.saturating_add(dur);
            let seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1).max(1);
            let payload = h264::build_fragment(seq, ticks, dur, &p.avcc, p.keyframe);
            frames.push(EncodedFrame {
                stream_id: self.stream_id,
                seq,
                ts_ms,
                keyframe: p.keyframe,
                payload,
            });
        }
        EncodedChunk {
            init: init_out,
            frames,
            width: dw as u16,
            height: dh as u16,
            bitrate,
            encoder_name,
            backend,
            zero_copy,
            fallback_reason: None,
        }
    }

    /// Feed a prepared, tightly packed NV12 frame to the MFT encoder.
    fn encode_prepared(
        &mut self,
        nv12: &[u8],
        dw: u32,
        dh: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<EncodedChunk, String> {
        if self.force_keyframe_pending {
            self.force_keyframe_pending = false;
            if let Some(enc) = self.encoder.as_mut() {
                enc.force_keyframe();
            }
        }
        let res = match self.encoder.as_mut().expect("encoder exists") {
            ActiveH264Encoder::Mft(enc) => enc.encode(nv12),
            ActiveH264Encoder::Native(_) => return Err("内部错误：原生编码器收到 CPU NV12 帧".to_string()),
        };
        let packets = match res {
            Ok(p) => p,
            Err(e) => {
                self.reset();
                return Err(e);
            }
        };
        Ok(self.finalize_packets(packets, dw, dh, fps, bitrate, "mft", false))
    }

    /// CPU fallback path: resize RGBA -> RGB and convert to NV12 before encoding.
    fn encode(
        &mut self,
        src: &[u8],
        sw: u32,
        sh: u32,
        cfg: &EncoderConfig,
        bitrate_scale: f32,
        next_stream_id: &AtomicU32,
        force_reset: bool,
    ) -> Result<EncodedChunk, String> {
        let (dw, dh) = output_dimensions(sw, sh, cfg.max_width);
        if dw == 0 || dh == 0 || dw > u16::MAX as u32 || dh > u16::MAX as u32 {
            return Err(format!("不支持的画面尺寸 {}×{}", sw, sh));
        }
        let fps = cfg.fps.clamp(15, 120);
        let base_bitrate = h264::bitrate_for(dw, dh, fps, cfg.quality as u32);
        let bitrate = ((base_bitrate as f64 * bitrate_scale as f64).round() as u32).max(300_000);
        self.ensure_mft_encoder(dw, dh, fps, bitrate, next_stream_id, force_reset)?;

        let scaled = dw != sw || dh != sh;
        let (pixels, bpp) = if scaled {
            let (sw_u, sh_u, dw_u, dh_u) = (sw as usize, sh as usize, dw as usize, dh as usize);
            let needs_plan = !matches!(
                &self.plan,
                Some(p) if p.sw == sw_u && p.sh == sh_u && p.dw == dw_u && p.dh == dh_u
            );
            if needs_plan {
                self.plan = Some(ResizePlan::new(sw_u, sh_u, dw_u, dh_u));
            }
            let plan = self.plan.as_ref().expect("resize plan initialized");
            resize_rgb(self.pool.as_ref(), src, plan, &mut self.resized, self.threads);
            (&self.resized[..], 3usize)
        } else {
            (src, 4usize)
        };
        let nv12_len = (dw * dh * 3 / 2) as usize;
        if self.nv12.len() != nv12_len {
            self.nv12.resize(nv12_len, 128);
        }
        h264::convert_to_nv12(
            self.pool.as_ref(),
            pixels,
            bpp,
            dw as usize,
            dh as usize,
            &mut self.nv12,
        );
        let nv12_buf = std::mem::take(&mut self.nv12);
        let result = self.encode_prepared(&nv12_buf, dw, dh, fps, bitrate);
        self.nv12 = nv12_buf;
        result
    }

    /// GPU readback path: the capture callback already produced a scaled NV12 frame with the
    /// D3D11 pixel shader, so the worker only performs the MFT H.264 encode itself.
    fn encode_nv12(
        &mut self,
        nv12: &[u8],
        dw: u32,
        dh: u32,
        cfg: &EncoderConfig,
        bitrate_scale: f32,
        next_stream_id: &AtomicU32,
        force_reset: bool,
    ) -> Result<EncodedChunk, String> {
        let expected = (dw as usize) * (dh as usize) * 3 / 2;
        if dw == 0 || dh == 0 || dw > u16::MAX as u32 || dh > u16::MAX as u32 || nv12.len() < expected {
            return Err(format!("NV12 画面尺寸无效：{dw}×{dh}, {} bytes", nv12.len()));
        }
        let fps = cfg.fps.clamp(15, 120);
        let base_bitrate = h264::bitrate_for(dw, dh, fps, cfg.quality as u32);
        let bitrate = ((base_bitrate as f64 * bitrate_scale as f64).round() as u32).max(300_000);
        self.ensure_mft_encoder(dw, dh, fps, bitrate, next_stream_id, force_reset)?;
        self.encode_prepared(&nv12[..expected], dw, dh, fps, bitrate)
    }

    /// Zero-copy path: encode a pooled D3D11 NV12 texture with NVENC or AMF. On SDK init or
    /// encode failure the native path is marked unavailable, this frame is skipped, and the
    /// callback switches the next frame to GPU readback + MFT (no error storm).
    #[allow(clippy::too_many_arguments)]
    fn encode_gpu_texture(
        &mut self,
        frame: &GpuNv12Frame,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        vendor_id: Option<u32>,
        cfg: &EncoderConfig,
        bitrate_scale: f32,
        next_stream_id: &AtomicU32,
        force_reset: bool,
        native_unavailable: &AtomicBool,
    ) -> Result<EncodedChunk, String> {
        let dw = frame.width();
        let dh = frame.height();
        if dw == 0 || dh == 0 || dw > u16::MAX as u32 || dh > u16::MAX as u32 {
            return Err(format!("GPU 画面尺寸无效：{dw}×{dh}"));
        }
        let fps = cfg.fps.clamp(15, 120);
        let base_bitrate = h264::bitrate_for(dw, dh, fps, cfg.quality as u32);
        let bitrate = ((base_bitrate as f64 * bitrate_scale as f64).round() as u32).max(300_000);
        let Some(backend) = native_backend_for(cfg.encoder, vendor_id) else {
            native_unavailable.store(true, Ordering::Relaxed);
            return Ok(self.skip_fallback_chunk(dw, dh, bitrate, "当前编码偏好未启用原生硬件编码，回退 Media Foundation"));
        };
        let key = EncoderKey {
            dw,
            dh,
            fps,
            backend: Some(backend),
        };
        if force_reset || self.key != Some(key) || !matches!(self.encoder, Some(ActiveH264Encoder::Native(_))) {
            self.reset();
            let sid = next_stream_id.fetch_add(1, Ordering::Relaxed).wrapping_add(1).max(1);
            match NativeH264Encoder::new(backend, device, context, dw, dh, fps, bitrate) {
                Ok(enc) => {
                    tracing::info!(
                        "H.264 native encoder ready: stream={sid} {}x{}@{fps} {} kbps encoder=\"{}\" zero_copy=true",
                        dw,
                        dh,
                        bitrate / 1000,
                        enc.encoder_name()
                    );
                    self.encoder = Some(ActiveH264Encoder::Native(enc));
                    self.key = Some(key);
                    self.stream_id = sid;
                    self.next_seq = 1;
                    self.next_decode_ticks = 0;
                    self.init_published = false;
                }
                Err(e) => {
                    tracing::warn!("{} 初始化失败，回退 Media Foundation: {e}", backend.display_name());
                    native_unavailable.store(true, Ordering::Relaxed);
                    self.reset();
                    return Ok(self.skip_fallback_chunk(
                        dw,
                        dh,
                        bitrate,
                        &format!("{} 初始化失败，已回退 Media Foundation：{e}", backend.display_name()),
                    ));
                }
            }
        } else if let Some(enc) = self.encoder.as_mut() {
            if enc.bitrate() != bitrate && !enc.set_bitrate(bitrate) {
                tracing::warn!("H.264 原生编码器拒绝在线码率更新到 {} kbps", bitrate / 1000);
            }
        }
        if self.force_keyframe_pending {
            self.force_keyframe_pending = false;
            if let Some(enc) = self.encoder.as_mut() {
                enc.force_keyframe();
            }
        }
        let res = match self.encoder.as_mut().expect("encoder exists") {
            ActiveH264Encoder::Native(enc) => enc.encode_texture(frame.texture()),
            ActiveH264Encoder::Mft(_) => return Err("内部错误：MFT 编码器收到 GPU 纹理".to_string()),
        };
        let packets = match res {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("{} 编码失败，回退 Media Foundation: {e}", backend.display_name());
                native_unavailable.store(true, Ordering::Relaxed);
                self.reset();
                return Ok(self.skip_fallback_chunk(
                    dw,
                    dh,
                    bitrate,
                    &format!("{} 编码失败，已回退 Media Foundation：{e}", backend.display_name()),
                ));
            }
        };
        Ok(self.finalize_packets(packets, dw, dh, fps, bitrate, backend.as_str(), true))
    }

    fn skip_fallback_chunk(&self, dw: u32, dh: u32, bitrate: u32, reason: &str) -> EncodedChunk {
        EncodedChunk {
            init: None,
            frames: Vec::new(),
            width: dw as u16,
            height: dh as u16,
            bitrate,
            encoder_name: reason.to_string(),
            backend: "mft",
            zero_copy: false,
            fallback_reason: Some(reason.to_string()),
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// D3D11 handles required to create the native encoder on its own thread.
struct NativeDeviceCtx {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vendor_id: Option<u32>,
}

/// Raw pixels handed from the WGC callback thread to the dedicated encode worker.
struct PendingFrame {
    width: u32,
    height: u32,
    data: Vec<u8>,
    readback_ms: f32,
    /// When set, `data` already holds tightly packed NV12 at these target dimensions
    /// (produced by the GPU converter); otherwise it is RGBA at `width`×`height`.
    nv12_dims: Option<(u32, u32)>,
    /// When set, the frame is a pooled D3D11 NV12 texture for the zero-copy NVENC/AMF path;
    /// `data` is empty in that case.
    gpu: Option<GpuNv12Frame>,
    native_ctx: Option<NativeDeviceCtx>,
}

struct WorkerState {
    pending: Option<PendingFrame>,
    /// Recycled pixel buffers (callback and encoder never allocate per frame after warmup).
    spare: Vec<Vec<u8>>,
    stop: bool,
}

struct WorkerShared {
    state: Mutex<WorkerState>,
    ready: Condvar,
    /// Set by the worker when native NVENC/AMF initialization or encoding fails; the capture
    /// callback then returns to the GPU-readback + MFT path for this session.
    native_unavailable: AtomicBool,
}

/// Owns the encoder and runs on its own thread so the Windows Graphics Capture callback
/// returns immediately after handing off the frame. Keeping encode work off the WGC callback
/// thread prevents missed compositor frames (which otherwise caps a 60 Hz source at ~30 fps).
struct EncodeWorker {
    shared: Arc<CaptureShared>,
    worker_shared: Arc<WorkerShared>,
    encoder: VideoFrameEncoder,
    last_encode: Option<Instant>,
    last_error_report: Option<Instant>,
    last_pref: Option<EncoderPreference>,
}

impl EncodeWorker {
    fn new(shared: Arc<CaptureShared>, worker_shared: Arc<WorkerShared>) -> Self {
        Self {
            shared,
            worker_shared,
            encoder: VideoFrameEncoder::new(),
            last_encode: None,
            last_error_report: None,
            last_pref: None,
        }
    }

    fn report_error(&mut self, message: String) {
        let now = Instant::now();
        if self.last_error_report.map(|t| now.duration_since(t) < Duration::from_millis(500)).unwrap_or(false) {
            return;
        }
        self.last_error_report = Some(now);
        {
            let mut snap = self.shared.snapshot.write();
            snap.state = "error".to_string();
            snap.message = message;
        }
        self.shared.broadcast_capture();
    }

    /// Encode one raw frame into H.264 fragments and broadcast them to clients.
    fn handle(&mut self, job: PendingFrame) -> Option<Vec<u8>> {
        let PendingFrame {
            width: fw,
            height: fh,
            data,
            readback_ms,
            nv12_dims,
            gpu,
            native_ctx,
        } = job;
        let active = self.shared.active_clients.load(Ordering::Relaxed) > 0;
        let cfg = self.shared.config_snapshot();
        if self.last_pref != Some(cfg.encoder) {
            self.last_pref = Some(cfg.encoder);
            self.worker_shared.native_unavailable.store(false, Ordering::Relaxed);
        }

        // Throttle live encoding to the configured FPS limit. A few ms of jitter tolerance
        // keeps a 60 Hz compositor source from alternating drops (which would cut throughput
        // to 30 fps when a frame arrives a hair under the nominal 16.67 ms interval), while
        // still rejecting 75 Hz+ sources that exceed the configured limit.
        if active {
            if let Some(last) = self.last_encode {
                let interval = Duration::from_secs_f64(1.0 / cfg.fps.clamp(15, 120) as f64);
                let tolerance = Duration::from_millis(3).min(interval.mul_f64(0.2));
                if last.elapsed() + tolerance < interval {
                    return Some(data);
                }
            }
        }

        if !active {
            // Nobody is watching: stop encoding (and release the Media Foundation transform).
            // A client connecting later triggers a fresh encoder with a new init segment
            // and an immediate IDR keyframe.
            if self.encoder.encoder.is_some() {
                self.encoder.reset();
            }
            self.encoder.force_keyframe_pending = false;
            self.shared.force_keyframe.store(false, Ordering::Relaxed);
            self.last_encode = None;
            let mut changed = false;
            {
                let mut snap = self.shared.snapshot.write();
                if snap.state != "running" {
                    snap.state = "running".to_string();
                    snap.message = "正在捕获画面".to_string();
                    changed = true;
                }
                if snap.source_width != fw || snap.source_height != fh {
                    snap.source_width = fw;
                    snap.source_height = fh;
                    changed = true;
                }
                snap.readback_ms = if snap.readback_ms <= 0.0 {
                    readback_ms
                } else {
                    snap.readback_ms * 0.75 + readback_ms * 0.25
                };
            }
            if changed {
                self.shared.broadcast_capture();
            }
            return Some(data);
        }

        let restart = self.shared.restart_encoder.swap(false, Ordering::Relaxed);
        if self.shared.force_keyframe.swap(false, Ordering::Relaxed) {
            self.encoder.force_keyframe_pending = true;
        }
        let (bitrate_scale, congestion_events) = self.shared.adaptive_tick();
        let started = Instant::now();
        let result = if let (Some(gpu_frame), Some(ctx)) = (gpu, native_ctx) {
            self.encoder.encode_gpu_texture(
                &gpu_frame,
                &ctx.device,
                &ctx.context,
                ctx.vendor_id,
                &cfg,
                bitrate_scale,
                &self.shared.next_stream_id,
                restart,
                &self.worker_shared.native_unavailable,
            )
        } else if let Some((nw, nh)) = nv12_dims {
            self.encoder.encode_nv12(
                &data,
                nw,
                nh,
                &cfg,
                bitrate_scale,
                &self.shared.next_stream_id,
                restart,
            )
        } else {
            self.encoder.encode(
                &data,
                fw,
                fh,
                &cfg,
                bitrate_scale,
                &self.shared.next_stream_id,
                restart,
            )
        };
        match result {
            Ok(chunk) => {
                if let Some(reason) = chunk.fallback_reason {
                    // Native encoder failed: report the fallback once and skip this frame. The
                    // callback has already been told to return to GPU readback + MFT; the next
                    // frame creates a fresh MFT encoder and publishes a new init segment.
                    tracing::warn!("{reason}");
                    let mut snap = self.shared.snapshot.write();
                    snap.message = reason;
                    drop(snap);
                    self.shared.broadcast_capture();
                    return Some(data);
                }
                let encode_ms = started.elapsed().as_secs_f32() * 1000.0;
                let convert_path = if chunk.zero_copy {
                    "gpu-zero-copy"
                } else if nv12_dims.is_some() {
                    "gpu"
                } else {
                    "cpu"
                };
                let state_changed;
                {
                    let mut snap = self.shared.snapshot.write();
                    state_changed = snap.state != "running"
                        || snap.source_width != fw
                        || snap.source_height != fh
                        || snap.width != chunk.width as u32
                        || snap.height != chunk.height as u32
                        || snap.encoder_backend != chunk.backend
                        || snap.convert_path != convert_path
                        || snap.bitrate_kbps != chunk.bitrate / 1000
                        || snap.adaptive_scale != bitrate_scale;
                    snap.state = "running".to_string();
                    snap.message = "正在捕获画面".to_string();
                    snap.source_width = fw;
                    snap.source_height = fh;
                    snap.width = chunk.width as u32;
                    snap.height = chunk.height as u32;
                    snap.bitrate_kbps = chunk.bitrate / 1000;
                    snap.encoder = chunk.encoder_name;
                    snap.encoder_backend = chunk.backend.to_string();
                    snap.convert_path = convert_path.to_string();
                    snap.adaptive_scale = bitrate_scale;
                    snap.congestion_events = congestion_events;
                    snap.encode_ms = if snap.encode_ms <= 0.0 {
                        encode_ms
                    } else {
                        snap.encode_ms * 0.75 + encode_ms * 0.25
                    };
                    snap.readback_ms = if snap.readback_ms <= 0.0 {
                        readback_ms
                    } else {
                        snap.readback_ms * 0.75 + readback_ms * 0.25
                    };
                }
                if let Some(init) = chunk.init {
                    self.shared.publish_init(init);
                }
                for frame in chunk.frames {
                    self.shared.publish(frame);
                }
                self.last_encode = Some(started);
                if state_changed {
                    self.shared.broadcast_capture();
                }
            }
            Err(e) => {
                self.encoder.reset();
                self.report_error(e);
            }
        }
        Some(data)
    }
}

/// Reusable CPU-readable staging texture. The `windows-capture` convenience `Frame::buffer()`
/// allocates and destroys a full-size staging texture on every frame, which is expensive
/// (especially for 4K sources). Reusing one texture keeps the WGC callback short.
struct ReadbackStaging {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

pub struct CaptureSession {
    shared: Arc<CaptureShared>,
    worker_shared: Arc<WorkerShared>,
    worker_thread: Option<std::thread::JoinHandle<()>>,
    staging: Option<ReadbackStaging>,
    gpu: Option<GpuNv12Converter>,
    gpu_disabled: bool,
    /// Set when the D3D11 VideoProcessor zero-copy NV12 output fails for this session; the
    /// callback then uses the GPU scale + readback path for MFT instead.
    zero_copy_disabled: bool,
    prioritized: bool,
    last_error_report: Option<Instant>,
}

impl CaptureSession {
    fn report_error(&mut self, message: String) {
        let now = Instant::now();
        if self.last_error_report.map(|t| now.duration_since(t) < Duration::from_millis(500)).unwrap_or(false) {
            return;
        }
        self.last_error_report = Some(now);
        {
            let mut snap = self.shared.snapshot.write();
            snap.state = "error".to_string();
            snap.message = message;
        }
        self.shared.broadcast_capture();
    }

    /// Runs on the WGC callback thread: read back the captured texture and hand an owned,
    /// row-packed RGBA buffer to the encoder worker. Must stay short to keep 60 fps cadence.
    fn submit_frame(&mut self, frame: &mut Frame) -> Result<(), String> {
        if !self.prioritized {
            self.prioritized = true;
            // Keep frame delivery ahead of ordinary background work on a busy desktop.
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            }
        }
        let fw = frame.width();
        let fh = frame.height();
        if fw == 0 || fh == 0 {
            return Ok(());
        }
        if self.shared.active_clients.load(Ordering::Relaxed) == 0 {
            // Nobody is watching: skip the GPU readback entirely. The worker just keeps
            // the capture status/source geometry fresh, at practically zero cost.
            let job = PendingFrame {
                width: fw,
                height: fh,
                data: Vec::new(),
                readback_ms: 0.0,
                nv12_dims: None,
                gpu: None,
                native_ctx: None,
            };
            let mut st = self.worker_shared.state.lock();
            if let Some(old) = st.pending.replace(job) {
                if !old.data.is_empty() && st.spare.len() < 3 {
                    st.spare.push(old.data);
                }
            }
            drop(st);
            self.worker_shared.ready.notify_one();
            return Ok(());
        }
        let readback_started = Instant::now();
        let cfg = self.shared.config_snapshot();
        let (dw, dh) = output_dimensions(fw, fh, cfg.max_width);
        if self.gpu.is_none() && !self.gpu_disabled && dw > 0 && dh > 0 {
            match GpuNv12Converter::new(frame.device(), frame.device_context()) {
                Ok(converter) => {
                    tracing::info!(
                        "GPU NV12 缩放转换器已启用（D3D11 pixel shader）；video processor 零拷贝={} vendor=0x{:04x}",
                        converter.supports_native(),
                        converter.vendor_id().unwrap_or(0)
                    );
                    self.gpu = Some(converter);
                }
                Err(e) => {
                    self.gpu_disabled = true;
                    tracing::warn!("GPU NV12 转换不可用，回退 CPU 路径: {e}");
                }
            }
        }
        if let Some(converter) = self.gpu.as_mut() {
            // Preferred path: BGRA -> NV12 via D3D11 VideoProcessorBlit into a pooled NV12
            // texture, then zero-copy into NVENC/AMF. Falls back to the pixel-shader + CPU
            // readback path for MFT (or when native init failed earlier in this session).
            let native_ready = converter.supports_native()
                && native_backend_for(cfg.encoder, converter.vendor_id()).is_some()
                && !self.zero_copy_disabled
                && !self.worker_shared.native_unavailable.load(Ordering::Relaxed);
            if native_ready {
                let fps = cfg.fps.clamp(15, 120);
                match converter.convert_to_nv12(frame.as_raw_texture(), fw, fh, dw, dh, fps) {
                    Ok(gpu_frame) => {
                        let readback_ms = readback_started.elapsed().as_secs_f32() * 1000.0;
                        let job = PendingFrame {
                            width: fw,
                            height: fh,
                            data: Vec::new(),
                            readback_ms,
                            nv12_dims: None,
                            gpu: Some(gpu_frame),
                            native_ctx: Some(NativeDeviceCtx {
                                device: frame.device().clone(),
                                context: frame.device_context().clone(),
                                vendor_id: converter.vendor_id(),
                            }),
                        };
                        let mut st = self.worker_shared.state.lock();
                        if let Some(old) = st.pending.replace(job) {
                            if !old.data.is_empty() && st.spare.len() < 3 {
                                st.spare.push(old.data);
                            }
                        }
                        drop(st);
                        self.worker_shared.ready.notify_one();
                        return Ok(());
                    }
                    Err(e) => {
                        self.zero_copy_disabled = true;
                        tracing::warn!("GPU 零拷贝 NV12 转换失败，回退 GPU 回读 + MFT: {e}");
                    }
                }
            }
            let mut nv12 = self.worker_shared.state.lock().spare.pop().unwrap_or_default();
            match converter.convert(frame.as_raw_texture(), dw, dh, &mut nv12) {
                Ok(()) => {
                    let readback_ms = readback_started.elapsed().as_secs_f32() * 1000.0;
                    let job = PendingFrame {
                        width: fw,
                        height: fh,
                        data: nv12,
                        readback_ms,
                        nv12_dims: Some((dw, dh)),
                        gpu: None,
                        native_ctx: None,
                    };
                    let mut st = self.worker_shared.state.lock();
                    if let Some(old) = st.pending.replace(job) {
                        if st.spare.len() < 3 {
                            st.spare.push(old.data);
                        }
                    }
                    drop(st);
                    self.worker_shared.ready.notify_one();
                    return Ok(());
                }
                Err(e) => {
                    tracing::warn!("GPU NV12 转换失败，永久回退 CPU 路径: {e}");
                    self.gpu_disabled = true;
                    self.gpu = None;
                }
            }
        }
        let desc = *frame.desc();
        let width = desc.Width as usize;
        let height = desc.Height as usize;
        let row_bytes = width * 4;
        let total = row_bytes.saturating_mul(height);
        let need_staging = match &self.staging {
            Some(s) => s.width != desc.Width || s.height != desc.Height || s.format != desc.Format,
            None => true,
        };
        if need_staging {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe { frame.device().CreateTexture2D(&staging_desc, None, Some(&mut tex)) }
                .map_err(|e| format!("创建回读纹理失败: {e}"))?;
            let texture = tex.ok_or_else(|| "创建回读纹理失败：设备未返回纹理".to_string())?;
            self.staging = Some(ReadbackStaging {
                texture,
                width: desc.Width,
                height: desc.Height,
                format: desc.Format,
            });
        }
        let mut data = self.worker_shared.state.lock().spare.pop().unwrap_or_default();
        data.resize(total, 0);
        {
            let staging = self.staging.as_ref().expect("staging texture initialized");
            let context = frame.device_context();
            let result: Result<(), String> = (|| {
                unsafe {
                    context.CopyResource(&staging.texture, frame.as_raw_texture());
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    context
                        .Map(&staging.texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .map_err(|e| format!("映射回读纹理失败: {e}"))?;
                    let copy_result = (|| -> Result<(), String> {
                        if mapped.pData.is_null() {
                            return Err("回读纹理映射地址为空".to_string());
                        }
                        let row_pitch = mapped.RowPitch as usize;
                        if row_pitch < row_bytes {
                            return Err(format!("回读行跨度异常：{row_pitch} < {row_bytes}"));
                        }
                        let src = mapped.pData as *const u8;
                        let dst = data.as_mut_ptr();
                        if row_pitch == row_bytes {
                            std::ptr::copy_nonoverlapping(src, dst, total);
                        } else {
                            for y in 0..height {
                                std::ptr::copy_nonoverlapping(src.add(y * row_pitch), dst.add(y * row_bytes), row_bytes);
                            }
                        }
                        Ok(())
                    })();
                    context.Unmap(&staging.texture, 0);
                    copy_result
                }
            })();
            result?;
        }
        let readback_ms = readback_started.elapsed().as_secs_f32() * 1000.0;
        let job = PendingFrame {
            width: fw,
            height: fh,
            data,
            readback_ms,
            nv12_dims: None,
            gpu: None,
            native_ctx: None,
        };
        {
            let mut st = self.worker_shared.state.lock();
            if let Some(old) = st.pending.replace(job) {
                // Worker is still busy with an older frame: recycle the superseded buffer.
                if st.spare.len() < 3 {
                    st.spare.push(old.data);
                }
            }
        }
        self.worker_shared.ready.notify_one();
        Ok(())
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        {
            let mut st = self.worker_shared.state.lock();
            st.stop = true;
            st.pending = None;
        }
        self.worker_shared.ready.notify_all();
        if let Some(t) = self.worker_thread.take() {
            let _ = t.join();
        }
    }
}

impl GraphicsCaptureApiHandler for CaptureSession {
    type Flags = Arc<CaptureShared>;
    type Error = CaptureError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let shared = ctx.flags;
        let worker_shared = Arc::new(WorkerShared {
            state: Mutex::new(WorkerState {
                pending: None,
                spare: Vec::new(),
                stop: false,
            }),
            ready: Condvar::new(),
            native_unavailable: AtomicBool::new(false),
        });
        let worker_arc = worker_shared.clone();
        let worker_data = shared.clone();
        let thread = std::thread::Builder::new()
            .name("luma-frame-worker".to_string())
            .spawn(move || {
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }
                let mut worker = EncodeWorker::new(worker_data, worker_arc.clone());
                loop {
                    let job = {
                        let mut st = worker_arc.state.lock();
                        loop {
                            if st.stop {
                                return;
                            }
                            if let Some(job) = st.pending.take() {
                                break job;
                            }
                            worker_arc.ready.wait(&mut st);
                        }
                    };
                    if let Some(buf) = worker.handle(job) {
                        if buf.is_empty() {
                            continue;
                        }
                        let mut st = worker_arc.state.lock();
                        if st.spare.len() < 3 {
                            st.spare.push(buf);
                        }
                    }
                }
            })?;
        Ok(Self {
            shared,
            worker_shared,
            worker_thread: Some(thread),
            staging: None,
            gpu: None,
            gpu_disabled: false,
            zero_copy_disabled: false,
            prioritized: false,
            last_error_report: None,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if let Err(e) = self.submit_frame(frame) {
            self.report_error(e.clone());
            return Err(e.into());
        }
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        {
            let mut snap = self.shared.snapshot.write();
            snap.state = "closed".to_string();
            snap.message = "目标窗口已关闭，画面采集已停止".to_string();
        }
        self.shared.broadcast_capture();
        Ok(())
    }
}

struct Runtime {
    control: Option<SessionControl>,
    target: Option<CaptureTarget>,
    enabled: bool,
    cursor: bool,
}

pub struct CaptureManager {
    shared: Arc<CaptureShared>,
    runtime: Mutex<Runtime>,
    /// Serialises start/stop/switch operations so overlapping UI/API calls cannot interleave.
    lifecycle: Mutex<()>,
}

impl CaptureManager {
    pub fn new(
        events: broadcast::Sender<String>,
        config: EncoderConfig,
        cursor: bool,
        target: Option<CaptureTarget>,
        enabled: bool,
    ) -> Self {
        // Small live-video ring: a client that falls more than ~250 ms behind (slow link)
        // triggers a Lagged resync immediately and drops stale frames instead of queueing
        // seconds of stale video ahead of the live edge.
        let (stream_tx, _) = broadcast::channel::<StreamEvent>(16);
        let shared = Arc::new(CaptureShared {
            config: RwLock::new(config.sanitize()),
            active_clients: AtomicUsize::new(0),
            stream_tx,
            stream_cache: Mutex::new(StreamCache { init: None, gop: Vec::new() }),
            next_stream_id: AtomicU32::new(0),
            restart_encoder: AtomicBool::new(false),
            force_keyframe: AtomicBool::new(false),
            last_keyframe_request: Mutex::new(None),
            frame_seq: AtomicU64::new(0),
            snapshot: RwLock::new(CaptureSnapshot::default()),
            geometry: RwLock::new(None),
            events,
            adaptive: Mutex::new(AdaptiveRate::new()),
            last_frame_at: Mutex::new(None),
        });
        let mgr = Self {
            shared,
            runtime: Mutex::new(Runtime {
                control: None,
                target: target.clone(),
                enabled,
                cursor,
            }),
            lifecycle: Mutex::new(()),
        };
        if enabled {
            if let Some(t) = target {
                let _ = mgr.start_target(t);
            }
        }
        mgr
    }

    pub fn config(&self) -> EncoderConfig {
        *self.shared.config.read()
    }

    pub fn set_config(&self, cfg: EncoderConfig) -> EncoderConfig {
        let cfg = cfg.sanitize();
        let changed = *self.shared.config.read() != cfg;
        *self.shared.config.write() = cfg;
        if changed {
            self.shared.reset_adaptive();
        }
        cfg
    }

    pub fn snapshot(&self) -> CaptureSnapshot {
        self.shared.snapshot.read().clone()
    }

    pub fn snapshot_json(&self) -> Value {
        let cfg = self.config();
        self.shared.snapshot.read().to_json(&cfg)
    }

    pub fn target(&self) -> Option<CaptureTarget> {
        self.runtime.lock().target.clone()
    }

    pub fn enabled(&self) -> bool {
        self.runtime.lock().enabled
    }

    /// Subscribe to live stream events (init segments and encoded frames).
    pub fn subscribe_stream(&self) -> broadcast::Receiver<StreamEvent> {
        self.shared.stream_tx.subscribe()
    }

    /// Current init segment plus all fragments since the most recent keyframe.
    pub fn client_backlog(&self) -> ClientBacklog {
        self.shared.client_backlog()
    }

    /// Called when a streaming client connects. The first client starts a fresh encoder
    /// session; later clients receive the current init segment and GOP cache immediately.
    pub fn on_client_connected(&self) -> ClientBacklog {
        let prev = self.shared.active_clients.fetch_add(1, Ordering::Relaxed);
        if prev == 0 {
            self.shared.clear_stream();
        }
        self.shared.client_backlog()
    }

    /// Ask the host encoder for an immediate IDR frame (low-latency client recovery).
    pub fn request_keyframe(&self) {
        self.shared.request_keyframe();
    }

    /// Signal that a client link fell behind; steps the adaptive CBR target down.
    pub fn note_congestion(&self) -> f32 {
        self.shared.note_congestion()
    }

    /// True when an encoded frame was published within the last `window`.
    pub fn recently_active(&self, window: Duration) -> bool {
        self.shared.recently_active(window)
    }

    pub fn on_client_disconnected(&self) {
        let _ = self
            .shared
            .active_clients
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some(v.saturating_sub(1)));
    }

    fn stop_control(control: Option<SessionControl>) {
        if let Some(c) = control {
            if let Err(e) = c.stop() {
                tracing::debug!("capture stop returned: {e:?}");
            }
        }
    }

    fn start_session(&self, target: CaptureTarget) -> Result<(), String> {
        let geom = winutil::geometry_for_target(&target).ok_or_else(|| "找不到所选窗口或显示器".to_string())?;
        // Switch the reported target together with the snapshot so status polling never
        // observes a new target with the old capture label during the handover.
        {
            let mut rt = self.runtime.lock();
            rt.target = Some(target.clone());
            rt.enabled = true;
        }
        {
            let mut snap = self.shared.snapshot.write();
            *snap = CaptureSnapshot {
                state: "starting".to_string(),
                message: "正在启动画面采集…".to_string(),
                target_label: geom.label.clone(),
                ..Default::default()
            };
        }
        *self.shared.geometry.write() = Some(geom.clone());
        self.shared.clear_stream();
        self.shared.broadcast_capture();

        let cursor = self.runtime.lock().cursor;
        let cursor_settings = if cursor {
            CursorCaptureSettings::WithCursor
        } else {
            CursorCaptureSettings::WithoutCursor
        };

        let shared = self.shared.clone();
        let result: Result<SessionControl, String> = match &target {
            CaptureTarget::Monitor { device } => {
                let monitors = Monitor::enumerate().map_err(|e| format!("枚举显示器失败: {e}"))?;
                let monitor = monitors
                    .into_iter()
                    .find(|m| m.device_name().ok().as_deref() == Some(device.as_str()))
                    .ok_or_else(|| "所选显示器已不存在".to_string())?;
                let settings = Settings::new(
                    monitor,
                    cursor_settings,
                    DrawBorderSettings::WithoutBorder,
                    SecondaryWindowSettings::Default,
                    MinimumUpdateIntervalSettings::Custom(Duration::from_millis(8)),
                    DirtyRegionSettings::Default,
                    ColorFormat::Rgba8,
                    shared,
                );
                CaptureSession::start_free_threaded(settings)
                    .map_err(|e| format!("启动显示器采集失败: {e}"))
            }
            CaptureTarget::Window { hwnd, .. } => {
                if winutil::window_geometry(*hwnd as isize).is_none() {
                    return Err("所选窗口已关闭".to_string());
                }
                let window = Window::from_raw_hwnd(*hwnd as *mut c_void);
                let settings = Settings::new(
                    window,
                    cursor_settings,
                    DrawBorderSettings::WithoutBorder,
                    SecondaryWindowSettings::Default,
                    MinimumUpdateIntervalSettings::Custom(Duration::from_millis(8)),
                    DirtyRegionSettings::Default,
                    ColorFormat::Rgba8,
                    shared,
                );
                CaptureSession::start_free_threaded(settings).map_err(|e| format!("启动窗口采集失败: {e}"))
            }
        };

        match result {
            Ok(control) => {
                let mut rt = self.runtime.lock();
                rt.control = Some(control);
                Ok(())
            }
            Err(e) => {
                {
                    let mut snap = self.shared.snapshot.write();
                    snap.state = "error".to_string();
                    snap.message = e.clone();
                }
                self.shared.broadcast_capture();
                Err(e)
            }
        }
    }

    pub fn start_target(&self, target: CaptureTarget) -> Result<(), String> {
        let _guard = self.lifecycle.lock();
        let old = { self.runtime.lock().control.take() };
        Self::stop_control(old);
        self.start_session(target)
    }

    pub fn set_target(&self, target: CaptureTarget) -> Result<(), String> {
        self.start_target(target)
    }

    pub fn set_enabled(&self, enabled: bool) -> Result<(), String> {
        let _guard = self.lifecycle.lock();
        let (old, target) = {
            let mut rt = self.runtime.lock();
            rt.enabled = enabled;
            if enabled {
                (None, rt.target.clone())
            } else {
                (rt.control.take(), None)
            }
        };
        if enabled {
            let target = target.ok_or_else(|| "尚未选择采集目标".to_string())?;
            // Stop any stale control before restarting.
            let old = { self.runtime.lock().control.take() };
            Self::stop_control(old);
            self.start_session(target)
        } else {
            Self::stop_control(old);
            {
                let mut snap = self.shared.snapshot.write();
                snap.state = "stopped".to_string();
                snap.message = "画面串流已暂停".to_string();
            }
            self.shared.broadcast_capture();
            Ok(())
        }
    }

    /// Change cursor capture on the fly, restarting the active capture session if needed.
    pub fn set_cursor(&self, cursor: bool) -> Result<(), String> {
        let _guard = self.lifecycle.lock();
        let (changed, old, target, enabled) = {
            let mut rt = self.runtime.lock();
            if rt.cursor == cursor {
                return Ok(());
            }
            rt.cursor = cursor;
            (true, rt.control.take(), rt.target.clone(), rt.enabled)
        };
        if !changed {
            return Ok(());
        }
        Self::stop_control(old);
        if enabled {
            if let Some(t) = target {
                return self.start_session(t);
            }
        }
        Ok(())
    }

    pub fn shutdown(&self) {
        let _guard = self.lifecycle.lock();
        let old = {
            let mut rt = self.runtime.lock();
            rt.enabled = false;
            rt.control.take()
        };
        Self::stop_control(old);
    }

    /// Current geometry for input mapping. Window rectangles are refreshed so moving or
    /// resizing a window never desynchronises mouse coordinates.
    pub fn geometry_for_input(&self) -> Option<TargetGeometry> {
        let target = self.runtime.lock().target.clone();
        match target {
            Some(CaptureTarget::Window { hwnd, title, .. }) => {
                if let Some(rect) = winutil::window_geometry(hwnd as isize) {
                    let mut g = self.shared.geometry.write();
                    let label = g.as_ref().map(|x| x.label.clone()).unwrap_or(title);
                    let geom = TargetGeometry {
                        rect,
                        hwnd: Some(hwnd as isize),
                        monitor: None,
                        label,
                    };
                    *g = Some(geom.clone());
                    Some(geom)
                } else {
                    self.shared.geometry.read().clone()
                }
            }
            Some(CaptureTarget::Monitor { .. }) => self.shared.geometry.read().clone(),
            None => None,
        }
    }
}

/// Helper for the status API to describe the current capture configuration.
pub fn timestamp_ms() -> u64 {
    now_ms()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_dimensions_keeps_aspect() {
        assert_eq!(output_dimensions(2560, 1440, 1600), (1600, 900));
        assert_eq!(output_dimensions(1920, 1080, 0), (1920, 1080));
        assert_eq!(output_dimensions(1280, 720, 1920), (1280, 720));
        assert_eq!(output_dimensions(3440, 1440, 1600), (1600, 670));
    }

    #[test]
    fn resizer_writes_rgb_and_averages() {
        let src = vec![255u8; 4 * 4 * 4];
        let plan = ResizePlan::new(4, 4, 2, 2);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let mut dst = Vec::new();
        resize_rgb(Some(&pool), &src, &plan, &mut dst, 4);
        assert_eq!(dst.len(), 2 * 2 * 3);
        assert!(dst.iter().all(|v| *v == 255));

        // RGB channel order and RGBA -> RGB stride conversion.
        let mut colored = vec![0u8; 4 * 4 * 4];
        for px in colored.chunks_exact_mut(4) {
            px.copy_from_slice(&[10, 20, 30, 255]);
        }
        let plan2 = ResizePlan::new(4, 4, 2, 2);
        let mut out = Vec::new();
        resize_rgb(None, &colored, &plan2, &mut out, 1);
        assert_eq!(out.len(), 2 * 2 * 3);
        for px in out.chunks_exact(3) {
            assert_eq!(px, &[10, 20, 30]);
        }
    }

    #[test]
    fn video_frame_encoder_produces_init_and_h264_fragments() {
        let (sw, sh) = (1024u32, 576u32);
        let mut src = vec![0u8; sw as usize * sh as usize * 4];
        for (i, px) in src.chunks_exact_mut(4).enumerate() {
            let x = i % sw as usize;
            let y = i / sw as usize;
            px.copy_from_slice(&[(x % 256) as u8, (y % 256) as u8, 128, 255]);
        }
        let cfg = EncoderConfig {
            fps: 60,
            max_width: 640,
            quality: 70,
            auto_bitrate: true,
            encoder: EncoderPreference::Mft,
        };
        let next_id = AtomicU32::new(0);
        let mut enc = VideoFrameEncoder::new();
        let mut init = None;
        let mut frames = Vec::new();
        for _ in 0..4 {
            let chunk = enc.encode(&src, sw, sh, &cfg, 1.0, &next_id, false).unwrap();
            assert_eq!((chunk.width, chunk.height), (640, 360));
            if let Some(i) = chunk.init {
                init = Some(i);
            }
            frames.extend(chunk.frames);
        }
        let init = init.expect("init segment");
        assert_eq!(init.stream_id, 1);
        assert_eq!(&init.init[4..8], b"ftyp");
        assert!(init.init.windows(4).any(|w| w == b"moov"));
        assert!(init.init.windows(4).any(|w| w == b"avcC"));
        assert!(!frames.is_empty(), "no encoded fragments");
        assert!(frames[0].keyframe, "first fragment must be a keyframe");
        assert_eq!(frames[0].seq, 1);
        for w in frames.windows(2) {
            assert_eq!(w[1].seq, w[0].seq + 1);
        }
        for f in &frames {
            assert_eq!(&f.payload[4..8], b"moof");
            assert!(f.payload.windows(4).any(|x| x == b"mdat"));
        }
        // A config change (lower FPS) must restart the encoder with a new stream id.
        let cfg2 = EncoderConfig { fps: 30, ..cfg };
        let chunk = enc.encode(&src, sw, sh, &cfg2, 1.0, &next_id, false).unwrap();
        assert_eq!(chunk.init.expect("new init").stream_id, 2);
    }
}