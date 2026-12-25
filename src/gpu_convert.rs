//! GPU-side BGRA/RGBA -> NV12 (limited range BT.709) conversion and scaling.
//!
//! WGC delivers full-resolution desktop frames on the GPU. Doing the resize and
//! color conversion with a D3D11 pixel shader and only reading back the NV12
//! planes cuts the CPU readback from ~33 MB (4K RGBA) to ~3 MB (1080p NV12),
//! which is the single largest win on the capture side of the pipeline.

use windows::core::PCSTR;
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
    D3D11_VIEWPORT, ID3D11DepthStencilView, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};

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

        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            vs: vs.ok_or("CreateVertexShader 未返回对象")?,
            ps_y: ps_y.ok_or("CreatePixelShader(Y) 未返回对象")?,
            ps_uv: ps_uv.ok_or("CreatePixelShader(UV) 未返回对象")?,
            sampler: sampler.ok_or("CreateSamplerState 未返回对象")?,
            key: None,
            res: None,
        })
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
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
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
}