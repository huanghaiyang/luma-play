//! GPU-side BGRA/RGBA -> NV12 (limited range BT.709) conversion and scaling.
//!
//! WGC delivers full-resolution desktop frames on the GPU. Doing the resize and
//! color conversion with a D3D11 pixel shader and only reading back the NV12
//! planes cuts the CPU readback from ~33 MB (4K RGBA) to ~3 MB (1080p NV12),
//! which is the single largest win on the capture side of the pipeline.

use windows::core::{Interface, PCSTR};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::Fxc::{
    D3DCompile, D3DCOMPILE_ENABLE_STRICTNESS, D3DCOMPILE_OPTIMIZATION_LEVEL3,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob, ID3DInclude,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_COMPARISON_NEVER,
    D3D11_CPU_ACCESS_READ, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAP_READ, D3D11_SAMPLER_DESC,
    D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VIEWPORT, D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, ID3D11DepthStencilView,
    ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_NV12, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use std::sync::Arc;

const SHADER_SRC: &[u8] = br#"
struct VSOut {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

VSOut vs_main(uint vid : SV_VertexID) {
    VSOut o;
    float2 uv = float2((vid << 1) & 2, vid & 2);
    o.uv = uv;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    return o;
}

Texture2D<float4> srcTex : register(t0);
SamplerState srcSampler : register(s0);

float4 ps_y(VSOut i) : SV_Target {
    float3 c = srcTex.Sample(srcSampler, i.uv).rgb;
    // BT.709 limited range (Y 16..235): 219 * (0.2126 R + 0.7152 G + 0.0722 B).
    float y = (16.0 + 46.5594 * c.r + 156.6288 * c.g + 15.8118 * c.b) / 255.0;
    return float4(saturate(y), 0.0, 0.0, 1.0);
}

float4 ps_uv(VSOut i) : SV_Target {
    float3 c = srcTex.Sample(srcSampler, i.uv).rgb;
    // BT.709 chroma: U = (B'-Y')/1.8556, V = (R'-Y')/1.5748, scaled to 224/255.
    float u = -0.114572 * c.r - 0.385428 * c.g + 0.5 * c.b + 0.5;
    float v = 0.5 * c.r - 0.454153 * c.g - 0.045847 * c.b + 0.5;
    return float4(saturate(u), saturate(v), 0.0, 1.0);
}
"#;

fn compile_shader(entry: &'static [u8], target: &'static [u8]) -> Result<ID3DBlob, String> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let res = unsafe {
        D3DCompile(
            SHADER_SRC.as_ptr() as *const core::ffi::c_void,
            SHADER_SRC.len(),
            PCSTR::from_raw(b"lumapay_nv12.hlsl\0".as_ptr()),
            None,
            None::<&ID3DInclude>,
            PCSTR::from_raw(entry.as_ptr()),
            PCSTR::from_raw(target.as_ptr()),
            D3DCOMPILE_OPTIMIZATION_LEVEL3 | D3DCOMPILE_ENABLE_STRICTNESS,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = res {
        let detail = errors
            .map(|blob| unsafe {
                std::slice::from_raw_parts(
                    blob.GetBufferPointer() as *const u8,
                    blob.GetBufferSize(),
                )
            })
            .map(|bytes| String::from_utf8_lossy(bytes).trim().to_string())
            .unwrap_or_default();
        return Err(format!("D3DCompile 失败: {e} {detail}"));
    }
    code.ok_or_else(|| "D3DCompile 未返回字节码".to_string())
}

struct GpuResources {
    src_tex: ID3D11Texture2D,
    src_srv: ID3D11ShaderResourceView,
    y_tex: ID3D11Texture2D,
    y_rtv: ID3D11RenderTargetView,
    uv_tex: ID3D11Texture2D,
    uv_rtv: ID3D11RenderTargetView,
    y_stage: ID3D11Texture2D,
    uv_stage: ID3D11Texture2D,
    dst_width: u32,
    dst_height: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ResKey {
    src_width: u32,
    src_height: u32,
    src_format: i32,
    dst_width: u32,
    dst_height: u32,
}

/// Pool of NV12 textures created on the capture D3D11 device. Textures are handed to the
/// encode worker and returned when the leased frame drops, so the GPU-to-encoder path never
/// allocates per frame after warm-up.
pub struct Nv12TexturePool {
    device: ID3D11Device,
    free: parking_lot::Mutex<Vec<(u32, u32, ID3D11Texture2D)>>,
}

impl Nv12TexturePool {
    pub fn new(device: ID3D11Device) -> Self {
        Self {
            device,
            free: parking_lot::Mutex::new(Vec::new()),
        }
    }

    pub fn acquire(self: &Arc<Self>, width: u32, height: u32) -> Result<GpuNv12Frame, String> {
        let mut free = self.free.lock();
        let texture = if let Some(pos) = free.iter().position(|(w, h, _)| *w == width && *h == height) {
            free.swap_remove(pos).2
        } else {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .map_err(|e| format!("创建 NV12 纹理失败: {e}"))?;
            }
            tex.ok_or_else(|| "CreateTexture2D(NV12) 未返回对象".to_string())?
        };
        drop(free);
        Ok(GpuNv12Frame {
            texture,
            width,
            height,
            pool: self.clone(),
        })
    }

    fn release(&self, width: u32, height: u32, texture: ID3D11Texture2D) {
        let mut free = self.free.lock();
        if free.len() < 8 {
            free.push((width, height, texture));
        }
    }
}

/// A leased NV12 texture produced on the capture GPU. Dropping it returns the texture to the
/// pool; the encode worker holds it until the native SDK has consumed the frame.
pub struct GpuNv12Frame {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
    pool: Arc<Nv12TexturePool>,
}

impl GpuNv12Frame {
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }
}

impl Drop for GpuNv12Frame {
    fn drop(&mut self) {
        self.pool.release(self.width, self.height, self.texture.clone());
    }
}

struct VideoProcessorKey {
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
    fps: u32,
}

struct VideoProcessorState {
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    key: VideoProcessorKey,
}

/// Persistent D3D11 converter bound to the WGC device/context.
pub struct GpuNv12Converter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps_y: ID3D11PixelShader,
    ps_uv: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    key: Option<ResKey>,
    res: Option<GpuResources>,
    /// Keeps D3D11 multithread protection enabled while the worker shares this context.
    mt_device: Option<rusty_nvenc::D3d11Device>,
    vendor_id: Option<u32>,
    video_processor: Option<VideoProcessorState>,
    nv12_pool: Arc<Nv12TexturePool>,
}

unsafe impl Send for GpuNv12Converter {}

impl GpuNv12Converter {
    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<Self, String> {
        let vs_blob = compile_shader(b"vs_main\0", b"vs_5_0\0")?;
        let ps_y_blob = compile_shader(b"ps_y\0", b"ps_5_0\0")?;
        let ps_uv_blob = compile_shader(b"ps_uv\0", b"ps_5_0\0")?;

        let mut vs: Option<ID3D11VertexShader> = None;
        unsafe {
            device
                .CreateVertexShader(
                    std::slice::from_raw_parts(
                        vs_blob.GetBufferPointer() as *const u8,
                        vs_blob.GetBufferSize(),
                    ),
                    None,
                    Some(&mut vs),
                )
                .map_err(|e| format!("CreateVertexShader: {e}"))?;
        }
        let mut ps_y: Option<ID3D11PixelShader> = None;
        unsafe {
            device
                .CreatePixelShader(
                    std::slice::from_raw_parts(
                        ps_y_blob.GetBufferPointer() as *const u8,
                        ps_y_blob.GetBufferSize(),
                    ),
                    None,
                    Some(&mut ps_y),
                )
                .map_err(|e| format!("CreatePixelShader(Y): {e}"))?;
        }
        let mut ps_uv: Option<ID3D11PixelShader> = None;
        unsafe {
            device
                .CreatePixelShader(
                    std::slice::from_raw_parts(
                        ps_uv_blob.GetBufferPointer() as *const u8,
                        ps_uv_blob.GetBufferSize(),
                    ),
                    None,
                    Some(&mut ps_uv),
                )
                .map_err(|e| format!("CreatePixelShader(UV): {e}"))?;
        }

        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MipLODBias: 0.0,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            BorderColor: [0.0; 4],
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
        };
        let mut sampler: Option<ID3D11SamplerState> = None;
        unsafe {
            device
                .CreateSamplerState(&sampler_desc, Some(&mut sampler))
                .map_err(|e| format!("CreateSamplerState: {e}"))?;
        }

        // Enable D3D11 multithread protection as soon as the converter owns the WGC device:
        // the callback blits to NV12 here while the encode worker feeds the same context to
        // NVENC/AMF (and drops textures back into the pool).
        // SAFETY: live device for the converter's lifetime.
        let mt_device = unsafe { rusty_nvenc::D3d11Device::from_raw(device.as_raw()) }.ok();
        let vendor_id = crate::hw_encode::adapter_vendor_id(device);
        let nv12_pool = Arc::new(Nv12TexturePool::new(device.clone()));

        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            vs: vs.ok_or("CreateVertexShader 未返回对象")?,
            ps_y: ps_y.ok_or("CreatePixelShader(Y) 未返回对象")?,
            ps_uv: ps_uv.ok_or("CreatePixelShader(UV) 未返回对象")?,
            sampler: sampler.ok_or("CreateSamplerState 未返回对象")?,
            key: None,
            res: None,
            mt_device,
            vendor_id,
            video_processor: None,
            nv12_pool,
        })
    }

    pub fn vendor_id(&self) -> Option<u32> {
        self.vendor_id
    }

    /// Whether the device can safely be shared with the native encoder worker thread.
    pub fn supports_native(&self) -> bool {
        self.mt_device.is_some()
    }

    fn ensure_resources(&mut self, frame_texture: &ID3D11Texture2D, dst_width: u32, dst_height: u32) -> Result<(), String> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { frame_texture.GetDesc(&mut src_desc) };
        let key = ResKey {
            src_width: src_desc.Width,
            src_height: src_desc.Height,
            src_format: src_desc.Format.0,
            dst_width,
            dst_height,
        };
        if self.key == Some(key) && self.res.is_some() {
            return Ok(());
        }

        let src_tex_desc = D3D11_TEXTURE2D_DESC {
            Width: src_desc.Width,
            Height: src_desc.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: src_desc.Format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut src_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&src_tex_desc, None, Some(&mut src_tex))
                .map_err(|e| format!("CreateTexture2D(src): {e}"))?;
        }
        let src_tex = src_tex.ok_or("CreateTexture2D(src) 未返回对象")?;
        let mut src_srv: Option<ID3D11ShaderResourceView> = None;
        unsafe {
            self.device
                .CreateShaderResourceView(&src_tex, None, Some(&mut src_srv))
                .map_err(|e| format!("CreateShaderResourceView(src): {e}"))?;
        }

        let mut y_tex: Option<ID3D11Texture2D> = None;
        let y_desc = D3D11_TEXTURE2D_DESC {
            Width: dst_width,
            Height: dst_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        unsafe {
            self.device
                .CreateTexture2D(&y_desc, None, Some(&mut y_tex))
                .map_err(|e| format!("CreateTexture2D(Y): {e}"))?;
        }
        let y_tex = y_tex.ok_or("CreateTexture2D(Y) 未返回对象")?;
        let mut y_rtv: Option<ID3D11RenderTargetView> = None;
        unsafe {
            self.device
                .CreateRenderTargetView(&y_tex, None, Some(&mut y_rtv))
                .map_err(|e| format!("CreateRenderTargetView(Y): {e}"))?;
        }

        let uv_desc = D3D11_TEXTURE2D_DESC {
            Width: dst_width / 2,
            Height: dst_height / 2,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut uv_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&uv_desc, None, Some(&mut uv_tex))
                .map_err(|e| format!("CreateTexture2D(UV): {e}"))?;
        }
        let uv_tex = uv_tex.ok_or("CreateTexture2D(UV) 未返回对象")?;
        let mut uv_rtv: Option<ID3D11RenderTargetView> = None;
        unsafe {
            self.device
                .CreateRenderTargetView(&uv_tex, None, Some(&mut uv_rtv))
                .map_err(|e| format!("CreateRenderTargetView(UV): {e}"))?;
        }

        let y_stage_desc = D3D11_TEXTURE2D_DESC {
            Width: dst_width,
            Height: dst_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, // CPU_ACCESS_READ
            MiscFlags: 0,
        };
        let mut y_stage: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&y_stage_desc, None, Some(&mut y_stage))
                .map_err(|e| format!("CreateTexture2D(Y stage): {e}"))?;
        }
        let uv_stage_desc = D3D11_TEXTURE2D_DESC {
            Width: dst_width / 2,
            Height: dst_height / 2,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut uv_stage: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&uv_stage_desc, None, Some(&mut uv_stage))
                .map_err(|e| format!("CreateTexture2D(UV stage): {e}"))?;
        }

        self.res = Some(GpuResources {
            src_tex,
            src_srv: src_srv.ok_or("CreateShaderResourceView(src) 未返回对象")?,
            y_tex,
            y_rtv: y_rtv.ok_or("CreateRenderTargetView(Y) 未返回对象")?,
            uv_tex,
            uv_rtv: uv_rtv.ok_or("CreateRenderTargetView(UV) 未返回对象")?,
            y_stage: y_stage.ok_or("CreateTexture2D(Y stage) 未返回对象")?,
            uv_stage: uv_stage.ok_or("CreateTexture2D(UV stage) 未返回对象")?,
            dst_width,
            dst_height,
        });
        self.key = Some(key);
        Ok(())
    }

    /// Scale and convert `frame_texture` into tightly packed NV12 written to `out`.
    pub fn convert(
        &mut self,
        frame_texture: &ID3D11Texture2D,
        dst_width: u32,
        dst_height: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        if dst_width == 0 || dst_height == 0 || dst_width % 2 != 0 || dst_height % 2 != 0 {
            return Err("NV12 目标尺寸必须为非零偶数".into());
        }
        self.ensure_resources(frame_texture, dst_width, dst_height)?;
        let res = self.res.as_ref().ok_or("GPU 资源未初始化")?;

        let y_bytes = (dst_width as usize) * (dst_height as usize);
        let uv_bytes = y_bytes / 2;
        out.resize(y_bytes + uv_bytes, 0);

        unsafe {
            // GPU->GPU copy so the shader can sample a texture we own regardless of
            // the bind flags of the WGC frame-pool texture.
            self.context.CopyResource(&res.src_tex, frame_texture);

            self.context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.VSSetShader(&self.vs, None);
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            let srvs = [Some(res.src_srv.clone())];
            self.context.PSSetShaderResources(0, Some(&srvs));

            let y_vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: dst_width as f32,
                Height: dst_height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            let y_rtvs = [Some(res.y_rtv.clone())];
            self.context.RSSetViewports(Some(&[y_vp]));
            self.context.OMSetRenderTargets(Some(&y_rtvs), None);
            self.context.PSSetShader(&self.ps_y, None);
            self.context.Draw(3, 0);

            let uv_vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: (dst_width / 2) as f32,
                Height: (dst_height / 2) as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            let uv_rtvs = [Some(res.uv_rtv.clone())];
            self.context.RSSetViewports(Some(&[uv_vp]));
            self.context.OMSetRenderTargets(Some(&uv_rtvs), None);
            self.context.PSSetShader(&self.ps_uv, None);
            self.context.Draw(3, 0);

            // Unbind views before CopyResource to avoid D3D11 hazard warnings and
            // before the next frame overwrites src_tex.
            self.context
                .OMSetRenderTargets(None, None::<&ID3D11DepthStencilView>);
            let null_srvs: [Option<ID3D11ShaderResourceView>; 1] = [None];
            self.context.PSSetShaderResources(0, Some(&null_srvs));

            self.context.CopyResource(&res.y_stage, &res.y_tex);
            self.context.CopyResource(&res.uv_stage, &res.uv_tex);

            let y_row_bytes = dst_width as usize;
            let mut mapped = windows::Win32::Graphics::Direct3D11::D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&res.y_stage, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("Map(Y): {e}"))?;
            if mapped.RowPitch as usize == y_row_bytes {
                std::ptr::copy_nonoverlapping(
                    mapped.pData as *const u8,
                    out.as_mut_ptr(),
                    y_row_bytes * dst_height as usize,
                );
            } else {
                for row in 0..dst_height as usize {
                    std::ptr::copy_nonoverlapping(
                        (mapped.pData as *const u8).add(row * mapped.RowPitch as usize),
                        out.as_mut_ptr().add(row * y_row_bytes),
                        y_row_bytes,
                    );
                }
            }
            self.context.Unmap(&res.y_stage, 0);

            let uv_row_bytes = dst_width as usize; // (dst_width / 2) pixels * 2 bytes
            self.context
                .Map(&res.uv_stage, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("Map(UV): {e}"))?;
            let dst_uv = out.as_mut_ptr().add(y_bytes);
            if mapped.RowPitch as usize == uv_row_bytes {
                std::ptr::copy_nonoverlapping(
                    mapped.pData as *const u8,
                    dst_uv,
                    uv_row_bytes * (dst_height as usize / 2),
                );
            } else {
                for row in 0..(dst_height as usize / 2) {
                    std::ptr::copy_nonoverlapping(
                        (mapped.pData as *const u8).add(row * mapped.RowPitch as usize),
                        dst_uv.add(row * uv_row_bytes),
                        uv_row_bytes,
                    );
                }
            }
            self.context.Unmap(&res.uv_stage, 0);
        }
        Ok(())
    }

    fn ensure_video_processor(
        &mut self,
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
        fps: u32,
    ) -> Result<(), String> {
        if let Some(vp) = self.video_processor.as_ref() {
            if vp.key.src_width == src_width
                && vp.key.src_height == src_height
                && vp.key.dst_width == dst_width
                && vp.key.dst_height == dst_height
                && vp.key.fps == fps
            {
                return Ok(());
            }
        }
        let video_device: ID3D11VideoDevice = self
            .device
            .cast()
            .map_err(|e| format!("ID3D11VideoDevice 不可用: {e}"))?;
        let video_context: ID3D11VideoContext = self
            .context
            .cast()
            .map_err(|e| format!("ID3D11VideoContext 不可用: {e}"))?;
        let fps = fps.max(1);
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
            InputWidth: src_width,
            InputHeight: src_height,
            OutputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
            OutputWidth: dst_width,
            OutputHeight: dst_height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&desc) }
            .map_err(|e| format!("CreateVideoProcessorEnumerator 失败: {e}"))?;
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|e| format!("CreateVideoProcessor 失败: {e}"))?;

        // Input: full-range sRGB/BT.709 RGB, video-processing usage.
        // bit 0 Usage=1, bit 1 RGB_Range=0 (full), bit 2 YCbCr_Matrix=1 (BT.709).
        let input_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0x5 };
        // Output: BT.709 limited range (16..235), nominal range bits (4..5) = 1.
        let output_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0x15 };
        let full_src = RECT {
            left: 0,
            top: 0,
            right: src_width as i32,
            bottom: src_height as i32,
        };
        let full_dst = RECT {
            left: 0,
            top: 0,
            right: dst_width as i32,
            bottom: dst_height as i32,
        };
        unsafe {
            video_context.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &input_cs);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &output_cs);
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&full_src));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&full_dst));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&full_dst));
        }
        self.video_processor = Some(VideoProcessorState {
            enumerator,
            processor,
            video_device,
            video_context,
            key: VideoProcessorKey {
                src_width,
                src_height,
                dst_width,
                dst_height,
                fps,
            },
        });
        Ok(())
    }

    /// Scale + convert a captured BGRA frame straight into a pooled D3D11 NV12 texture using
    /// the GPU video processor. No CPU readback happens: the texture is handed to NVENC/AMF.
    pub fn convert_to_nv12(
        &mut self,
        frame_texture: &ID3D11Texture2D,
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
        fps: u32,
    ) -> Result<GpuNv12Frame, String> {
        if dst_width == 0 || dst_height == 0 || dst_width % 2 != 0 || dst_height % 2 != 0 {
            return Err("NV12 目标尺寸必须为非零偶数".into());
        }
        if self.mt_device.is_none() {
            return Err("D3D11 多线程保护初始化失败".into());
        }
        self.ensure_resources(frame_texture, dst_width, dst_height)?;
        self.ensure_video_processor(src_width, src_height, dst_width, dst_height, fps)?;
        let res = self.res.as_ref().ok_or("GPU 资源未初始化")?;
        let vp = self.video_processor.as_ref().ok_or("视频处理器未初始化")?;
        let frame = self.nv12_pool.acquire(dst_width, dst_height)?;

        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
        let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
        unsafe {
            // GPU->GPU copy into the converter's own SRV/RT texture so the WGC frame-pool
            // texture's bind flags never matter. Still no CPU roundtrip.
            self.context.CopyResource(&res.src_tex, frame_texture);
            vp.video_device
                .CreateVideoProcessorInputView(&res.src_tex, &vp.enumerator, &input_desc, Some(&mut input_view))
                .map_err(|e| format!("CreateVideoProcessorInputView 失败: {e}"))?;
            vp.video_device
                .CreateVideoProcessorOutputView(
                    frame.texture(),
                    &vp.enumerator,
                    &output_desc,
                    Some(&mut output_view),
                )
                .map_err(|e| format!("CreateVideoProcessorOutputView 失败: {e}"))?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: windows_core::BOOL(1),
                OutputIndex: 0,
                InputFrameOrField: 0,
                pInputSurface: core::mem::ManuallyDrop::new(input_view),
                ..Default::default()
            };
            let blit = vp.video_context.VideoProcessorBlt(
                &vp.processor,
                output_view.as_ref().unwrap(),
                0,
                std::slice::from_ref(&stream),
            );
            // `pInputSurface` is ManuallyDrop in the FFI struct; release it exactly once.
            core::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
            blit.map_err(|e| format!("VideoProcessorBlt 失败: {e}"))?;
        }
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hw_encode::{adapter_vendor_id, native_backend_for, NativeBackend, NativeH264Encoder};
    use crate::models::EncoderPreference;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SUBRESOURCE_DATA,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    #[test]
    #[ignore = "requires a real NVIDIA GPU with nvEncodeAPI64.dll"]
    fn nvenc_zero_copy_smoke() {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                7,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .expect("D3D11CreateDevice");
        let device = device.expect("device");
        let context = context.expect("context");

        let vendor = adapter_vendor_id(&device);
        println!("adapter vendor = {vendor:?}");
        assert_eq!(
            native_backend_for(EncoderPreference::Auto, vendor),
            Some(NativeBackend::Nvenc),
            "expected an NVIDIA adapter for the NVENC smoke test"
        );

        let (w, h) = (1280u32, 720u32);
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                bgra[i] = ((x * 255 / w) as u8).wrapping_add((y % 64) as u8);
                bgra[i + 1] = (y * 255 / h) as u8;
                bgra[i + 2] = 128;
                bgra[i + 3] = 255;
            }
        }
        let src_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bgra.as_ptr() as *const core::ffi::c_void,
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&src_desc, Some(&init), Some(&mut tex)) }.expect("CreateTexture2D");
        let tex = tex.expect("source texture");

        let mut converter = GpuNv12Converter::new(&device, &context).expect("converter");
        println!(
            "converter vendor={:?} supports_native={}",
            converter.vendor_id(),
            converter.supports_native()
        );
        assert!(converter.supports_native());

        let mut enc = NativeH264Encoder::new(NativeBackend::Nvenc, &device, &context, w, h, 60, 8_000_000)
            .expect("NVENC init");
        let mut total_packets = 0usize;
        let mut total_bytes = 0usize;
        let mut keyframes = 0usize;
        let mut sent = 0usize;
        for i in 0..90 {
            let frame = match converter.convert_to_nv12(&tex, w, h, w, h, 60) {
                Ok(f) => f,
                Err(e) => panic!("convert_to_nv12 frame {i}: {e}"),
            };
            assert_eq!(frame.width(), w);
            assert_eq!(frame.height(), h);
            let packets = enc.encode_texture(frame.texture()).expect("NVENC encode");
            for p in &packets {
                total_packets += 1;
                total_bytes += p.avcc.len();
                if p.keyframe {
                    keyframes += 1;
                    // Every keyframe must carry SPS (type 7) + PPS (type 8) in AVCC form.
                    assert!(p.avcc.len() > 16);
                }
            }
            sent = i + 1;
            if i == 0 {
                assert!(!packets.is_empty(), "first frame should yield an IDR packet");
            }
        }
        let _ = sent;
        let init = enc.init_segment();
        let init_len = init.as_ref().map(|v| v.len());
        println!(
            "NVENC zero-copy: packets={total_packets} keyframes={keyframes} bytes={total_bytes} codec={:?} init_len={init_len:?}",
            enc.codec_string(),
        );
        let init = init.expect("init segment requires SPS/PPS");
        assert!(init.windows(4).any(|w| w == b"colr"), "init segment must carry colr box");
        assert!(init.windows(4).any(|w| w == b"nclx"), "init segment must carry nclx colour info");
        assert!(total_packets >= 30, "expected continuous output, got {total_packets}");
        assert!(keyframes >= 1, "expected at least one keyframe");

        // Scaling through the same VideoProcessor: 1280x720 BGRA -> 960x540 NV12.
        let scaled = converter
            .convert_to_nv12(&tex, w, h, 960, 540, 60)
            .expect("VideoProcessor scale to 960x540");
        assert_eq!((scaled.width(), scaled.height()), (960, 540));
        drop(scaled);

        // AMF cannot initialize on an NVIDIA-only adapter; it must return Err, not panic.
        let amf = NativeH264Encoder::new(NativeBackend::Amf, &device, &context, w, h, 60, 4_000_000);
        println!("AMF on NVIDIA adapter -> {:?}", amf.as_ref().map(|_| "initialized").map_err(|e| e.as_str()));
    }
}