//! Screen / window capture pipeline.
//!
//! Frames are captured with Windows Graphics Capture (via `windows-capture`), converted to
//! JPEG in the capture callback and published as the single latest frame. Browser clients
//! always pull the newest frame, so a slow client can never build up latency.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Condvar, Mutex, RwLock};
use rayon::prelude::*;
use serde_json::{json, Value};
use tokio::sync::{broadcast, watch};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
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

use crate::models::{CaptureTarget, EncoderConfig};
use crate::winutil::{self, TargetGeometry};

pub type CaptureError = Box<dyn std::error::Error + Send + Sync>;
type SessionControl = CaptureControl<CaptureSession, CaptureError>;

pub struct EncodedTile {
    /// Top edge of this horizontal strip in output coordinates.
    pub y: u16,
    pub height: u16,
    pub data: Vec<u8>,
}

pub struct EncodedFrame {
    pub seq: u64,
    pub width: u16,
    pub height: u16,
    /// Unix epoch milliseconds.
    pub ts_ms: u64,
    /// Horizontally split JPEG tiles (top to bottom). Each tile is a complete JPEG.
    pub tiles: Vec<EncodedTile>,
}

struct RawFrame {
    width: u32,
    height: u32,
    data: Vec<u8>,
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
            "fps_limit": cfg.fps,
            "max_width": cfg.max_width,
            "quality": cfg.quality,
        })
    }
}

pub struct CaptureShared {
    pub config: RwLock<EncoderConfig>,
    pub active_clients: AtomicUsize,
    latest: RwLock<Option<Arc<EncodedFrame>>>,
    raw_cache: Mutex<Option<RawFrame>>,
    frame_seq: AtomicU64,
    frame_tx: watch::Sender<u64>,
    snapshot: RwLock<CaptureSnapshot>,
    geometry: RwLock<Option<TargetGeometry>>,
    events: broadcast::Sender<String>,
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

    fn publish(&self, width: u16, height: u16, tiles: Vec<EncodedTile>, encode_ms: f32) {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let seq = self.frame_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let frame = Arc::new(EncodedFrame {
            seq,
            width,
            height,
            ts_ms,
            tiles,
        });
        *self.latest.write() = Some(frame);
        {
            let mut snap = self.snapshot.write();
            snap.width = width as u32;
            snap.height = height as u32;
            snap.frame_seq = seq;
            snap.encode_ms = if snap.encode_ms <= 0.0 {
                encode_ms
            } else {
                snap.encode_ms * 0.75 + encode_ms * 0.25
            };
        }
        let _ = self.frame_tx.send_replace(seq);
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
/// Default strip count. It trades host encode throughput (more strips = shorter single-tile
/// encode) against browser per-tile decode overhead; override with `LUMAPLAY_TILES` (1–12).
const MAX_TILES: usize = 12;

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
        return (sw.max(2), sh.max(2));
    }
    let dw = (max_width.max(640) & !1).max(2);
    let dh = (((sh as u64 * dw as u64 + sw as u64 / 2) / sw as u64) as u32).max(2) & !1;
    (dw, dh)
}

/// Split the output height into horizontal strips. Strip boundaries are 16-pixel aligned
/// whenever possible to preserve JPEG 4:2:0 MCU alignment.
fn tile_ranges(height: usize, max_tiles: usize) -> Vec<(usize, usize)> {
    let max_tiles = max_tiles.clamp(1, MAX_ENC_THREADS);
    if max_tiles <= 1 || height < 192 {
        return vec![(0, height)];
    }
    let n = max_tiles.min(height / 96).max(1);
    if n <= 1 {
        return vec![(0, height)];
    }
    let mut ranges = Vec::with_capacity(n);
    let mut y = 0usize;
    for i in 0..n {
        let left = n - i;
        let remaining = height - y;
        let h = if left == 1 {
            remaining
        } else {
            let raw = (remaining + left - 1) / left;
            let aligned = (raw + 15) & !15;
            let max_h = remaining - (left - 1) * 16;
            aligned.min(max_h).max(16)
        };
        ranges.push((y, h));
        y += h;
    }
    ranges
}

fn encode_jpeg_tile(
    slice: &[u8],
    width: u16,
    height: u16,
    color_type: jpeg_encoder::ColorType,
    quality: u8,
) -> Result<Vec<u8>, String> {
    let mut out: Vec<u8> = Vec::with_capacity((slice.len() / 6).max(8 * 1024));
    let encoder = jpeg_encoder::Encoder::new(&mut out, quality);
    encoder
        .encode(slice, width, height, color_type)
        .map_err(|e| format!("JPEG 编码失败: {}", e))?;
    Ok(out)
}

fn encode_tiles(
    pool: Option<&rayon::ThreadPool>,
    pixels: &[u8],
    width: usize,
    height: usize,
    color_type: jpeg_encoder::ColorType,
    quality: u8,
    threads: usize,
    max_tiles: usize,
) -> Result<Vec<EncodedTile>, String> {
    let bpp = match color_type {
        jpeg_encoder::ColorType::Rgb => 3,
        _ => 4,
    };
    let ranges = tile_ranges(height, threads.min(max_tiles));
    let encode_range = |(y, h): (usize, usize)| -> Result<EncodedTile, String> {
        let start = y * width * bpp;
        let data = encode_jpeg_tile(
            &pixels[start..start + width * h * bpp],
            width as u16,
            h as u16,
            color_type,
            quality,
        )?;
        Ok(EncodedTile {
            y: y as u16,
            height: h as u16,
            data,
        })
    };
    if ranges.len() <= 1 || threads <= 1 {
        return Ok(vec![encode_range(ranges[0])?]);
    }
    if let Some(pool) = pool {
        let results: Vec<Result<EncodedTile, String>> = pool.install(|| {
            ranges
                .par_iter()
                .map(|&(y, h)| encode_range((y, h)))
                .collect()
        });
        return results.into_iter().collect();
    }
    // Fallback when no worker pool is available: encode strips sequentially.
    ranges.into_iter().map(encode_range).collect()
}

struct FrameEncoder {
    threads: usize,
    max_tiles: usize,
    pool: Option<rayon::ThreadPool>,
    resized: Vec<u8>,
    plan: Option<ResizePlan>,
}

impl FrameEncoder {
    fn new() -> Self {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, MAX_ENC_THREADS);
        let max_tiles = std::env::var("LUMAPLAY_TILES")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(MAX_TILES)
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
            max_tiles,
            pool,
            resized: Vec::new(),
            plan: None,
        }
    }

    fn encode(
        &mut self,
        src: &[u8],
        sw: u32,
        sh: u32,
        cfg: &EncoderConfig,
    ) -> Result<(u16, u16, Vec<EncodedTile>), String> {
        let (dw, dh) = output_dimensions(sw, sh, cfg.max_width);
        if dw == 0 || dh == 0 || dw > u16::MAX as u32 || dh > u16::MAX as u32 {
            return Err(format!("不支持的画面尺寸 {}×{}", sw, sh));
        }
        let scaled = dw != sw || dh != sh;
        let (pixels, color_type) = if scaled {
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
            (&self.resized[..], jpeg_encoder::ColorType::Rgb)
        } else {
            (src, jpeg_encoder::ColorType::Rgba)
        };
        let tiles = encode_tiles(
            self.pool.as_ref(),
            pixels,
            dw as usize,
            dh as usize,
            color_type,
            cfg.quality,
            self.threads,
            self.max_tiles,
        )?;
        Ok((dw as u16, dh as u16, tiles))
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Raw pixels handed from the WGC callback thread to the dedicated encode worker.
struct PendingFrame {
    width: u32,
    height: u32,
    data: Vec<u8>,
    readback_ms: f32,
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
}

/// Owns the encoder and runs on its own thread so the Windows Graphics Capture callback
/// returns immediately after copying the frame. Keeping encode work off the WGC callback
/// thread prevents missed compositor frames (which otherwise caps a 60 Hz source at ~30 fps).
struct EncodeWorker {
    shared: Arc<CaptureShared>,
    encoder: FrameEncoder,
    last_encode: Option<Instant>,
    last_error_report: Option<Instant>,
}

impl EncodeWorker {
    fn new(shared: Arc<CaptureShared>) -> Self {
        Self {
            shared,
            encoder: FrameEncoder::new(),
            last_encode: None,
            last_error_report: None,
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

    /// Encode one raw frame (or cache it while nobody is watching). Returns the pixel buffer
    /// for reuse unless ownership was transferred to `raw_cache`.
    fn handle(&mut self, job: PendingFrame) -> Option<Vec<u8>> {
        let PendingFrame {
            width: fw,
            height: fh,
            data,
            readback_ms,
        } = job;
        let active = self.shared.active_clients.load(Ordering::Relaxed) > 0;
        let cfg = self.shared.config_snapshot();

        // Throttle live encoding to the configured FPS limit. A few ms of jitter tolerance
        // keeps a 60 Hz compositor source from alternating drops (which would cut throughput
        // to 30 fps when a frame arrives a hair under the nominal 16.67 ms interval), while
        // still rejecting 75 Hz+ sources that exceed the configured limit.
        if active {
            if let Some(last) = self.last_encode {
                let interval = Duration::from_secs_f64(1.0 / cfg.fps.clamp(15, 60) as f64);
                let tolerance = Duration::from_millis(3).min(interval.mul_f64(0.2));
                if last.elapsed() + tolerance < interval {
                    return Some(data);
                }
            }
        }

        if !active {
            // Nobody is watching: keep a raw snapshot for instant first-frame delivery
            // once a client connects, instead of burning CPU on JPEG encoding. Swap the
            // new buffer into the cache and recycle the stale one to avoid allocating a
            // fresh multi-megabyte buffer on every frame.
            let recycled = {
                let mut cache = self.shared.raw_cache.lock();
                if let Some(existing) = cache.as_mut() {
                    existing.width = fw;
                    existing.height = fh;
                    Some(std::mem::replace(&mut existing.data, data))
                } else {
                    *cache = Some(RawFrame { width: fw, height: fh, data });
                    None
                }
            };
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
            return recycled;
        }

        let started = Instant::now();
        match self.encoder.encode(&data, fw, fh, &cfg) {
            Ok((dw, dh, tiles)) => {
                let encode_ms = started.elapsed().as_secs_f32() * 1000.0;
                let state_changed;
                {
                    let mut snap = self.shared.snapshot.write();
                    state_changed = snap.state != "running" || snap.source_width != fw || snap.source_height != fh;
                    snap.state = "running".to_string();
                    snap.message = "正在捕获画面".to_string();
                    snap.source_width = fw;
                    snap.source_height = fh;
                    snap.width = dw as u32;
                    snap.height = dh as u32;
                    snap.readback_ms = if snap.readback_ms <= 0.0 {
                        readback_ms
                    } else {
                        snap.readback_ms * 0.75 + readback_ms * 0.25
                    };
                }
                self.shared.publish(dw, dh, tiles, encode_ms);
                self.last_encode = Some(started);
                if state_changed {
                    self.shared.broadcast_capture();
                }
            }
            Err(e) => self.report_error(e),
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
        let readback_started = Instant::now();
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
        });
        let worker_arc = worker_shared.clone();
        let worker_data = shared.clone();
        let thread = std::thread::Builder::new()
            .name("luma-frame-worker".to_string())
            .spawn(move || {
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }
                let mut worker = EncodeWorker::new(worker_data);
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
        let (frame_tx, _) = watch::channel(0u64);
        let shared = Arc::new(CaptureShared {
            config: RwLock::new(config.sanitize()),
            active_clients: AtomicUsize::new(0),
            latest: RwLock::new(None),
            raw_cache: Mutex::new(None),
            frame_seq: AtomicU64::new(0),
            frame_tx,
            snapshot: RwLock::new(CaptureSnapshot::default()),
            geometry: RwLock::new(None),
            events,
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
        *self.shared.config.write() = cfg;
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

    pub fn subscribe_frames(&self) -> watch::Receiver<u64> {
        self.shared.frame_tx.subscribe()
    }

    pub fn latest_frame(&self) -> Option<Arc<EncodedFrame>> {
        self.shared.latest.read().clone()
    }

    /// Called when a streaming client connects. Primes the cache if needed and returns the current frame.
    pub fn on_client_connected(&self) -> Option<Arc<EncodedFrame>> {
        self.shared.active_clients.fetch_add(1, Ordering::Relaxed);
        let shared = self.shared.clone();
        let raw = shared.raw_cache.lock().take();
        if let Some(raw) = raw {
            let _ = std::thread::Builder::new()
                .name("luma-prime".to_string())
                .spawn(move || {
                    let cfg = shared.config_snapshot();
                    let mut enc = FrameEncoder::new();
                    match enc.encode(&raw.data, raw.width, raw.height, &cfg) {
                        Ok((w, h, tiles)) => {
                            // encode time unknown; 0 keeps the rolling average sane.
                            let started = Instant::now();
                            shared.publish(w, h, tiles, started.elapsed().as_secs_f32() * 1000.0);
                        }
                        Err(e) => {
                            tracing::warn!("prime cache failed: {e}");
                        }
                    }
                });
        }
        self.latest_frame()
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
        *self.shared.latest.write() = None;
        *self.shared.raw_cache.lock() = None;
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
    fn tile_ranges_cover_frame_without_gaps() {
        for height in [2usize, 100, 255, 256, 300, 720, 900, 1080, 2160] {
            for max_tiles in [1usize, 2, 3, 4, 8] {
                let ranges = tile_ranges(height, max_tiles);
                assert!(!ranges.is_empty());
                assert!(ranges.len() <= max_tiles.clamp(1, MAX_ENC_THREADS));
                let mut y = 0usize;
                for (i, &(ty, th)) in ranges.iter().enumerate() {
                    assert_eq!(ty, y);
                    assert!(th >= 1);
                    if i + 1 < ranges.len() {
                        assert_eq!(th % 16, 0, "boundary strip must be MCU aligned");
                    }
                    y += th;
                }
                assert_eq!(y, height);
            }
        }
        assert_eq!(tile_ranges(900, 4).len(), 4);
        assert_eq!(tile_ranges(900, 8).len(), 8);
        assert_eq!(tile_ranges(1200, 12).len(), 12);
        assert_eq!(tile_ranges(1200, 20).len(), 12);
        assert_eq!(tile_ranges(100, 4), vec![(0, 100)]);
    }

    #[test]
    fn encoder_produces_decodable_tiles() {
        // 320x320 solid color split into 3 strips; each strip must be a complete JPEG
        // with the right dimensions and channel order.
        let (w, h) = (320usize, 320usize);
        let pixels: Vec<u8> = std::iter::repeat([10u8, 20, 30])
            .take(w * h)
            .flatten()
            .collect();
        let pool = rayon::ThreadPoolBuilder::new().num_threads(3).build().unwrap();
        let tiles = encode_tiles(Some(&pool), &pixels, w, h, jpeg_encoder::ColorType::Rgb, 85, 3, 12).unwrap();
        assert!(tiles.len() >= 2, "expected multiple strips");
        let mut covered = 0u16;
        for tile in &tiles {
            assert_eq!(tile.y, covered);
            assert!(tile.data.starts_with(&[0xff, 0xd8]));
            assert!(tile.data.ends_with(&[0xff, 0xd9]));
            let img = image::load_from_memory(&tile.data).expect("tile decodes as JPEG");
            assert_eq!(img.width(), w as u32);
            assert_eq!(img.height(), tile.height as u32);
            let rgb = img.to_rgb8();
            let p = rgb.get_pixel(8, tile.height as u32 / 2);
            assert!((p[0] as i32 - 10).abs() <= 3, "R={}", p[0]);
            assert!((p[1] as i32 - 20).abs() <= 3, "G={}", p[1]);
            assert!((p[2] as i32 - 30).abs() <= 3, "B={}", p[2]);
            covered += tile.height;
        }
        assert_eq!(covered, h as u16);
    }

    #[test]
    fn frame_encoder_scales_then_tiles() {
        let (sw, sh) = (1024u32, 1024u32);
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
        };
        let mut enc = FrameEncoder::new();
        let (w, h, tiles) = enc.encode(&src, sw, sh, &cfg).unwrap();
        assert_eq!((w, h), (640, 640));
        assert_eq!(tiles.iter().map(|t| t.height as u32).sum::<u32>(), h as u32);
        for (i, tile) in tiles.iter().enumerate() {
            assert!(tile.data.starts_with(&[0xff, 0xd8]));
            assert!(tile.data.ends_with(&[0xff, 0xd9]));
            let img = image::load_from_memory(&tile.data).unwrap();
            assert_eq!(img.width(), w as u32);
            assert_eq!(img.height(), tile.height as u32);
            if i > 0 {
                assert_eq!(tile.y, tiles[i - 1].y + tiles[i - 1].height);
            }
        }
        // Second call reuses the cached resize plan and must stay consistent.
        let (w2, h2, tiles2) = enc.encode(&src, sw, sh, &cfg).unwrap();
        assert_eq!((w2, h2), (w, h));
        assert_eq!(tiles2.len(), tiles.len());
    }
}