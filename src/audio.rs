//! WASAPI loopback capture → uncompressed stereo PCM (s16le) broadcast to browsers.
//!
//! Games and desktop apps on the Windows host are captured from the default render
//! endpoint in shared loopback mode at the mix format sample rate (typically 48 kHz
//! stereo float32). Samples are converted to interleaved 16-bit stereo PCM; on a LAN
//! this is ~1.5 Mbps at 48 kHz and needs no audio codec, keeping capture-to-speaker
//! latency minimal while remaining lossless for the browser AudioWorklet player.

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use serde_json::{json, Value};
use tokio::sync::broadcast;

use windows::core::GUID;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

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
}

#[derive(Clone)]
pub enum AudioEvent {
    Config(AudioConfig),
    /// Interleaved stereo i16 little-endian PCM.
    Frame(Arc<Vec<u8>>),
}

struct Shared {
    tx: broadcast::Sender<AudioEvent>,
    config: RwLock<Option<AudioConfig>>,
    packets: AtomicU64,
    bytes: AtomicU64,
}

/// Broadcasts host system audio captured via WASAPI loopback.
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

    pub fn status_json(&self) -> Value {
        match self.config() {
            Some(cfg) => json!({
                "available": true,
                "sample_rate": cfg.sample_rate,
                "channels": cfg.channels,
                "format": "s16le",
                "packets": self.shared.packets.load(Ordering::Relaxed),
                "bytes": self.shared.bytes.load(Ordering::Relaxed),
            }),
            None => json!({
                "available": false,
                "sample_rate": 0,
                "channels": 0,
                "format": "s16le",
                "packets": 0,
                "bytes": 0,
            }),
        }
    }
}

fn audio_thread(shared: Arc<Shared>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut last_warn = std::time::Instant::now() - Duration::from_secs(60);
    loop {
        match run_capture_session(&shared) {
            Ok(()) => {
                // Capture session ended unexpectedly (device change); retry soon.
                {
                    *shared.config.write() = None;
                }
                std::thread::sleep(Duration::from_millis(400));
            }
            Err(e) => {
                if last_warn.elapsed() >= Duration::from_secs(5) {
                    last_warn = std::time::Instant::now();
                    tracing::warn!("WASAPI 音频回环采集不可用: {e}");
                }
                *shared.config.write() = None;
                std::thread::sleep(Duration::from_millis(1500));
            }
        }
    }
}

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

fn run_capture_session(shared: &Arc<Shared>) -> Result<(), String> {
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
            1_000_000, // 100 ms shared buffer; callbacks fire every audio engine period (~10 ms)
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

        // Event-driven loopback (Windows 10 1703+): the audio engine signals this event
        // each period, so packets are forwarded immediately instead of on a poll timer.
        let event_raw = CreateEventW(None, false, false, None).map_err(|e| format!("CreateEventW: {e}"))?;
        let event = HandleGuard(event_raw);
        client
            .SetEventHandle(event.0)
            .map_err(|e| format!("IAudioClient::SetEventHandle: {e}"))?;

        let cfg = AudioConfig { sample_rate: mix.sample_rate, channels: 2 };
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
            tracing::info!(
                "WASAPI 音频回环已启用: {} Hz 立体声 s16le (混音格式 {}ch {}bit {}, mask=0x{:X}{})",
                mix.sample_rate,
                mix.channels,
                mix.bits,
                if mix.is_float { "float" } else { "pcm" },
                mix.channel_mask,
                if mix.channels > 2 { "，多声道已下混为立体声" } else { "" }
            );
        }
        client.Start().map_err(|e| format!("IAudioClient::Start: {e}"))?;

        loop {
            // Wait for the next engine period. The short timeout also wakes us after an
            // idle/silent period so the first sound resumes without extra latency.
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
        // Fallback for plain WAVEFORMATEX / drivers that omit the mask.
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
    // Bit positions 0..=10 map to FL, FR, FC, LFE, BL, BR, FLC, FRC, BC, SL, SR.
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

/// Convert one WASAPI packet to interleaved stereo i16le bytes.
/// Mono is duplicated; stereo passes through; 5.1 / 7.1 layouts are down-mixed with
/// ITU-style coefficients (center -3 dB, surrounds -3 dB, LFE -6 dB, master -2 dB),
/// using the endpoint's channel mask so side/rear surrounds land on the right side.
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
        // FL, FR, FC, LFE, BL, BR
        let mix = MixInfo {
            sample_rate: 48000,
            channels: 6,
            block_align: 24,
            is_float: true,
            is_pcm: false,
            bits: 32,
            channel_mask: 0x3F,
        };
        let input: [f32; 6] = [0.5, -0.5, 0.25, 0.25, 0.5, -0.25];
        let mut out = Vec::new();
        convert_packet(&mix, input.as_ptr() as *const u8, 1, &mut out);
        let l = i16::from_le_bytes([out[0], out[1]]) as f32 / 32767.0;
        let r = i16::from_le_bytes([out[2], out[3]]) as f32 / 32767.0;
        // L = (FL + FC*0.7071 + LFE*0.5 + BL*0.7071) * 0.8
        let expect_l = (0.5 + 0.25 * 0.707_106_78 + 0.25 * 0.5 + 0.5 * 0.707_106_78) * 0.8;
        // R = (FR + FC*0.7071 + LFE*0.5 + BR*0.7071) * 0.8
        let expect_r = (-0.5 + 0.25 * 0.707_106_78 + 0.25 * 0.5 - 0.25 * 0.707_106_78) * 0.8;
        assert!((l - expect_l).abs() < 0.002, "L {l} vs {expect_l}");
        assert!((r - expect_r).abs() < 0.002, "R {r} vs {expect_r}");
    }

    #[test]
    fn downmix_uses_side_surrounds_for_7_1_mask() {
        // FL, FR, FC, LFE, BL, BR, SL, SR
        let mix = MixInfo {
            sample_rate: 48000,
            channels: 8,
            block_align: 32,
            is_float: true,
            is_pcm: false,
            bits: 32,
            channel_mask: 0x63F,
        };
        let input: [f32; 8] = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.5, -0.25];
        let mut out = Vec::new();
        convert_packet(&mix, input.as_ptr() as *const u8, 1, &mut out);
        let l = i16::from_le_bytes([out[0], out[1]]) as f32 / 32767.0;
        let r = i16::from_le_bytes([out[2], out[3]]) as f32 / 32767.0;
        assert!((l - 0.5 * 0.707_106_78 * 0.8).abs() < 0.002, "L {l}");
        assert!((r + 0.25 * 0.707_106_78 * 0.8).abs() < 0.002, "R {r}");
    }
}