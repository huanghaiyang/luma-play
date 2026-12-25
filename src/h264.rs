//! Low-latency H.264 encoding and fragmented-MP4 (fMP4) packaging for LumaPlay.
//!
//! The encoder drives the Microsoft Media Foundation H.264 encoder MFT directly
//! (IMFSinkWriter would buffer output inside the MP4 sink writer and adds delay).
//! Every encoded access unit is packaged into its own `moof` + `mdat` pair with a
//! `tfdt` box so the browser can append each frame to a Media Source Extensions
//! `SourceBuffer` as soon as it arrives.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::OnceLock;

use windows::core::{Interface, GUID};
use windows::Win32::Media::MediaFoundation::{
    IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, ICodecAPI,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFStartup, MF_VERSION, MFT_OUTPUT_DATA_BUFFER,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MFMediaType_Video,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive, MF_MT_AVG_BITRATE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MAX_KEYFRAME_SPACING,
    MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MFNominalRange_16_235, MFVideoPrimaries_BT709, MFVideoTransferMatrix_BT709,
    MFSampleExtension_CleanPoint, MFSTARTUP_FULL,
    CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncH264CABACEnable,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVLowLatencyMode,
    CODECAPI_AVEncVideoOutputColorNominalRange, CODECAPI_AVEncVideoOutputColorPrimaries,
    CODECAPI_AVEncVideoOutputColorTransferFunction, CODECAPI_AVEncVideoOutputColorTransferMatrix,
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile, eAVEncH264VProfile_High, eAVEncH264VProfile_Main,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::{VARENUM, VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_I4, VT_UI4};

/// CLSID_MSH264EncoderMFT (Microsoft H.264 Encoder MFT).
const CLSID_MS_H264_ENCODER: GUID = GUID::from_u128(0x6ca50344_051a_4ded_977a_433399db6ea6);
/// First generation IDC (Media Foundation transforms) for the H.264 encoder.
const CODECAPI_AVENC_VIDEO_FORCE_KEY_FRAME: GUID = GUID::from_u128(0x398c1b98_8353_475a_9ef2_8f265d260345);
// (CODECAPI_AVEncCommonRealTime is not used: the inbox encoder reports E_NOTIMPL.)
fn ensure_mf() -> Result<(), String> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    INIT.get_or_init(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|e| format!("MFStartup: {e}"))
    })
    .clone()
}

/// One encoded access unit in AVCC (4-byte length prefixed NAL unit) format.
#[derive(Clone)]
pub struct EncodedPacket {
    /// AVCC formatted access unit ready to be placed in an `mdat` box.
    pub avcc: Vec<u8>,
    pub keyframe: bool,
}

/// Linear PCM-like NV12 frame converter result.
pub struct H264Encoder {
    transform: IMFTransform,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    timescale: u32,
    frame_dur_ticks: u64,
    frame_dur_hns: i64,
    frame_index: u64,
    out_cb_size: u32,
    provides_samples: bool,
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
    init_segment: Option<Vec<u8>>,
    /// Packets produced while draining output when the encoder buffers more than one.
    pending: VecDeque<EncodedPacket>,
    /// Force the next input frame to be encoded as an IDR picture.
    force_keyframe: bool,
    pub error_count: u64,
    encoder_name: String,
    /// Reused output sample for synchronous MFTs (avoids allocating a multi-MB buffer
    /// twice per frame: once for output and once for the NEED_MORE_INPUT probe).
    output_sample: Option<IMFSample>,
    /// Reused input sample + NV12 buffer. Returned to the pool only after the encoder
    /// has been drained back to NEED_MORE_INPUT, so the MFT no longer references it.
    input_sample: Option<IMFSample>,
}

fn pack_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

fn make_variant(vt: VARENUM, anon: VARIANT_0_0_0) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: anon,
            }),
        },
    }
}

fn ui4_variant(value: u32) -> VARIANT {
    make_variant(VT_UI4, VARIANT_0_0_0 { ulVal: value })
}

fn i4_variant(value: i32) -> VARIANT {
    make_variant(VT_I4, VARIANT_0_0_0 { lVal: value })
}

fn bool_variant(value: bool) -> VARIANT {
    make_variant(
        VT_BOOL,
        VARIANT_0_0_0 { boolVal: windows::Win32::Foundation::VARIANT_BOOL(if value { -1 } else { 0 }) },
    )
}

fn apply_codec_controls(transform: &IMFTransform, bitrate: u32, gop_frames: u32) {
    if let Ok(codec) = transform.cast::<ICodecAPI>() {
        unsafe {
            let _ = codec.SetValue(
                &CODECAPI_AVEncCommonRateControlMode,
                &ui4_variant(eAVEncCommonRateControlMode_CBR.0 as u32),
            );
            let _ = codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &ui4_variant(bitrate));
            let _ = codec.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &ui4_variant(bitrate));
            // CBR uses a leaky-bucket model; without an explicit buffer size the inbox
            // MFT stays effectively unconstrained. One second of data is the standard
            // low-latency VBV size.
            let _ = codec.SetValue(&CODECAPI_AVEncCommonBufferSize, &ui4_variant((bitrate / 8).max(64 * 1024)));
            // CABAC is off by default in the inbox MFT even on Main/High profiles.
            let _ = codec.SetValue(&CODECAPI_AVEncH264CABACEnable, &bool_variant(true));
            let _ = codec.SetValue(&CODECAPI_AVEncMPVGOPSize, &ui4_variant(gop_frames));
            let _ = codec.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &ui4_variant(0));
            // Slice-parallel encoding instead of the multi-frame lookahead pipeline.
            let _ = codec.SetValue(&CODECAPI_AVLowLatencyMode, &bool_variant(true));
            // Signal BT.709 limited range so encoders that honour these controls also
            // emit matching VUI colour metadata. Any encoder that ignores them still
            // gets the rewritten SPS VUI and fMP4 `colr` box applied in packaging.
            let _ = codec.SetValue(&CODECAPI_AVEncVideoOutputColorNominalRange, &ui4_variant(MFNominalRange_16_235.0 as u32));
            let _ = codec.SetValue(&CODECAPI_AVEncVideoOutputColorPrimaries, &ui4_variant(MFVideoPrimaries_BT709.0 as u32));
            let _ = codec.SetValue(&CODECAPI_AVEncVideoOutputColorTransferFunction, &ui4_variant(5)); // MFVideoTransFunc_709
            let _ = codec.SetValue(
                &CODECAPI_AVEncVideoOutputColorTransferMatrix,
                &ui4_variant(MFVideoTransferMatrix_BT709.0 as u32),
            );
        }
    }
}

/// Configure one H.264 encoder MFT with H.264 output and NV12 input.
fn configure_transform(
    transform: &IMFTransform,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    profile: Option<eAVEncH264VProfile>,
    gop_frames: u32,
) -> Result<IMFMediaType, String> {
    let build_out = |with_profile: bool| -> Result<IMFMediaType, String> {
        let out_type: IMFMediaType = unsafe { MFCreateMediaType().map_err(|e| e.to_string())? };
        unsafe {
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).map_err(|e| e.to_string())?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate).map_err(|e| e.to_string())?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_pair(width, height)).map_err(|e| e.to_string())?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_pair(fps, 1)).map_err(|e| e.to_string())?;
            out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_pair(1, 1)).map_err(|e| e.to_string())?;
            out_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| e.to_string())?;
            if with_profile {
                if let Some(p) = profile {
                    out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, p.0 as u32).map_err(|e| e.to_string())?;
                }
            }
            // A 2 second GOP saves IDR bitrate overhead: joins and congestion recovery
            // request an on-demand IDR instead of waiting for the periodic refresh.
            out_type.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, gop_frames).map_err(|e| e.to_string())?;
            out_type.SetUINT32(&MF_LOW_LATENCY, 1).ok();
            // Colour description on the H.264 output type: BT.709 primaries/transfer/matrix,
            // limited 16..235 range (same as the VUI we write into the SPS).
            out_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32).ok();
            out_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32).ok();
            out_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32).ok();
        }
        Ok(out_type)
    };

    // Encoder controls must be applied before SetOutputType: the Microsoft H.264
    // encoder MFT snapshots B-frame / low-latency settings when the output type is
    // negotiated. Setting them afterwards is silently ignored, which leaves the
    // encoder in its multi-frame pipeline and adds ~18 frames of latency. Rate
    // control values are also re-applied after negotiation because some inbox
    // builds only initialise their CBR controller once an output type exists.
    apply_codec_controls(transform, bitrate, gop_frames);

    let (out_type, set_res) = {
        let preferred = build_out(true)?;
        match unsafe { transform.SetOutputType(0, &preferred, 0) } {
            Ok(()) => (preferred, Ok(())),
            Err(first_err) => {
                let minimal = build_out(false)?;
                match unsafe { transform.SetOutputType(0, &minimal, 0) } {
                    Ok(()) => (minimal, Ok(())),
                    Err(second) => (minimal, Err(format!("设置 H.264 输出类型失败: {first_err}; 重试: {second}"))),
                }
            }
        }
    };
    set_res?;
    apply_codec_controls(transform, bitrate, gop_frames);

    // Input type: NV12 system-memory frames.
    let in_type: IMFMediaType = unsafe { MFCreateMediaType().map_err(|e| e.to_string())? };
    unsafe {
        in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
        in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).map_err(|e| e.to_string())?;
        in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_pair(width, height)).map_err(|e| e.to_string())?;
        in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_pair(fps, 1)).map_err(|e| e.to_string())?;
        in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_pair(1, 1)).map_err(|e| e.to_string())?;
        in_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| e.to_string())?;
        // NV12 frames are converted to limited-range BT.709 (see gpu_convert / convert_to_nv12).
        in_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32).ok();
        in_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32).ok();
        in_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32).ok();
    }
    unsafe { transform.SetInputType(0, &in_type, 0) }.map_err(|e| format!("设置 H.264 输入类型失败: {e}"))?;

    unsafe {
        use windows::Win32::Media::MediaFoundation::{
            MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        };
        transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0).ok();
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).ok();
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).ok();
    }
    apply_codec_controls(transform, bitrate, gop_frames);
    Ok(out_type)
}

/// Enumerate registered H.264 encoder MFTs accepting NV12 and producing H.264.
fn find_h264_transforms(width: u32, height: u32, fps: u32) -> Result<Vec<IMFTransform>, String> {
    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, MFTEnumEx, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_REGISTER_TYPE_INFO,
    };
    use windows::Win32::System::Com::CoTaskMemFree;
    let _ = (width, height, fps);
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    let mut transforms = Vec::new();
    let mut first_error = String::new();
    // Prefer synchronous inbox encoders (stable across all Windows 11 machines). Hardware
    // MFTs are async and require a D3D11 device-manager pipeline; the shared-memory path
    // is tried only as a fallback candidate before the software encoder.
    for flags in [
        MFT_ENUM_FLAG(1 | 64),  // SYNCMFT | SORTANDFILTER (inbox software encoder)
        MFT_ENUM_FLAG(63 | 64), // ALL | SORTANDFILTER fallback
    ] {
        let mut ptr: *mut Option<IMFActivate> = ptr::null_mut();
        let mut count: u32 = 0;
        let res = unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                Some(&input),
                Some(&output),
                &mut ptr,
                &mut count,
            )
        };
        if let Err(e) = res {
            if first_error.is_empty() {
                first_error = format!("MFTEnumEx: {e}");
            }
            continue;
        }
        if !ptr.is_null() && count > 0 {
            let acts = unsafe { std::slice::from_raw_parts(ptr, count as usize) };
            for act in acts {
                if let Some(a) = act {
                    match unsafe { a.ActivateObject::<IMFTransform>() } {
                        Ok(t) => transforms.push(t),
                        Err(e) => {
                            if first_error.is_empty() {
                                first_error = format!("ActivateObject: {e}");
                            }
                        }
                    }
                }
            }
        }
        if !ptr.is_null() {
            unsafe { CoTaskMemFree(Some(ptr as *const c_void)) };
        }
        if !transforms.is_empty() {
            break;
        }
    }
    if transforms.is_empty() {
        Err(if first_error.is_empty() { "未找到 H.264 编码器 MFT".into() } else { first_error })
    } else {
        Ok(transforms)
    }
}

impl H264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self, String> {
        ensure_mf()?;
        let width = width & !1;
        let height = height & !1;
        if width < 16 || height < 16 {
            return Err("H.264: frame size too small".into());
        }
        let fps = fps.clamp(5, 120);
        let bitrate = bitrate.max(300_000);

        let transforms = find_h264_transforms(width, height, fps)?;
        let gop_frames = (fps * 2).clamp(30, 240);
        let mut last_err = String::new();
        let mut chosen: Option<(IMFTransform, IMFMediaType)> = None;
        'candidates: for t in transforms {
            // High profile adds 8x8 transforms and a wider transform set (~10% better
            // compression at the same quality); fall back to Main / auto for encoders
            // that reject the profile attribute.
            for profile in [Some(eAVEncH264VProfile_High), Some(eAVEncH264VProfile_Main), None] {
                match configure_transform(&t, width, height, fps, bitrate, profile, gop_frames) {
                    Ok(out_type) => {
                        chosen = Some((t, out_type));
                        break 'candidates;
                    }
                    Err(e) => {
                        last_err = e;
                    }
                }
            }
        }
        let (transform, out_type) = chosen.ok_or_else(|| format!("没有可用的 H.264 编码器 MFT: {last_err}"))?;
        let mut encoder_name = String::from("H.264 Encoder MFT");
        if let Ok(attrs) = unsafe { transform.GetAttributes() } {
            let mut buf = [0u16; 128];
            let mut len: u32 = 0;
            if unsafe {
                attrs.GetString(
                    &windows::Win32::Media::MediaFoundation::MFT_FRIENDLY_NAME_Attribute,
                    &mut buf,
                    Some(&mut len),
                )
            }
            .is_ok()
            {
                encoder_name = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
            }
        }
        
        // Pull SPS/PPS from the output media type if the encoder publishes a sequence header.
        let mut sps = Vec::new();
        let mut pps = Vec::new();
        let current_out = unsafe { transform.GetOutputCurrentType(0) }.or(Ok::<_, windows::core::Error>(out_type.clone()));
        if let Ok(t) = current_out {
            if let Some((s, p)) = read_sequence_header(&t) {
                sps = s;
                pps = p;
            }
        }

        let stream_info = unsafe { transform.GetOutputStreamInfo(0) }.map_err(|e| e.to_string())?;
        let provides_samples = (stream_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
        let frame_size = width * height * 3 / 2;
        let out_cb_size = stream_info.cbSize.max(width * height * 2).max(64 * 1024);

        let timescale = fps * 1000;
        let mut enc = Self {
            transform,
            width,
            height,
            fps,
            bitrate,
            timescale,
            frame_dur_ticks: 1000,
            frame_dur_hns: 10_000_000 / fps as i64,
            frame_index: 0,
            out_cb_size: out_cb_size.max(frame_size),
            provides_samples,
            sps,
            pps,
            init_segment: None,
            pending: VecDeque::new(),
            force_keyframe: false,
            error_count: 0,
            encoder_name,
            output_sample: None,
            input_sample: None,
        };
        if !enc.sps.is_empty() && !enc.pps.is_empty() {
            enc.init_segment = Some(build_init_segment(
                enc.width as u16,
                enc.height as u16,
                enc.timescale,
                enc.frame_dur_ticks,
                &enc.sps,
                &enc.pps,
            ));
        }
        Ok(enc)
    }

    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn fps(&self) -> u32 {
        self.fps
    }
    pub fn bitrate(&self) -> u32 {
        self.bitrate
    }
    pub fn timescale(&self) -> u32 {
        self.timescale
    }
    pub fn frame_dur_ticks(&self) -> u64 {
        self.frame_dur_ticks
    }
    pub fn frame_dur_hns(&self) -> i64 {
        self.frame_dur_hns
    }
    pub fn init_segment(&self) -> Option<&[u8]> {
        self.init_segment.as_deref()
    }
    pub fn codec_string(&self) -> Option<String> {
        let sps = self.sps.first()?;
        if sps.len() >= 4 {
            Some(format!("avc1.{:02X}{:02X}{:02X}", sps[1], sps[2], sps[3]))
        } else {
            None
        }
    }
    pub fn encoder_name(&self) -> &str {
        &self.encoder_name
    }

    /// Update the CBR target bitrate without recreating the encoder / stream.
    /// Returns false when the MFT rejects the dynamic rate-control update.
    pub fn set_bitrate(&mut self, bitrate: u32) -> bool {
        let bitrate = bitrate.clamp(300_000, 60_000_000);
        if bitrate == self.bitrate {
            return true;
        }
        if let Ok(codec) = self.transform.cast::<ICodecAPI>() {
            unsafe {
                if codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &ui4_variant(bitrate)).is_ok() {
                    let _ = codec.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &ui4_variant(bitrate));
                    // Keep the CBR leaky bucket at one second of the new target so a
                    // reduced rate cannot burst above it for a full second.
                    let _ = codec.SetValue(
                        &CODECAPI_AVEncCommonBufferSize,
                        &ui4_variant((bitrate / 8).max(64 * 1024)),
                    );
                    self.bitrate = bitrate;
                    return true;
                }
            }
        }
        false
    }

    /// Ask the encoder to produce an IDR picture on the next frame when supported.
    pub fn force_keyframe(&mut self) {
        self.force_keyframe = true;
        if let Ok(codec) = self.transform.cast::<ICodecAPI>() {
            unsafe {
                let _ = codec.SetValue(&CODECAPI_AVENC_VIDEO_FORCE_KEY_FRAME, &ui4_variant(1));
            }
        }
    }

    /// Encode one NV12 frame and return zero or more encoded packets.
    pub fn encode(&mut self, nv12: &[u8]) -> Result<Vec<EncodedPacket>, String> {
        let expected = (self.width * self.height * 3 / 2) as usize;
        if nv12.len() < expected {
            return Err(format!("H.264: NV12 frame too small ({} < {})", nv12.len(), expected));
        }
        let mut out = Vec::new();
        while let Some(p) = self.pending.pop_front() {
            out.push(p);
        }

        let pts = (self.frame_index as i64) * 10_000_000 / self.fps as i64;
        let input_sample = match self.input_sample.take() {
            Some(s) => s,
            None => {
                let buf: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(expected as u32).map_err(|e| e.to_string())? };
                let s: IMFSample = unsafe { MFCreateSample().map_err(|e| e.to_string())? };
                unsafe { s.AddBuffer(&buf).map_err(|e| e.to_string())? };
                s
            }
        };
        let input_buf = unsafe { input_sample.GetBufferByIndex(0).map_err(|e| e.to_string())? };
        unsafe {
            let mut ptr: *mut u8 = ptr::null_mut();
            input_buf.Lock(&mut ptr, None, None).map_err(|e| e.to_string())?;
            ptr::copy_nonoverlapping(nv12.as_ptr(), ptr, expected);
            input_buf.Unlock().map_err(|e| e.to_string())?;
            input_buf.SetCurrentLength(expected as u32).map_err(|e| e.to_string())?;
            input_sample.SetSampleTime(pts).map_err(|e| e.to_string())?;
            input_sample.SetSampleDuration(self.frame_dur_hns).map_err(|e| e.to_string())?;
            self.transform.ProcessInput(0, &input_sample, 0).map_err(|e| format!("H.264 ProcessInput: {e}"))?;
        }
        self.frame_index += 1;
        if self.force_keyframe {
            self.force_keyframe = false;
        }

        // Drain all available output samples.
        for _ in 0..8 {
            let mut data = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut alloc_sample: Option<IMFSample> = None;
            if !self.provides_samples {
                let s = match self.output_sample.take() {
                    Some(s) => {
                        if let Ok(b) = unsafe { s.GetBufferByIndex(0) } {
                            let _ = unsafe { b.SetCurrentLength(0) };
                        }
                        s
                    }
                    None => {
                        let s: IMFSample = unsafe { MFCreateSample().map_err(|e| e.to_string())? };
                        let b: IMFMediaBuffer =
                            unsafe { MFCreateMemoryBuffer(self.out_cb_size).map_err(|e| e.to_string())? };
                        unsafe {
                            s.AddBuffer(&b).map_err(|e| e.to_string())?;
                        }
                        s
                    }
                };
                alloc_sample = Some(s);
            }
            if let Some(s) = &alloc_sample {
                data.pSample = ManuallyDrop::new(Some(s.clone()));
            }
            let mut status: u32 = 0;
            let res = unsafe { self.transform.ProcessOutput(0, std::slice::from_mut(&mut data), &mut status) };
            // Take ownership of whatever the MFT returned in pSample.
            let returned: Option<IMFSample> = unsafe { ManuallyDrop::take(&mut data.pSample) };
            unsafe {
                let _ = ManuallyDrop::take(&mut data.pEvents);
            }
            match res {
                Ok(()) => {
                    let mut sample = returned.or(alloc_sample);
                    if let Some(sample_ref) = &sample {
                        if let Ok(bytes) = read_sample_bytes(sample_ref) {
                            if !bytes.is_empty() {
                                if let Some(pkt) = self.process_bitstream(&bytes, sample_ref) {
                                    out.push(pkt);
                                }
                            }
                        }
                    }
                    if !self.provides_samples {
                        if let Some(sample_ref) = &sample {
                            let enough = unsafe { sample_ref.GetBufferByIndex(0) }
                                .ok()
                                .and_then(|b| unsafe { b.GetMaxLength() }.ok())
                                .map(|max_len| max_len >= self.out_cb_size)
                                .unwrap_or(false);
                            if enough {
                                self.output_sample = sample.take();
                            }
                        }
                    }
                    continue;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    if !self.provides_samples {
                        self.output_sample = returned.or(alloc_sample);
                    }
                    break;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // Output type changed (typically on the first frame of hardware MFTs):
                    // re-negotiate the output type and refresh SPS/PPS + output buffer size.
                    self.output_sample = None;
                    let new_type = unsafe { self.transform.GetOutputCurrentType(0) }
                        .or_else(|_| unsafe { self.transform.GetOutputAvailableType(0, 0) });
                    if let Ok(t) = new_type {
                        if let Some((s, p)) = read_sequence_header(&t) {
                            if !s.is_empty() && !p.is_empty() {
                                self.sps = s;
                                self.pps = p;
                                self.init_segment = Some(build_init_segment(
                                    self.width as u16,
                                    self.height as u16,
                                    self.timescale,
                                    self.frame_dur_ticks,
                                    &self.sps,
                                    &self.pps,
                                ));
                            }
                        }
                        let _ = unsafe { self.transform.SetOutputType(0, &t, 0) };
                    }
                    if let Ok(info) = unsafe { self.transform.GetOutputStreamInfo(0) } {
                        self.provides_samples =
                            (info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
                        self.out_cb_size = info.cbSize.max(self.width * self.height * 2).max(64 * 1024);
                    }
                    continue;
                }
                Err(e) => {
                    self.output_sample = None;
                    self.error_count += 1;
                    return Err(format!("H.264 ProcessOutput: {e}"));
                }
            }
        }
        self.input_sample = Some(input_sample);
        Ok(out)
    }

    fn process_bitstream(&mut self, bytes: &[u8], sample: &IMFSample) -> Option<EncodedPacket> {
        let clean_point = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint).map(|v| v != 0).unwrap_or(false) };
        let mut nals = split_nals(bytes);
        if nals.is_empty() {
            nals.push(bytes.to_vec());
        }
        let mut avcc = Vec::with_capacity(bytes.len() + 16);
        let mut has_idr = false;
        let mut changed_sps_pps = false;
        for raw_nal in &nals {
            if raw_nal.is_empty() {
                continue;
            }
            let nal_type = raw_nal[0] & 0x1f;
            let fixed_sps = if nal_type == 7 { ensure_bt709_vui_sps(raw_nal) } else { None };
            let nal: &[u8] = fixed_sps.as_deref().unwrap_or(raw_nal.as_slice());
            match nal_type {
                7 => {
                    if !self.sps.iter().any(|s| s.as_slice() == nal) {
                        self.sps.push(nal.to_vec());
                        changed_sps_pps = true;
                    }
                }
                8 => {
                    if !self.pps.iter().any(|p| p.as_slice() == nal) {
                        self.pps.push(nal.to_vec());
                        changed_sps_pps = true;
                    }
                }
                5 => has_idr = true,
                _ => {}
            }
            avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            avcc.extend_from_slice(nal);
        }
        if changed_sps_pps && !self.sps.is_empty() && !self.pps.is_empty() {
            self.init_segment = Some(build_init_segment(
                self.width as u16,
                self.height as u16,
                self.timescale,
                self.frame_dur_ticks,
                &self.sps,
                &self.pps,
            ));
        }
        Some(EncodedPacket {
            avcc,
            keyframe: has_idr || clean_point,
        })
    }

    /// Append one Annex B access unit (used by tests to verify encoder configuration).
    pub fn build_seq_header_avcc(sps: &[Vec<u8>], pps: &[Vec<u8>]) -> Vec<u8> {
        build_avcc(sps, pps)
    }
}

fn read_sample_bytes(sample: &IMFSample) -> Result<Vec<u8>, String> {
    let buf = unsafe { sample.ConvertToContiguousBuffer().map_err(|e| e.to_string())? };
    let mut ptr: *mut u8 = ptr::null_mut();
    let mut len: u32 = 0;
    unsafe {
        buf.Lock(&mut ptr, None, Some(&mut len)).map_err(|e| e.to_string())?;
        let slice = std::slice::from_raw_parts(ptr, len as usize);
        let out = slice.to_vec();
        buf.Unlock().map_err(|e| e.to_string())?;
        Ok(out)
    }
}

fn read_sequence_header(t: &IMFMediaType) -> Option<(Vec<Vec<u8>>, Vec<Vec<u8>>)> {
    unsafe {
        let size = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()?;
        if size == 0 || size > 16 * 1024 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let mut got = 0u32;
        t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, Some(&mut got)).ok()?;
        buf.truncate(got as usize);
        parse_sequence_header(&buf)
    }
}

/// Parse MF_MT_MPEG_SEQUENCE_HEADER. Encoders emit either an AVCDecoderConfigurationRecord
/// (starts with 0x01) or an Annex B byte stream with SPS/PPS NAL units.
fn parse_sequence_header(buf: &[u8]) -> Option<(Vec<Vec<u8>>, Vec<Vec<u8>>)> {
    if buf.is_empty() {
        return None;
    }
    let mut sps = Vec::new();
    let mut pps = Vec::new();
    if buf[0] == 1 && buf.len() > 8 {
        // AVCDecoderConfigurationRecord
        let mut off = 5usize;
        let num_sps = (buf[off] & 0x1f) as usize;
        off += 1;
        for _ in 0..num_sps {
            if off + 2 > buf.len() {
                break;
            }
            let len = u16::from_be_bytes([buf[off], buf[off + 1]]) as usize;
            off += 2;
            if off + len > buf.len() {
                break;
            }
            sps.push(buf[off..off + len].to_vec());
            off += len;
        }
        if off < buf.len() {
            let num_pps = buf[off] as usize;
            off += 1;
            for _ in 0..num_pps {
                if off + 2 > buf.len() {
                    break;
                }
                let len = u16::from_be_bytes([buf[off], buf[off + 1]]) as usize;
                off += 2;
                if off + len > buf.len() {
                    break;
                }
                pps.push(buf[off..off + len].to_vec());
                off += len;
            }
        }
    } else {
        for nal in split_nals(buf) {
            if nal.is_empty() {
                continue;
            }
            match nal[0] & 0x1f {
                7 => sps.push(nal),
                8 => pps.push(nal),
                _ => {}
            }
        }
    }
    if sps.is_empty() || pps.is_empty() {
        None
    } else {
        // Normalise SPS VUI at ingestion so out-of-band avcC and in-band SPS stay identical.
        let sps = sps
            .into_iter()
            .map(|s| ensure_bt709_vui_sps(&s).unwrap_or(s))
            .collect();
        Some((sps, pps))
    }
}

/// Split an Annex B bitstream into NAL units (start-code delimited).
fn split_nals(data: &[u8]) -> Vec<Vec<u8>> {
    let starts_with_start_code = data.len() >= 3
        && ((data[0] == 0 && data[1] == 0 && data[2] == 1)
            || (data.len() >= 4 && data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 1));
    if !starts_with_start_code {
        // Already length-prefixed AVCC? Split into NAL payloads if it parses cleanly.
        let mut out = Vec::new();
        let mut off = 0usize;
        let mut ok = !data.is_empty();
        while off + 4 <= data.len() {
            let len = u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as usize;
            off += 4;
            if len == 0 || off + len > data.len() {
                ok = false;
                break;
            }
            out.push(data[off..off + len].to_vec());
            off += len;
        }
        if ok && off == data.len() {
            return out;
        }
        return vec![data.to_vec()];
    }
    let mut positions = Vec::new();
    let mut i = 2usize;
    while i + 1 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            positions.push(i);
            i += 3;
            continue;
        }
        i += 1;
    }
    let mut out = Vec::new();
    for (idx, &pos) in positions.iter().enumerate() {
        let mut start = pos + 3;
        // Trim a leading zero belonging to a 4-byte start code.
        if pos > 0 && data[pos - 1] == 0 {
            start = pos + 3;
        }
        let end = positions.get(idx + 1).map(|&p| if p > 0 && data[p - 1] == 0 { p - 1 } else { p }).unwrap_or(data.len());
        if start < end {
            out.push(data[start..end].to_vec());
        }
    }
    out
}

// ============================================================================
// Fragmented MP4 (fMP4) muxer
// ============================================================================

fn push_box(out: &mut Vec<u8>, typ: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
    out.extend_from_slice(typ);
    out.extend_from_slice(payload);
}

fn full_box(typ: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + payload.len());
    body.push(version);
    body.extend_from_slice(&flags.to_be_bytes()[1..]);
    body.extend_from_slice(payload);
    let mut out = Vec::with_capacity(8 + body.len());
    push_box(&mut out, typ, &body);
    out
}

fn unity_matrix() -> [u8; 36] {
    let vals: [u32; 9] = [0x00010000, 0, 0, 0, 0x00010000, 0, 0, 0, 0x40000000];
    let mut out = [0u8; 36];
    for (i, v) in vals.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

fn build_avcc(sps: &[Vec<u8>], pps: &[Vec<u8>]) -> Vec<u8> {
    let mut payload = Vec::new();
    // Always propagate the explicit BT.709 VUI even if a caller bypassed ingestion.
    let fixed_sps: Vec<Vec<u8>> = sps
        .iter()
        .map(|s| ensure_bt709_vui_sps(s).unwrap_or_else(|| s.clone()))
        .collect();
    let first = fixed_sps.first().map(|v| v.as_slice()).unwrap_or(&[]);
    let profile = first.get(1).copied().unwrap_or(0x42);
    let compat = first.get(2).copied().unwrap_or(0xc0);
    let level = first.get(3).copied().unwrap_or(0x20);
    payload.push(1);
    payload.push(profile);
    payload.push(compat);
    payload.push(level);
    payload.push(0xff); // reserved 6 bits + lengthSizeMinusOne = 3 (4-byte lengths)
    payload.push(0xe0 | (fixed_sps.len().min(31) as u8));
    for s in fixed_sps.iter().take(31) {
        payload.extend_from_slice(&(s.len() as u16).to_be_bytes());
        payload.extend_from_slice(s);
    }
    payload.push(pps.len().min(255) as u8);
    for p in pps.iter().take(255) {
        payload.extend_from_slice(&(p.len() as u16).to_be_bytes());
        payload.extend_from_slice(p);
    }
    let mut out = Vec::with_capacity(payload.len() + 8);
    push_box(&mut out, b"avcC", &payload);
    out
}

/// ISO-BMFF `colr` box (`nclx`) describing BT.709 limited-range video.
fn build_colr_bt709() -> Vec<u8> {
    let mut payload = Vec::with_capacity(11);
    payload.extend_from_slice(b"nclx"); // colour_type
    payload.extend_from_slice(&1u16.to_be_bytes()); // colour_primaries = BT.709
    payload.extend_from_slice(&1u16.to_be_bytes()); // transfer_characteristics = BT.709
    payload.extend_from_slice(&1u16.to_be_bytes()); // matrix_coefficients = BT.709
    payload.push(0); // full_range_flag = 0 (limited / 16..235) + reserved bits
    let mut out = Vec::with_capacity(19);
    push_box(&mut out, b"colr", &payload);
    out
}

/// Bit reader over an RBSP (emulation-prevention bytes already removed).
struct RbspBits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> RbspBits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos >> 3)?;
        let value = (byte >> (7 - (self.pos & 7))) & 1;
        self.pos += 1;
        Some(value as u32)
    }

    fn bits(&mut self, count: usize) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..count {
            value = (value << 1) | self.bit()?;
        }
        Some(value)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let info = self.bits(zeros)? as u64;
        Some(((1u64 << zeros) - 1 + info) as u32)
    }

    fn se(&mut self) -> Option<i32> {
        let code = self.ue()? as i64;
        let magnitude = ((code + 1) / 2) as i32;
        Some(if code & 1 == 1 { magnitude } else { -magnitude })
    }
}

/// Bit buffer used to rebuild an SPS RBSP with an explicit BT.709 VUI signal.
struct BitBuf {
    bits: Vec<u8>,
}

impl BitBuf {
    fn new() -> Self {
        Self { bits: Vec::new() }
    }

    fn put_bit(&mut self, value: u32) {
        self.bits.push((value & 1) as u8);
    }

    fn put_bits(&mut self, value: u32, count: usize) {
        for shift in (0..count).rev() {
            self.put_bit((value >> shift) & 1);
        }
    }

    fn copy_range(&mut self, src: &[u8], from: usize, to: usize) {
        for pos in from..to {
            let byte = src[pos >> 3];
            self.bits.push((byte >> (7 - (pos & 7))) & 1);
        }
    }

    fn finish_rbsp(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.bits.len() / 8 + 2);
        let mut current = 0u8;
        let mut filled = 0usize;
        for &bit in &self.bits {
            current = (current << 1) | (bit & 1);
            filled += 1;
            if filled == 8 {
                out.push(current);
                current = 0;
                filled = 0;
            }
        }
        // rbsp_trailing_bits: one stop bit followed by zero alignment bits.
        current = (current << 1) | 1;
        filled += 1;
        while filled < 8 {
            current <<= 1;
            filled += 1;
        }
        out.push(current);
        out
    }
}

fn ebsp_to_rbsp(ebsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ebsp.len());
    let mut zeros = 0usize;
    for &byte in ebsp {
        if zeros == 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        out.push(byte);
        if byte == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

fn rbsp_to_ebsp(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + rbsp.len() / 64);
    let mut zeros = 0usize;
    for &byte in rbsp {
        if zeros >= 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(byte);
        if byte == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

/// Number of payload bits in an RBSP before `rbsp_trailing_bits` (position of the
/// final stop bit, which is the least-significant set bit of the last non-zero byte).
fn rbsp_payload_bits(rbsp: &[u8]) -> Option<usize> {
    let last = rbsp.iter().rposition(|&b| b != 0)?;
    let lowest_set_bit = 7 - rbsp[last].trailing_zeros() as usize;
    Some(last * 8 + lowest_set_bit)
}

fn skip_scaling_list(br: &mut RbspBits<'_>, size: usize) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta_scale = br.se()?;
            next_scale = (last_scale + delta_scale + 256) % 256;
        }
        last_scale = if next_scale == 0 { last_scale } else { next_scale };
    }
    Some(())
}

fn write_bt709_vui_signal(bw: &mut BitBuf) {
    bw.put_bit(1); // video_signal_type_present_flag
    bw.put_bits(5, 3); // video_format = 5 (unspecified)
    bw.put_bit(0); // video_full_range_flag = 0 (limited range 16..235)
    bw.put_bit(1); // colour_description_present_flag
    bw.put_bits(1, 8); // colour_primaries = BT.709
    bw.put_bits(1, 8); // transfer_characteristics = BT.709
    bw.put_bits(1, 8); // matrix_coefficients = BT.709
}

/// Rewrite an H.264 SPS so its VUI explicitly signals BT.709 primaries, transfer,
/// matrix and limited range. Media Foundation's inbox H.264 encoder leaves
/// `video_signal_type_present_flag=0`, which lets some decoders (notably Safari /
/// AVFoundation and hardware TV paths) guess full range and render washed-out video.
pub(crate) fn ensure_bt709_vui_sps(sps: &[u8]) -> Option<Vec<u8>> {
    if sps.len() < 4 || (sps[0] & 0x1f) != 7 {
        return None;
    }
    let rbsp = ebsp_to_rbsp(&sps[1..]);
    let payload_bits = rbsp_payload_bits(&rbsp)?;
    let mut br = RbspBits::new(&rbsp);
    let profile_idc = br.bits(8)?;
    br.bits(8)?; // constraint_set flags + reserved
    br.bits(8)?; // level_idc
    br.ue()?; // seq_parameter_set_id
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format_idc = br.ue()?;
        if chroma_format_idc == 3 {
            br.bit()?; // separate_colour_plane_flag
        }
        br.ue()?; // bit_depth_luma_minus8
        br.ue()?; // bit_depth_chroma_minus8
        br.bit()?; // qpprime_y_zero_transform_bypass_flag
        if br.bit()? == 1 {
            let count = if chroma_format_idc == 3 { 12 } else { 8 };
            for index in 0..count {
                if br.bit()? == 1 {
                    skip_scaling_list(&mut br, if index < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    br.ue()?; // log2_max_frame_num_minus4
    let poc_type = br.ue()?; // pic_order_cnt_type
    match poc_type {
        0 => {
            br.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            br.bit()?; // delta_pic_order_always_zero_flag
            br.se()?; // offset_for_non_ref_pic
            br.se()?; // offset_for_top_to_bottom_field
            let cycle = br.ue()? as usize;
            if cycle > 255 {
                return None;
            }
            for _ in 0..cycle {
                br.se()?;
            }
        }
        _ => {}
    }
    br.ue()?; // max_num_ref_frames
    br.bit()?; // gaps_in_frame_num_value_allowed_flag
    br.ue()?; // pic_width_in_mbs_minus1
    br.ue()?; // pic_height_in_map_units_minus1
    let frame_mbs_only = br.bit()?;
    if frame_mbs_only == 0 {
        br.bit()?; // mb_adaptive_frame_field_flag
    }
    br.bit()?; // direct_8x8_inference_flag
    if br.bit()? == 1 {
        for _ in 0..4 {
            br.ue()?; // frame_crop_left/right/top/bottom_offset
        }
    }
    let vui_flag_pos = br.pos;
    let mut bw = BitBuf::new();
    if br.bit()? == 1 {
        // Existing VUI: keep everything around video_signal_type, replace only that block.
        if br.bit()? == 1 {
            let idc = br.bits(8)?;
            if idc == 255 {
                br.bits(16)?; // sar_width
                br.bits(16)?; // sar_height
            }
        }
        if br.bit()? == 1 {
            br.bit()?; // overscan_appropriate_flag
        }
        let flag_pos = br.pos;
        if br.bit()? == 1 {
            br.bits(3)?; // video_format
            br.bit()?; // video_full_range_flag
            if br.bit()? == 1 {
                br.bits(24)?; // colour primaries + transfer + matrix
            }
        }
        let suffix_start = br.pos;
        if flag_pos > payload_bits || suffix_start > payload_bits {
            return None;
        }
        bw.copy_range(&rbsp, 0, flag_pos);
        write_bt709_vui_signal(&mut bw);
        bw.copy_range(&rbsp, suffix_start, payload_bits);
    } else {
        // No VUI at all: flip vui_parameters_present_flag and append minimal BT.709 VUI.
        if vui_flag_pos > payload_bits {
            return None;
        }
        bw.copy_range(&rbsp, 0, vui_flag_pos);
        bw.put_bit(1); // vui_parameters_present_flag
        bw.put_bit(0); // aspect_ratio_info_present_flag
        bw.put_bit(0); // overscan_info_present_flag
        write_bt709_vui_signal(&mut bw);
        // chroma_loc_info_present, timing_info_present, nal_hrd, vcl_hrd,
        // pic_struct_present, bitstream_restriction — all absent.
        for _ in 0..6 {
            bw.put_bit(0);
        }
    }
    let new_rbsp = bw.finish_rbsp();
    let escaped = rbsp_to_ebsp(&new_rbsp);
    let mut out = Vec::with_capacity(escaped.len() + 1);
    out.push(sps[0]);
    out.extend_from_slice(&escaped);
    Some(out)
}

/// Build the fMP4 initialization segment (`ftyp` + `moov`) for a single H.264 video track.
pub fn build_init_segment(
    width: u16,
    height: u16,
    timescale: u32,
    _frame_dur_ticks: u64,
    sps: &[Vec<u8>],
    pps: &[Vec<u8>],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(1024);
    // ftyp: isom / iso6 / avc1 / mp41
    let mut ftyp = Vec::new();
    ftyp.extend_from_slice(b"isom");
    ftyp.extend_from_slice(&0x200u32.to_be_bytes());
    ftyp.extend_from_slice(b"isomiso6avc1mp41");
    push_box(&mut out, b"ftyp", &ftyp);

    // mvhd (version 0)
    let mut mvhd = Vec::new();
    mvhd.extend_from_slice(&0u32.to_be_bytes()); // creation
    mvhd.extend_from_slice(&0u32.to_be_bytes()); // modification
    mvhd.extend_from_slice(&1000u32.to_be_bytes()); // movie timescale
    mvhd.extend_from_slice(&0u32.to_be_bytes()); // duration (unknown/fragmented)
    mvhd.extend_from_slice(&0x00010000u32.to_be_bytes()); // rate
    mvhd.extend_from_slice(&0x0100u16.to_be_bytes()); // volume
    mvhd.extend_from_slice(&0u16.to_be_bytes()); // reserved
    mvhd.extend_from_slice(&0u64.to_be_bytes()); // reserved
    mvhd.extend_from_slice(&unity_matrix());
    mvhd.extend_from_slice(&[0u8; 24]); // pre_defined
    mvhd.extend_from_slice(&2u32.to_be_bytes()); // next_track_ID

    // tkhd (version 0, flags 7)
    let mut tkhd = Vec::new();
    tkhd.extend_from_slice(&0u32.to_be_bytes());
    tkhd.extend_from_slice(&0u32.to_be_bytes());
    tkhd.extend_from_slice(&1u32.to_be_bytes()); // track_ID
    tkhd.extend_from_slice(&0u32.to_be_bytes()); // reserved
    tkhd.extend_from_slice(&0u32.to_be_bytes()); // duration
    tkhd.extend_from_slice(&0u64.to_be_bytes()); // reserved
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // layer
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // volume
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // reserved
    tkhd.extend_from_slice(&unity_matrix());
    tkhd.extend_from_slice(&((width as u32) << 16).to_be_bytes());
    tkhd.extend_from_slice(&((height as u32) << 16).to_be_bytes());
    let tkhd_box = full_box(b"tkhd", 0, 0x000007, &tkhd);

    // mdhd (version 0)
    let mut mdhd = Vec::new();
    mdhd.extend_from_slice(&0u32.to_be_bytes());
    mdhd.extend_from_slice(&0u32.to_be_bytes());
    mdhd.extend_from_slice(&timescale.to_be_bytes());
    mdhd.extend_from_slice(&0u32.to_be_bytes());
    mdhd.extend_from_slice(&0x55c4u16.to_be_bytes()); // language "und"
    mdhd.extend_from_slice(&0u16.to_be_bytes());
    let mdhd_box = full_box(b"mdhd", 0, 0, &mdhd);

    // hdlr
    let mut hdlr = Vec::new();
    hdlr.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    hdlr.extend_from_slice(b"vide");
    hdlr.extend_from_slice(&[0u8; 12]);
    hdlr.extend_from_slice(b"VideoHandler\0");
    let hdlr_box = full_box(b"hdlr", 0, 0, &hdlr);

    // vmhd
    let mut vmhd = Vec::new();
    vmhd.extend_from_slice(&0u16.to_be_bytes()); // graphicsmode
    vmhd.extend_from_slice(&[0u8; 6]); // opcolor
    let vmhd_box = full_box(b"vmhd", 0, 1, &vmhd);

    // dinf / dref / url
    let url_box = full_box(b"url ", 0, 1, &[]);
    let mut dref = Vec::new();
    dref.extend_from_slice(&1u32.to_be_bytes());
    dref.extend_from_slice(&url_box);
    let dref_box = full_box(b"dref", 0, 0, &dref);
    let mut dinf_box = Vec::new();
    push_box(&mut dinf_box, b"dinf", &dref_box);

    // stsd / avc1 / avcC
    let avcc = build_avcc(sps, pps);
    let mut avc1 = Vec::with_capacity(78 + avcc.len());
    avc1.extend_from_slice(&[0u8; 6]); // reserved
    avc1.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    avc1.extend_from_slice(&[0u8; 16]); // pre_defined + reserved + pre_defined[3]
    avc1.extend_from_slice(&width.to_be_bytes());
    avc1.extend_from_slice(&height.to_be_bytes());
    avc1.extend_from_slice(&0x00480000u32.to_be_bytes()); // horizresolution 72dpi
    avc1.extend_from_slice(&0x00480000u32.to_be_bytes()); // vertresolution
    avc1.extend_from_slice(&0u32.to_be_bytes()); // reserved
    avc1.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    let mut cname = [0u8; 32];
    let name = b"LumaPlay H.264";
    cname[0] = name.len() as u8;
    cname[1..1 + name.len()].copy_from_slice(name);
    avc1.extend_from_slice(&cname);
    avc1.extend_from_slice(&0x0018u16.to_be_bytes()); // depth
    avc1.extend_from_slice(&0xffffu16.to_be_bytes()); // pre_defined = -1
    avc1.extend_from_slice(&avcc);
    // Explicit BT.709 limited-range colour metadata for Safari / AVFoundation and
    // other fMP4 consumers that read the sample entry instead of the SPS VUI.
    avc1.extend_from_slice(&build_colr_bt709());
    let mut avc1_box = Vec::new();
    push_box(&mut avc1_box, b"avc1", &avc1);
    let mut stsd = Vec::new();
    stsd.extend_from_slice(&1u32.to_be_bytes());
    stsd.extend_from_slice(&avc1_box);
    let stsd_box = full_box(b"stsd", 0, 0, &stsd);

    // Empty sample tables: all samples live in movie fragments.
    let stts_box = full_box(b"stts", 0, 0, &0u32.to_be_bytes());
    let stsc_box = full_box(b"stsc", 0, 0, &0u32.to_be_bytes());
    let mut stsz_payload = Vec::new();
    stsz_payload.extend_from_slice(&0u32.to_be_bytes());
    stsz_payload.extend_from_slice(&0u32.to_be_bytes());
    let stsz_box = full_box(b"stsz", 0, 0, &stsz_payload);
    let stco_box = full_box(b"stco", 0, 0, &0u32.to_be_bytes());

    let mut stbl_box = Vec::new();
    for child in [&stsd_box, &stts_box, &stsc_box, &stsz_box, &stco_box] {
        stbl_box.extend_from_slice(child);
    }
    let mut stbl = Vec::new();
    push_box(&mut stbl, b"stbl", &stbl_box);

    let mut minf = Vec::new();
    minf.extend_from_slice(&vmhd_box);
    minf.extend_from_slice(&dinf_box);
    minf.extend_from_slice(&stbl);
    let mut minf_box = Vec::new();
    push_box(&mut minf_box, b"minf", &minf);

    let mut mdia = Vec::new();
    mdia.extend_from_slice(&mdhd_box);
    mdia.extend_from_slice(&hdlr_box);
    mdia.extend_from_slice(&minf_box);
    let mut mdia_box = Vec::new();
    push_box(&mut mdia_box, b"mdia", &mdia);

    let mut trak = Vec::new();
    trak.extend_from_slice(&tkhd_box);
    trak.extend_from_slice(&mdia_box);
    let mut trak_box = Vec::new();
    push_box(&mut trak_box, b"trak", &trak);

    // mvex / trex
    let mut trex = Vec::new();
    trex.extend_from_slice(&1u32.to_be_bytes()); // track_ID
    trex.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
    trex.extend_from_slice(&0u32.to_be_bytes()); // default_sample_duration
    trex.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
    trex.extend_from_slice(&0u32.to_be_bytes()); // default_sample_flags
    let trex_box = full_box(b"trex", 0, 0, &trex);
    let mut mvex = Vec::new();
    mvex.extend_from_slice(&trex_box);
    let mut mvex_box = Vec::new();
    push_box(&mut mvex_box, b"mvex", &mvex);

    let mut moov = Vec::new();
    moov.extend_from_slice(&full_box(b"mvhd", 0, 0, &mvhd));
    moov.extend_from_slice(&trak_box);
    moov.extend_from_slice(&mvex_box);
    push_box(&mut out, b"moov", &moov);
    out
}

/// Build a complete single-sample movie fragment (`moof` + `mdat`).
/// `decode_ticks` is the sample presentation/decode time in track timescale units.
pub fn build_fragment(
    seq: u32,
    decode_ticks: u64,
    duration_ticks: u64,
    avcc_sample: &[u8],
    keyframe: bool,
) -> Vec<u8> {
    // mfhd
    let mfhd = full_box(b"mfhd", 0, 0, &seq.to_be_bytes());

    // tfhd: default-base-is-moof, track 1
    let tfhd = full_box(b"tfhd", 0, 0x00020000, &1u32.to_be_bytes());

    // tfdt version 1 (64-bit decode time)
    let mut tfdt_payload = Vec::with_capacity(8);
    tfdt_payload.extend_from_slice(&decode_ticks.to_be_bytes());
    let tfdt = full_box(b"tfdt", 1, 0, &tfdt_payload);

    // trun version 1, flags: data-offset | sample-duration | sample-size | sample-flags | sample-cto
    let mut trun_payload = Vec::with_capacity(24);
    trun_payload.extend_from_slice(&1u32.to_be_bytes()); // sample_count
    trun_payload.extend_from_slice(&0i32.to_be_bytes()); // data_offset (patched below)
    trun_payload.extend_from_slice(&(duration_ticks as u32).to_be_bytes());
    trun_payload.extend_from_slice(&(avcc_sample.len() as u32).to_be_bytes());
    let flags_val: u32 = if keyframe { 0x0200_0000 } else { 0x0101_0000 };
    // 0x02000000 = depends_on=none? ISO sample flags: is_leading(2 bits)=0, depends_on(2 bits)=2 (does not depend on others),
    // is_depended_on=0, has_redundancy=0, padding=0, non_sync=0 for sync samples.
    trun_payload.extend_from_slice(&flags_val.to_be_bytes());
    trun_payload.extend_from_slice(&0i32.to_be_bytes()); // sample_composition_time_offset
    let mut trun = full_box(b"trun", 1, 0x0000_0f01, &trun_payload);

    // Compute sizes: moof header (8) + mfhd + traf(header 8 + tfhd + tfdt + trun)
    let moof_size = 8 + mfhd.len() + 8 + tfhd.len() + tfdt.len() + trun.len();
    let data_offset = (moof_size + 8) as i32;
    // trun layout: size(4) + type(4) + version/flags(4) + sample_count(4) + data_offset(4).
    // The data offset is relative to the start of `moof` and points past the 8-byte
    // `mdat` header (Chrome's MSE firmware rejects a zero/relative-to-mdat offset).
    let off_pos = 8 + 4 + 4;
    trun[off_pos..off_pos + 4].copy_from_slice(&data_offset.to_be_bytes());

    let mut traf = Vec::with_capacity(8 + tfhd.len() + tfdt.len() + trun.len());
    traf.extend_from_slice(&tfhd);
    traf.extend_from_slice(&tfdt);
    traf.extend_from_slice(&trun);
    let mut traf_box = Vec::new();
    push_box(&mut traf_box, b"traf", &traf);

    let mut moof_body = Vec::with_capacity(mfhd.len() + traf_box.len());
    moof_body.extend_from_slice(&mfhd);
    moof_body.extend_from_slice(&traf_box);
    let mut out = Vec::with_capacity(8 + moof_body.len() + 8 + avcc_sample.len());
    push_box(&mut out, b"moof", &moof_body);
    out.extend_from_slice(&((avcc_sample.len() + 8) as u32).to_be_bytes());
    out.extend_from_slice(b"mdat");
    out.extend_from_slice(avcc_sample);
    out
}

/// Bitrate heuristic: bits per pixel per frame derived from the 40..95 quality slider.
pub fn bitrate_for(width: u32, height: u32, fps: u32, quality: u32) -> u32 {
    let q = quality.clamp(40, 95) as f64;
    // 40 -> 0.045 bpp, 70 -> 0.075, 85 -> 0.100, 95 -> 0.130
    let bpp = 0.045 + (q - 40.0) / 55.0 * 0.085;
    let pixels_per_sec = (width & !1) as f64 * (height & !1) as f64 * fps.max(1) as f64;
    let raw = pixels_per_sec * bpp;
    (raw as u32).clamp(1_500_000, 60_000_000)
}

/// Convert RGBA/BGRA-independent RGB pixels into NV12 (BT.709 limited range).
/// `src` has `bpp` bytes per pixel (3 for RGB24 from the scaler, 4 for RGBA readback).
pub fn convert_to_nv12(
    pool: Option<&rayon::ThreadPool>,
    src: &[u8],
    bpp: usize,
    w: usize,
    h: usize,
    dst: &mut [u8],
) {
    debug_assert!(w % 2 == 0 && h % 2 == 0);
    debug_assert!(src.len() >= w * h * bpp);
    debug_assert!(dst.len() >= w * h * 3 / 2);
    let (y_plane, uv_plane) = dst.split_at_mut(w * h);
    let y_rows = |row_start: usize, rows: &mut [u8]| {
        for (ri, out_row) in rows.chunks_mut(w).enumerate() {
            let y = row_start + ri;
            let srow = &src[(y * w) * bpp..(y * w + w) * bpp];
            for x in 0..w {
                let p = &srow[x * bpp..x * bpp + bpp];
                let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
                // BT.709 limited range: Y = 16 + 219/255 * (0.2126 R + 0.7152 G + 0.0722 B).
                out_row[x] = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16).clamp(0, 255) as u8;
            }
        }
    };
    let uv_rows = |row_start: usize, rows: &mut [u8]| {
        let uv_w = w / 2;
        for (ri, out_row) in rows.chunks_mut(uv_w * 2).enumerate() {
            let y = row_start + ri;
            let r0 = &src[(2 * y * w) * bpp..((2 * y + 1) * w) * bpp];
            let r1 = &src[((2 * y + 1) * w) * bpp..((2 * y + 2) * w) * bpp];
            for x in 0..uv_w {
                let mut sr = 0i32;
                let mut sg = 0i32;
                let mut sb = 0i32;
                for (row, base) in [(r0, 2 * x * bpp), (r1, 2 * x * bpp), (r0, (2 * x + 1) * bpp), (r1, (2 * x + 1) * bpp)] {
                    let p = &row[base..base + bpp];
                    sr += p[0] as i32;
                    sg += p[1] as i32;
                    sb += p[2] as i32;
                }
                let (r, g, b) = (sr / 4, sg / 4, sb / 4);
                // BT.709 chroma: U = -0.114572 R - 0.385428 G + 0.5 B; V = 0.5 R - 0.454153 G - 0.045847 B.
                let u = (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                let v = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                out_row[x * 2] = u;
                out_row[x * 2 + 1] = v;
            }
        }
    };
    if let Some(pool) = pool {
        pool.install(|| {
            use rayon::prelude::*;
            let chunk = 8.max(1);
            y_plane
                .par_chunks_mut(w * chunk)
                .enumerate()
                .for_each(|(ci, rows)| y_rows(ci * chunk, rows));
            uv_plane
                .par_chunks_mut((w / 2) * 2 * chunk)
                .enumerate()
                .for_each(|(ci, rows)| uv_rows(ci * chunk, rows));
        });
    } else {
        y_rows(0, y_plane);
        uv_rows(0, uv_plane);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mft_encoder_produces_idr_and_pframes() {
        let w = 640u32;
        let h = 360u32;
        let mut enc = H264Encoder::new(w, h, 60, 4_000_000).expect("encoder init");
        let mut frame = vec![0u8; (w * h * 3 / 2) as usize];
        // Y gradient + neutral chroma so the encoder emits a non trivial bitstream.
        for y in 0..h {
            for x in 0..w {
                frame[(y * w + x) as usize] = ((x * 255 / w + y * 255 / h) / 2) as u8;
            }
        }
        for b in frame[(w * h) as usize..].iter_mut() {
            *b = 128;
        }
        let mut total = 0usize;
        let mut keyframes = 0;
        let mut last = None;
        for i in 0..30 {
            frame[0] = i as u8;
            let pkts = enc.encode(&frame).expect("encode");
            for p in pkts {
                total += p.avcc.len();
                if p.keyframe {
                    keyframes += 1;
                }
                last = Some(p);
            }
        }
        assert!(total > 1000, "encoded bytes {total}");
        assert!(keyframes >= 1, "no keyframe produced");
        assert!(enc.init_segment().is_some(), "init segment missing");
        assert!(enc.codec_string().is_some());
        let init = enc.init_segment().unwrap();
        assert_eq!(&init[4..8], b"ftyp");
        assert!(init.windows(4).any(|w| w == b"moov"));
        assert!(init.windows(4).any(|w| w == b"avcC"));
        let pkt = last.unwrap();
        let frag = build_fragment(1, 0, 1000, &pkt.avcc, pkt.keyframe);
        assert_eq!(&frag[4..8], b"moof");
        assert!(frag.windows(4).any(|w| w == b"mdat"));
        assert!(frag.windows(4).any(|w| w == b"tfdt"));
        let moof_size = u32::from_be_bytes(frag[0..4].try_into().unwrap()) as usize;
        let trun_pos = frag.windows(4).position(|w| w == b"trun").expect("trun box");
        let data_offset = u32::from_be_bytes(frag[trun_pos + 12..trun_pos + 16].try_into().unwrap()) as usize;
        assert_eq!(data_offset, moof_size + 8, "trun data_offset must point at mdat payload");
        assert_eq!(&frag[data_offset - 4..data_offset], b"mdat");
        let mut cursor = data_offset;
        while cursor + 4 <= data_offset + pkt.avcc.len() {
            let nal_len = u32::from_be_bytes(frag[cursor..cursor + 4].try_into().unwrap()) as usize;
            assert!(nal_len > 0, "empty NAL unit");
            cursor += 4 + nal_len;
        }
        assert_eq!(cursor - data_offset, pkt.avcc.len(), "mdat sample must mirror AVCC payload");
    }

    #[test]
    fn high_profile_cabac_and_live_bitrate_updates() {
        let (w, h) = (320u32, 180u32);
        let wu = w as usize;
        let hu = h as usize;
        fn fill_frame(frame: &mut [u8], wu: usize, hu: usize, i: u32) {
            for y in 0..hu {
                for x in 0..wu {
                    let block = (((x / 8) as u32 + i) ^ ((y / 8) as u32)) & 1;
                    frame[y * wu + x] = ((x * 3 + y * 5) as u32 + i * 7) as u8
                        ^ ((block * 90) as u8)
                        ^ ((x.wrapping_mul(31) ^ y.wrapping_mul(17) ^ i as usize) & 0x0f) as u8;
                }
            }
            for (ci, b) in frame[(wu * hu)..].iter_mut().enumerate() {
                let x = ci / 2;
                *b = (100 + ((x + i as usize * 3) % 56)) as u8;
            }
        }
        fn encode_phase(enc: &mut H264Encoder, frame: &mut [u8], wu: usize, hu: usize, start: u32, count: u32) -> (usize, usize) {
            let mut sum = 0usize;
            let mut n = 0usize;
            for i in start..start + count {
                fill_frame(frame, wu, hu, i);
                let bytes: usize = enc.encode(frame).expect("encode").iter().map(|p| p.avcc.len()).sum();
                if i >= start + count / 2 {
                    sum += bytes;
                    n += 1;
                }
            }
            (sum / n.max(1), n)
        }

        let mut enc = H264Encoder::new(w, h, 60, 800_000).expect("encoder init");
        let mut frame = vec![0u8; (wu * hu * 3 / 2)];
        fill_frame(&mut frame, wu, hu, 0);
        let first: Vec<_> = enc.encode(&frame).expect("first encode");
        assert!(!first.is_empty() && first[0].keyframe, "first frame must be an immediate IDR (low-latency mode)");
        let codec = enc.codec_string().unwrap_or_default();
        let (low, _) = encode_phase(&mut enc, &mut frame, wu, hu, 1, 60);
        assert!(enc.set_bitrate(6_000_000), "MFT must accept live MeanBitRate update");
        let (late, _) = encode_phase(&mut enc, &mut frame, wu, hu, 61, 60);
        eprintln!("codec={codec} 800k_avg={low}B/frame 6M_live_avg={late}B/frame");
        // High profile (0x64) + CABAC enabled by default in H264Encoder::new.
        assert!(codec.starts_with("avc1.64"), "expected High profile, got {codec:#x?} {codec}");
        assert!(late > low * 2, "live bitrate update had no effect: low={low} late={late}");
        assert_eq!(enc.bitrate(), 6_000_000);
    }

    #[test]
    fn bitrate_scaling() {
        assert!(bitrate_for(1920, 1080, 60, 85) > 8_000_000);
        assert!(bitrate_for(1920, 1080, 60, 85) < 20_000_000);
        assert!(bitrate_for(1280, 720, 60, 72) < bitrate_for(1920, 1080, 60, 85));
    }

    #[test]
    fn nv12_conversion_known_colors() {
        let w = 4usize;
        let h = 2usize;
        let mut rgba = Vec::new();
        for _ in 0..w * h {
            rgba.extend_from_slice(&[255, 0, 0, 255]); // pure red
        }
        let mut nv12 = vec![0u8; w * h * 3 / 2];
        convert_to_nv12(None, &rgba, 4, w, h, &mut nv12);
        // BT.709 red: Y ~= 63, U ~= 102, V ~= 240
        assert!((nv12[0] as i32 - 63).abs() <= 3, "Y={}", nv12[0]);
        let u = nv12[w * h] as i32;
        let v = nv12[w * h + 1] as i32;
        assert!((u - 102).abs() <= 6, "U={u}");
        assert!((v - 240).abs() <= 6, "V={v}");
    }

    #[test]
    fn sps_vui_and_init_segment_signal_bt709_limited() {
        let (w, h) = (320u32, 180u32);
        let mut enc = H264Encoder::new(w, h, 60, 800_000).expect("encoder init");
        let mut frame = vec![0u8; (w * h * 3 / 2) as usize];
        for (i, b) in frame.iter_mut().enumerate() {
            *b = (i * 37 % 251) as u8;
        }
        let _ = enc.encode(&frame).expect("encode");
        let sps = enc.sps.first().expect("sps");
        // Encoder SPS is normalised at ingestion and the rewrite is idempotent.
        let fixed = ensure_bt709_vui_sps(sps).expect("rewrite SPS VUI");
        assert_eq!(fixed, *sps, "already-normalised SPS must stay unchanged");
        assert_eq!(&fixed[..4], &sps[..4], "profile/constraints/level must be preserved");
        // Raw Media Foundation SPS (VUI present, video_signal_type_present_flag=0)
        // captured from the inbox H.264 encoder must gain an explicit BT.709 block.
        let raw_mf_sps = [
            0x67, 0x64, 0x00, 0x2a, 0xac, 0x2b, 0x40, 0x3c, 0x01, 0x13, 0xf2, 0xe0, 0x22, 0x00,
            0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0xf0, 0x1b, 0x41, 0x10, 0x8d, 0x40,
        ];
        let rewritten = ensure_bt709_vui_sps(&raw_mf_sps).expect("rewrite raw MF SPS");
        assert_ne!(rewritten.as_slice(), &raw_mf_sps, "raw SPS must gain BT.709 VUI");
        assert!(rewritten.len() > raw_mf_sps.len(), "VUI payload should expand");
        assert_eq!(&rewritten[..4], &raw_mf_sps[..4], "profile/constraints/level must be preserved");
        assert_eq!(ensure_bt709_vui_sps(&rewritten).expect("idempotent"), rewritten);
        let init = enc.init_segment().expect("init segment");
        assert!(init.windows(4).any(|w| w == b"colr"), "missing colr box");
        let colr = init.windows(4).position(|w| w == b"nclx").expect("nclx colour type");
        assert_eq!(&init[colr + 4..colr + 10], &[0, 1, 0, 1, 0, 1]);
        assert_eq!(init[colr + 10], 0, "full_range_flag must be 0 (limited)");
        // avcC carries the rewritten SPS, so decoders that only inspect avcC see the VUI.
        assert!(init.windows(fixed.len()).any(|w| w == fixed.as_slice()));
    }
}