//! Native GPU H.264 encoders (NVIDIA NVENC / AMD AMF) that consume D3D11 NV12 textures
//! directly, avoiding the GPU -> CPU readback that the Media Foundation inbox encoder needs.
//!
//! Both SDKs are loaded at runtime (`nvEncodeAPI64.dll` / `amfrt64.dll`); there is no link-time
//! dependency and a missing DLL, unsupported GPU or rejected configuration simply returns an
//! error so the caller can fall back to the Media Foundation encoder.

use std::collections::VecDeque;

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};

use crate::h264::{self, EncodedPacket};
use crate::models::EncoderPreference;

pub const VENDOR_NVIDIA: u32 = 0x10DE;
pub const VENDOR_AMD: u32 = 0x1002;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeBackend {
    Nvenc,
    Amf,
}

impl NativeBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nvenc => "nvenc",
            Self::Amf => "amf",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Nvenc => "NVIDIA NVENC H.264（D3D11 零拷贝）",
            Self::Amf => "AMD AMF H.264（D3D11 纹理输入）",
        }
    }
}

/// Which native SDK, if any, should be attempted for the capture adapter's PCI vendor ID.
pub fn native_backend_for(preference: EncoderPreference, vendor_id: Option<u32>) -> Option<NativeBackend> {
    match preference {
        EncoderPreference::Mft => None,
        EncoderPreference::Nvenc => Some(NativeBackend::Nvenc),
        EncoderPreference::Amf => Some(NativeBackend::Amf),
        EncoderPreference::Auto => match vendor_id {
            Some(VENDOR_NVIDIA) => Some(NativeBackend::Nvenc),
            Some(VENDOR_AMD) => Some(NativeBackend::Amf),
            _ => None,
        },
    }
}

/// Read the PCI vendor ID of the DXGI adapter that owns a D3D11 device.
pub fn adapter_vendor_id(device: &ID3D11Device) -> Option<u32> {
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    let dxgi: IDXGIDevice = device.cast().ok()?;
    let adapter = unsafe { dxgi.GetAdapter() }.ok()?;
    let desc = unsafe { adapter.GetDesc() }.ok()?;
    Some(desc.VendorId)
}

/// Split an Annex B byte stream into NAL units (start-code delimited).
fn annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut start: Option<usize> = None;
    let len = data.len();
    while i + 2 < len {
        let sc_len = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else if i + 3 < len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            4
        } else {
            0
        };
        if sc_len > 0 {
            if let Some(s) = start {
                let mut e = i;
                while e > s && data[e - 1] == 0 {
                    e -= 1;
                }
                if e > s {
                    out.push(&data[s..e]);
                }
            }
            i += sc_len;
            start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        let mut e = len;
        while e > s && data[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            out.push(&data[s..e]);
        }
    }
    if out.is_empty() && !data.is_empty() {
        out.push(data);
    }
    out
}

/// Converts native Annex B access units into AVCC packets and caches SPS/PPS so every
/// keyframe is self-contained (MP4 samples must be independently decodable).
#[derive(Default)]
struct BitstreamNormalizer {
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl BitstreamNormalizer {
    fn push_nal(out: &mut Vec<u8>, nal: &[u8]) {
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }

    fn access_unit(&mut self, data: &[u8], keyframe_hint: bool) -> Option<EncodedPacket> {
        let nals = annexb_nals(data);
        let mut vcl: Vec<&[u8]> = Vec::new();
        let mut saw_idr = false;
        for nal in &nals {
            if nal.is_empty() {
                continue;
            }
            match nal[0] & 0x1F {
                7 => {
                    let normalized = h264::ensure_bt709_vui_sps(nal).unwrap_or_else(|| nal.to_vec());
                    self.sps = Some(normalized);
                }
                8 => {
                    self.pps = Some(nal.to_vec());
                }
                9 => {} // access unit delimiter — not needed in AVCC samples
                5 => {
                    saw_idr = true;
                    vcl.push(nal);
                }
                _ => vcl.push(nal),
            }
        }
        if vcl.is_empty() {
            return None;
        }
        let keyframe = saw_idr || keyframe_hint;
        let (Some(sps), Some(pps)) = (self.sps.as_ref(), self.pps.as_ref()) else {
            // Wait for parameter sets before emitting anything: the fMP4 init segment needs them.
            return None;
        };
        let mut avcc = Vec::with_capacity(vcl.iter().map(|n| n.len() + 4).sum::<usize>() + sps.len() + pps.len() + 8);
        if keyframe {
            Self::push_nal(&mut avcc, sps);
            Self::push_nal(&mut avcc, pps);
        }
        for nal in vcl {
            Self::push_nal(&mut avcc, nal);
        }
        Some(EncodedPacket { avcc, keyframe })
    }

    fn init_segment(&self, width: u32, height: u32, fps: u32) -> Option<Vec<u8>> {
        let sps = self.sps.clone()?;
        let pps = self.pps.clone()?;
        Some(h264::build_init_segment(
            width as u16,
            height as u16,
            fps.max(1) * 1000,
            1000,
            &[sps],
            &[pps],
        ))
    }

    fn codec_string(&self) -> Option<String> {
        let sps = self.sps.as_ref()?;
        if sps.len() >= 4 {
            Some(format!("avc1.{:02X}{:02X}{:02X}", sps[1], sps[2], sps[3]))
        } else {
            None
        }
    }
}

enum NativeInner {
    Nvenc(NvencState),
    Amf(AmfState),
}

/// Native H.264 encoder fed with D3D11 NV12 textures owned by the GPU converter.
pub struct NativeH264Encoder {
    inner: NativeInner,
    normalizer: BitstreamNormalizer,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    force_keyframe: bool,
    frame_index: u64,
}

impl NativeH264Encoder {
    pub fn new(
        backend: NativeBackend,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self, String> {
        let bitrate = bitrate.clamp(300_000, 60_000_000);
        let fps = fps.clamp(15, 120);
        let inner = match backend {
            NativeBackend::Nvenc => NativeInner::Nvenc(NvencState::new(device, width, height, fps, bitrate)?),
            NativeBackend::Amf => NativeInner::Amf(AmfState::new(device, context, width, height, fps, bitrate)?),
        };
        Ok(Self {
            inner,
            normalizer: BitstreamNormalizer::default(),
            width,
            height,
            fps,
            bitrate,
            force_keyframe: false,
            frame_index: 0,
        })
    }

    pub fn backend(&self) -> NativeBackend {
        match self.inner {
            NativeInner::Nvenc(_) => NativeBackend::Nvenc,
            NativeInner::Amf(_) => NativeBackend::Amf,
        }
    }

    pub fn encoder_name(&self) -> &'static str {
        self.backend().display_name()
    }

    pub fn bitrate(&self) -> u32 {
        self.bitrate
    }

    pub fn frame_dur_ticks(&self) -> u64 {
        // Matches h264::H264Encoder: timescale = fps * 1000, so one frame is 1000 ticks.
        1000
    }

    pub fn init_segment(&self) -> Option<Vec<u8>> {
        self.normalizer.init_segment(self.width, self.height, self.fps)
    }

    pub fn codec_string(&self) -> Option<String> {
        self.normalizer.codec_string()
    }

    pub fn force_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    pub fn set_bitrate(&mut self, bitrate: u32) -> bool {
        let bitrate = bitrate.clamp(300_000, 60_000_000);
        if bitrate == self.bitrate {
            return true;
        }
        let ok = match self.inner {
            NativeInner::Nvenc(ref mut st) => st.set_bitrate(bitrate),
            NativeInner::Amf(ref mut st) => st.set_bitrate(bitrate),
        };
        if ok {
            self.bitrate = bitrate;
        }
        ok
    }

    /// Encode one D3D11 NV12 texture. `frame_index` supplies a monotonic timestamp for the SDK.
    pub fn encode_texture(&mut self, texture: &ID3D11Texture2D) -> Result<Vec<EncodedPacket>, String> {
        let pts = self.frame_index;
        self.frame_index = self.frame_index.wrapping_add(1);
        let force = std::mem::take(&mut self.force_keyframe);
        let raw_packets: Vec<(Vec<u8>, bool)> = match self.inner {
            NativeInner::Nvenc(ref mut st) => st.encode_texture(texture, pts, force)?,
            NativeInner::Amf(ref mut st) => st.encode_texture(texture, pts, force)?,
        };
        let mut packets = Vec::new();
        for (data, keyframe_hint) in raw_packets {
            if let Some(pkt) = self.normalizer.access_unit(&data, keyframe_hint) {
                packets.push(pkt);
            }
        }
        Ok(packets)
    }
}

// ---------------------------------------------------------------------------
// NVIDIA NVENC (nvEncodeAPI64.dll via rusty_nvenc)
// ---------------------------------------------------------------------------

struct NvencState {
    _mt_device: rusty_nvenc::D3d11Device,
    encoder: rusty_nvenc::Encoder,
    fps: u32,
}

impl NvencState {
    fn new(device: &ID3D11Device, width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self, String> {
        use rusty_nvenc::{Config, Encoder, Preset, Profile, Tuning};

        // SAFETY: `device` is a live ID3D11Device for the duration of the call; the wrapper keeps
        // a counted reference and enables D3D11 multithread protection on the immediate context.
        let mt_device = unsafe { rusty_nvenc::D3d11Device::from_raw(device.as_raw()) }
            .map_err(|e| format!("NVENC 无法包装 D3D11 设备: {e}"))?;

        let mut cfg = Config::h264(width, height);
        cfg.preset = Preset::P3;
        cfg.tuning = Tuning::UltraLowLatency;
        cfg.profile = Profile::H264High;
        cfg.frame_rate = (fps, 1);
        cfg.rate_control = nvenc_rate(bitrate, fps);
        cfg.gop_length = Some((fps * 2).clamp(30, 240));
        cfg.b_frames = Some(0);
        cfg.zero_reorder_delay = Some(true);
        cfg.output_delay = Some(0);
        cfg.device = 0;

        let encoder = Encoder::with_d3d11(&cfg, &mt_device).map_err(|e| format!("NVENC 初始化失败: {e}"))?;
        Ok(Self {
            _mt_device: mt_device,
            encoder,
            fps,
        })
    }

    fn set_bitrate(&mut self, bitrate: u32) -> bool {
        self.encoder
            .reconfigure(nvenc_rate(bitrate, self.fps))
            .is_ok()
    }

    fn encode_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        pts: u64,
        force_keyframe: bool,
    ) -> Result<Vec<(Vec<u8>, bool)>, String> {
        use rusty_nvenc::{D3d11Texture, TextureFrame};

        // SAFETY: the texture belongs to the same D3D11 device and stays alive during the call.
        let wrapped = unsafe { D3d11Texture::from_raw(texture.as_raw()) }
            .map_err(|e| format!("NVENC 纹理包装失败: {e}"))?;
        let mut frame = TextureFrame::new(&wrapped, pts);
        frame.duration = 1;
        frame.force_keyframe = force_keyframe;
        self.encoder
            .send_texture(&frame)
            .map_err(|e| format!("NVENC 提交纹理失败: {e}"))?;
        let mut out = Vec::new();
        loop {
            match self.encoder.receive_packet() {
                Ok(Some(pkt)) => out.push((pkt.data, pkt.keyframe)),
                Ok(None) => break,
                Err(e) => return Err(format!("NVENC 读取码流失败: {e}")),
            }
        }
        Ok(out)
    }
}

fn nvenc_rate(bitrate: u32, fps: u32) -> rusty_nvenc::RateControl {
    use rusty_nvenc::{Bitrate, RateControl};
    let bitrate = bitrate.clamp(300_000, 60_000_000);
    let mut b = Bitrate::new(bitrate);
    let one_frame = b.one_frame_vbv((fps.max(1), 1)).unwrap_or(bitrate / fps.max(1));
    let vbv = (bitrate / 2).max(one_frame * 2);
    b.vbv_buffer_size = Some(vbv);
    RateControl::Cbr(b)
}

// ---------------------------------------------------------------------------
// AMD AMF (amfrt64.dll via amffi)
// ---------------------------------------------------------------------------

struct AmfState {
    _mt_device: rusty_nvenc::D3d11Device,
    context: amffi::core::context::AMFContext1,
    encoder: amffi::components::component::AMFComponent,
    copy_context: ID3D11DeviceContext,
    surface_pool: Vec<amffi::core::surface::AMFSurface>,
    in_flight: VecDeque<amffi::core::surface::AMFSurface>,
    width: i32,
    height: i32,
    fps: u32,
}

impl AmfState {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self, String> {
        use amffi::components::video_encoder_vce::*;
        use amffi::core::context::AMFContext1;
        use amffi::core::data::AMFDXVersion;
        use amffi::core::interface::Interface;
        use amffi::core::platform::{AMFRate, AMFSize};
        use widestring::widecstr;

        // SAFETY: live device; the wrapper also switches on D3D11 multithread protection so the
        // capture callback and encode worker can share the immediate context safely.
        let mt_device = unsafe { rusty_nvenc::D3d11Device::from_raw(device.as_raw()) }
            .map_err(|e| format!("AMF 无法包装 D3D11 设备: {e}"))?;

        let library = amffi::amf_init().map_err(|e| format!("AMF 运行时加载失败（amfrt64.dll）: {e}"))?;
        let version = library.query_version().map_err(|e| format!("AMFQueryVersion 失败: {e:?}"))?;
        let factory = library.init_factory(version).map_err(|e| format!("AMFInit 失败: {e:?}"))?;
        let context0 = factory.create_context().map_err(|e| format!("AMF 创建上下文失败: {e:?}"))?;
        let context1: AMFContext1 = context0.cast().map_err(|e| format!("AMFContext1 不可用: {e:?}"))?;
        context1
            .init_dx11(Some(device.clone()), AMFDXVersion::DX11_0)
            .map_err(|e| format!("AMF 初始化 D3D11 失败（需要 AMD 显卡）: {e:?}"))?;

        let encoder = factory
            .create_component(&context1, AMF_VIDEO_ENCODER_VCE_AVC)
            .map_err(|e| format!("AMF 创建 H.264 编码器失败: {e:?}"))?;

        let w = width as i32;
        let h = height as i32;
        let gop = (fps * 2).clamp(30, 240) as i64;

        encoder
            .set_property(AMF_VIDEO_ENCODER_USAGE, AMFVideoEncoderUsage::UltraLowLatency as i64)
            .map_err(|e| format!("AMF 设置 Usage 失败: {e:?}"))?;
        let _ = encoder.set_property(AMF_VIDEO_ENCODER_PROFILE, AMFVideoEncoderProfile::High as i64);
        encoder
            .set_property(AMF_VIDEO_ENCODER_FRAMESIZE, AMFSize::new(w, h))
            .map_err(|e| format!("AMF 设置帧尺寸失败: {e:?}"))?;
        encoder
            .set_property(AMF_VIDEO_ENCODER_FRAMERATE, AMFRate::new(fps, 1))
            .map_err(|e| format!("AMF 设置帧率失败: {e:?}"))?;
        encoder
            .set_property(AMF_VIDEO_ENCODER_TARGET_BITRATE, bitrate as i64)
            .map_err(|e| format!("AMF 设置目标码率失败: {e:?}"))?;
        encoder
            .set_property(AMF_VIDEO_ENCODER_PEAK_BITRATE, bitrate as i64)
            .map_err(|e| format!("AMF 设置峰值码率失败: {e:?}"))?;
        encoder
            .set_property(
                AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD,
                AMFVideoEncoderRateControlMethod::Cbr as i64,
            )
            .map_err(|e| format!("AMF 设置 CBR 失败: {e:?}"))?;
        let _ = encoder.set_property(AMF_VIDEO_ENCODER_B_PIC_PATTERN, 0i64);
        let _ = encoder.set_property(AMF_VIDEO_ENCODER_IDR_PERIOD, gop);
        let _ = encoder.set_property(AMF_VIDEO_ENCODER_INTRA_PERIOD, gop);
        let _ = encoder.set_property(AMF_VIDEO_ENCODER_LOWLATENCY_MODE, true);
        let _ = encoder.set_property(widecstr!("HeaderInsertionSpacing"), 0i64);
        let _ = encoder.set_property(widecstr!("EnforceHRD"), true);
        let _ = encoder.set_property(widecstr!("FillerDataEnable"), false);

        encoder
            .init(amffi::core::surface::AMFSurfaceFormat::Nv12, w, h)
            .map_err(|e| format!("AMF Init 失败: {e:?}"))?;

        // Preallocate a small surface pool; the encoder copies/consumes input surfaces
        // asynchronously and we recycle them when the matching output is queried.
        let mut surface_pool = Vec::with_capacity(4);
        for _ in 0..4 {
            let surface = context1
                .alloc_surface(
                    amffi::core::data::AMFMemoryType::DX11,
                    amffi::core::surface::AMFSurfaceFormat::Nv12,
                    w,
                    h,
                )
                .map_err(|e| format!("AMF 分配 D3D11 输入表面失败: {e:?}"))?;
            surface_pool.push(surface);
        }

        Ok(Self {
            _mt_device: mt_device,
            context: context1,
            encoder,
            copy_context: context.clone(),
            surface_pool,
            in_flight: VecDeque::new(),
            width: w,
            height: h,
            fps,
        })
    }

    fn set_bitrate(&mut self, bitrate: u32) -> bool {
        use amffi::components::video_encoder_vce::{
            AMF_VIDEO_ENCODER_PEAK_BITRATE, AMF_VIDEO_ENCODER_TARGET_BITRATE,
        };
        let ok1 = self
            .encoder
            .set_property(AMF_VIDEO_ENCODER_TARGET_BITRATE, bitrate as i64)
            .is_ok();
        let ok2 = self
            .encoder
            .set_property(AMF_VIDEO_ENCODER_PEAK_BITRATE, bitrate as i64)
            .is_ok();
        ok1 && ok2
    }

    fn encode_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        pts: u64,
        force_keyframe: bool,
    ) -> Result<Vec<(Vec<u8>, bool)>, String> {
        use amffi::components::video_encoder_vce::{
            AMFVideoEncoderPictureType, AMF_VIDEO_ENCODER_FORCE_PICTURE_TYPE,
        };
        use amffi::core::result::AMFError;

        let surface = self.acquire_surface()?;
        self.copy_into_surface(&surface, texture)?;
        surface.set_pts(((pts as i64) * 1_000_000) / self.fps.max(1) as i64);

        if force_keyframe {
            let _ = self.encoder.set_property(
                AMF_VIDEO_ENCODER_FORCE_PICTURE_TYPE,
                AMFVideoEncoderPictureType::Idr as i64,
            );
        }

        let mut submitted = false;
        let mut last_err = None;
        for _ in 0..4 {
            match self.encoder.submit_input(&surface) {
                Ok(()) => {
                    submitted = true;
                    break;
                }
                Err(AMFError::InputFull) => {
                    // Drain any ready output (which also frees a recycled surface), then retry.
                    let _ = self.drain_outputs();
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(e) => {
                    last_err = Some(format!("AMF SubmitInput 失败: {e:?}"));
                    break;
                }
            }
        }
        if force_keyframe {
            let _ = self.encoder.set_property(
                AMF_VIDEO_ENCODER_FORCE_PICTURE_TYPE,
                AMFVideoEncoderPictureType::None as i64,
            );
        }
        if let Some(e) = last_err {
            self.release_surface(surface);
            return Err(e);
        }
        if !submitted {
            self.release_surface(surface);
            return Ok(Vec::new());
        }
        self.in_flight.push_back(surface);

        self.drain_outputs()
    }

    fn acquire_surface(&mut self) -> Result<amffi::core::surface::AMFSurface, String> {
        if let Some(surface) = self.surface_pool.pop() {
            return Ok(surface);
        }
        self.context
            .alloc_surface(
                amffi::core::data::AMFMemoryType::DX11,
                amffi::core::surface::AMFSurfaceFormat::Nv12,
                self.width,
                self.height,
            )
            .map_err(|e| format!("AMF 分配 D3D11 输入表面失败: {e:?}"))
    }

    fn release_surface(&mut self, surface: amffi::core::surface::AMFSurface) {
        if self.surface_pool.len() < 6 {
            self.surface_pool.push(surface);
        }
    }

    fn copy_into_surface(
        &self,
        surface: &amffi::core::surface::AMFSurface,
        source: &ID3D11Texture2D,
    ) -> Result<(), String> {
        let plane = surface.get_plane_at(0);
        let ptr = plane.get_native();
        let dst = unsafe { ID3D11Texture2D::from_raw_borrowed(&ptr) }
            .ok_or_else(|| "AMF 输入表面的 D3D11 纹理为空".to_string())?;
        // GPU-to-GPU copy on the shared immediate context; no CPU roundtrip. The callback's
        // video-processor blit and this copy are serialised by D3D11 multithread protection.
        unsafe { self.copy_context.CopyResource(dst, source) };
        Ok(())
    }

    fn drain_outputs(&mut self) -> Result<Vec<(Vec<u8>, bool)>, String> {
        use amffi::components::video_encoder_vce::{
            AMFVideoEncoderOutputDataType, AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE,
        };
        use amffi::core::buffer::AMFBuffer;
        use amffi::core::interface::Interface;
        use amffi::core::result::AMFError;
        use amffi::core::variant::AMFVariants;

        let mut out = Vec::new();
        loop {
            match self.encoder.query_output() {
                Ok(data) => {
                    if let Some(surface) = self.in_flight.pop_front() {
                        self.release_surface(surface);
                    }
                    let keyframe_hint = match data.get_property(AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE) {
                        Ok(AMFVariants::I64(v)) => {
                            v == AMFVideoEncoderOutputDataType::Idr as i64
                                || v == AMFVideoEncoderOutputDataType::I as i64
                        }
                        _ => false,
                    };
                    let buffer: AMFBuffer = data
                        .cast()
                        .map_err(|e| format!("AMF 输出数据不是 AMFBuffer: {e:?}"))?;
                    let size = buffer.get_size();
                    let ptr = buffer.get_native();
                    if size > 0 && !ptr.is_null() {
                        let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, size as usize) };
                        out.push((bytes.to_vec(), keyframe_hint));
                    }
                }
                Err(AMFError::Repeat) => break,
                Err(AMFError::Eof) => break,
                Err(e) => return Err(format!("AMF QueryOutput 失败: {e:?}")),
            }
        }
        Ok(out)
    }
}

impl Drop for AmfState {
    fn drop(&mut self) {
        let _ = self.encoder.terminate();
        let _ = self.context.terminate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn avcc_nals(avcc: &[u8]) -> Vec<&[u8]> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + 4 <= avcc.len() {
            let len = u32::from_be_bytes([avcc[i], avcc[i + 1], avcc[i + 2], avcc[i + 3]]) as usize;
            i += 4;
            if i + len > avcc.len() {
                break;
            }
            out.push(&avcc[i..i + len]);
            i += len;
        }
        out
    }

    #[test]
    fn preference_and_vendor_choose_expected_backend() {
        assert_eq!(native_backend_for(EncoderPreference::Auto, Some(VENDOR_NVIDIA)), Some(NativeBackend::Nvenc));
        assert_eq!(native_backend_for(EncoderPreference::Auto, Some(VENDOR_AMD)), Some(NativeBackend::Amf));
        assert_eq!(native_backend_for(EncoderPreference::Auto, Some(0x8086)), None);
        assert_eq!(native_backend_for(EncoderPreference::Mft, Some(VENDOR_NVIDIA)), None);
        assert_eq!(native_backend_for(EncoderPreference::Nvenc, Some(VENDOR_NVIDIA)), Some(NativeBackend::Nvenc));
        assert_eq!(native_backend_for(EncoderPreference::Amf, Some(VENDOR_AMD)), Some(NativeBackend::Amf));
        assert_eq!(EncoderPreference::from_str("NVENC"), Some(EncoderPreference::Nvenc));
        assert_eq!(EncoderPreference::from_str("amf"), Some(EncoderPreference::Amf));
        assert_eq!(EncoderPreference::from_str("unknown"), None);
    }

    #[test]
    fn annexb_nals_handles_three_and_four_byte_start_codes() {
        let data = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 4, 0, 0, 0, 1, 0x65, 9, 0, 0];
        let nals = annexb_nals(&data);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x67, 1, 2]);
        assert_eq!(nals[1], &[0x68, 3, 4]);
        assert_eq!(nals[2], &[0x65, 9]);
    }

    #[test]
    fn normalizer_caches_sps_pps_and_repeats_them_on_keyframes() {
        let mut n = BitstreamNormalizer::default();
        // Headers + IDR in one Annex B access unit.
        let first = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f, 0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, 0, 0, 0, 1, 0x65, 0x88, 0x84];
        let p = n.access_unit(&first, true).expect("keyframe packet");
        assert!(p.keyframe);
        let nals = avcc_nals(&p.avcc);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0][0] & 0x1F, 7);
        assert_eq!(nals[1][0] & 0x1F, 8);
        assert_eq!(nals[2][0] & 0x1F, 5);
        assert!(n.init_segment(1280, 720, 60).is_some());
        assert!(n.codec_string().unwrap().starts_with("avc1."));

        // A non-IDR P frame must not repeat SPS/PPS.
        let pframe = [0, 0, 1, 0x41, 0x9A, 0x12, 0x34];
        let p = n.access_unit(&pframe, false).expect("inter packet");
        assert!(!p.keyframe);
        let nals = avcc_nals(&p.avcc);
        assert_eq!(nals.len(), 1);
        assert_eq!(nals[0][0] & 0x1F, 1);

        // Later IDR without in-band SPS/PPS still gets them prepended from cache.
        let idr_only = [0, 0, 0, 1, 0x65, 0xAA, 0xBB];
        let p = n.access_unit(&idr_only, false).expect("idr packet");
        assert!(p.keyframe);
        let nals = avcc_nals(&p.avcc);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0][0] & 0x1F, 7);
        assert_eq!(nals[2][0] & 0x1F, 5);
    }

    #[test]
    fn normalizer_drops_header_only_packets_until_vcl_arrives() {
        let mut n = BitstreamNormalizer::default();
        let headers = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f, 0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80];
        assert!(n.access_unit(&headers, false).is_none());
        assert!(n.sps.is_some() && n.pps.is_some());
    }
}