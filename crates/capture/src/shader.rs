use crate::d3d::D3dContext;
use anyhow::{anyhow, Context, Result};
use windows::core::s;
use windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11ComputeShader, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11UnorderedAccessView, ID3D11UnorderedAccessView1, D3D11_BIND_CONSTANT_BUFFER,
    D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE_DISCARD,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_TEX2D_SRV,
    D3D11_TEX2D_UAV1, D3D11_UAV_DIMENSION_TEXTURE2D, D3D11_UNORDERED_ACCESS_VIEW_DESC1,
    D3D11_USAGE_DYNAMIC,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM,
};

// BT.709 limited-range conversion (Y: 16..235, Cb/Cr: 16..240)
// Matches FFmpeg AVCOL_RANGE_MPEG + AVCOL_SPC_BT709 + AVCOL_PRI_BT709 + AVCOL_TRC_BT709.
const BGRA_TO_NV12_HLSL: &str = r#"
Texture2D<float4> SrcTex : register(t0);
RWTexture2D<unorm float> OutY : register(u0);
RWTexture2D<unorm float2> OutUV : register(u1);

cbuffer Params : register(b0) {
    uint2 SrcSize;
    uint2 DstSize;
};

float3 SampleBilinear(uint2 dstPos) {
    float2 uv = (float2(dstPos) + 0.5) / float2(DstSize);
    float2 srcCoord = uv * float2(SrcSize) - 0.5;
    int2 p0 = int2(floor(srcCoord));
    float2 f = frac(srcCoord);

    int2 maxP = int2(SrcSize) - 1;
    int2 c00 = clamp(p0, int2(0, 0), maxP);
    int2 c10 = clamp(p0 + int2(1, 0), int2(0, 0), maxP);
    int2 c01 = clamp(p0 + int2(0, 1), int2(0, 0), maxP);
    int2 c11 = clamp(p0 + int2(1, 1), int2(0, 0), maxP);

    // Note: BGRA texture viewed as B8G8R8A8_UNORM returns (R, G, B, A) in HLSL.
    float3 s00 = SrcTex.Load(int3(c00, 0)).rgb;
    float3 s10 = SrcTex.Load(int3(c10, 0)).rgb;
    float3 s01 = SrcTex.Load(int3(c01, 0)).rgb;
    float3 s11 = SrcTex.Load(int3(c11, 0)).rgb;

    return lerp(lerp(s00, s10, f.x), lerp(s01, s11, f.x), f.y);
}

float ComputeY(float3 rgb) {
    return saturate(0.18259 * rgb.r + 0.61423 * rgb.g + 0.06201 * rgb.b + 0.06275);
}

float2 ComputeUV(float3 rgb) {
    float cb = -0.10064 * rgb.r - 0.33857 * rgb.g + 0.43922 * rgb.b + 0.50196;
    float cr =  0.43922 * rgb.r - 0.39894 * rgb.g - 0.04027 * rgb.b + 0.50196;
    return saturate(float2(cb, cr));
}

[numthreads(8, 8, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    uint2 base = tid.xy * 2;
    if (base.x >= DstSize.x || base.y >= DstSize.y) {
        return;
    }

    float3 rgb00 = SampleBilinear(base + uint2(0, 0));
    float3 rgb10 = SampleBilinear(base + uint2(1, 0));
    float3 rgb01 = SampleBilinear(base + uint2(0, 1));
    float3 rgb11 = SampleBilinear(base + uint2(1, 1));

    OutY[base + uint2(0, 0)] = ComputeY(rgb00);
    OutY[base + uint2(1, 0)] = ComputeY(rgb10);
    OutY[base + uint2(0, 1)] = ComputeY(rgb01);
    OutY[base + uint2(1, 1)] = ComputeY(rgb11);

    float3 avg = (rgb00 + rgb10 + rgb01 + rgb11) * 0.25;
    OutUV[tid.xy] = ComputeUV(avg);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct ConvertParams {
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
}

/// GPU Compute Shader converter: `BGRA8_UNORM` -> `DXGI_FORMAT_NV12` (BT.709 limited range)
/// with built-in bilinear scaling (e.g., 4K monitor -> 2K stream).
pub struct BgraToNv12Converter {
    ctx: D3dContext,
    shader: ID3D11ComputeShader,
    params_buf: ID3D11Buffer,
    nv12_tex: ID3D11Texture2D,
    y_uav: ID3D11UnorderedAccessView1,
    uv_uav: ID3D11UnorderedAccessView1,
    pub dst_width: u32,
    pub dst_height: u32,
    // Hold a strong COM ref to the cached source texture to prevent pointer-reuse ABA bugs.
    cached_src_tex: Option<ID3D11Texture2D>,
    cached_src_srv: Option<ID3D11ShaderResourceView>,
}

impl BgraToNv12Converter {
    pub fn new(ctx: D3dContext, dst_width: u32, dst_height: u32) -> Result<Self> {
        let dst_width = dst_width & !1;
        let dst_height = dst_height & !1;

        let blob = compile_cs(BGRA_TO_NV12_HLSL, "main")?;
        let bytecode = unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
        };
        let mut shader: Option<ID3D11ComputeShader> = None;
        unsafe {
            ctx.device
                .CreateComputeShader(bytecode, None, Some(&mut shader))
                .context("CreateComputeShader (BGRA->NV12) failed")?;
        }
        let shader = shader.ok_or_else(|| anyhow!("CreateComputeShader returned null"))?;

        let buf_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<ConvertParams>() as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut params_buf: Option<ID3D11Buffer> = None;
        unsafe {
            ctx.device
                .CreateBuffer(&buf_desc, None, Some(&mut params_buf))
                .context("CreateBuffer (ConvertParams) failed")?;
        }
        let params_buf = params_buf.ok_or_else(|| anyhow!("CreateBuffer returned null"))?;

        let nv12_tex = ctx
            .create_nv12_texture(dst_width, dst_height, true)
            .context("Failed to create intermediate NV12 UAV texture (driver may lack NV12 typed UAV)")?;

        let y_uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC1 {
            Format: DXGI_FORMAT_R8_UNORM,
            ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
            Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_UNORDERED_ACCESS_VIEW_DESC1_0 {
                Texture2D: D3D11_TEX2D_UAV1 {
                    MipSlice: 0,
                    PlaneSlice: 0,
                },
            },
        };
        let mut y_uav: Option<ID3D11UnorderedAccessView1> = None;
        unsafe {
            ctx.device3
                .CreateUnorderedAccessView1(&nv12_tex, Some(&y_uav_desc), Some(&mut y_uav))
                .context("CreateUnorderedAccessView1 (Y plane) failed")?;
        }
        let y_uav = y_uav.ok_or_else(|| anyhow!("Y UAV is null"))?;

        let uv_uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC1 {
            Format: DXGI_FORMAT_R8G8_UNORM,
            ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
            Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_UNORDERED_ACCESS_VIEW_DESC1_0 {
                Texture2D: D3D11_TEX2D_UAV1 {
                    MipSlice: 0,
                    PlaneSlice: 1,
                },
            },
        };
        let mut uv_uav: Option<ID3D11UnorderedAccessView1> = None;
        unsafe {
            ctx.device3
                .CreateUnorderedAccessView1(&nv12_tex, Some(&uv_uav_desc), Some(&mut uv_uav))
                .context("CreateUnorderedAccessView1 (UV plane) failed")?;
        }
        let uv_uav = uv_uav.ok_or_else(|| anyhow!("UV UAV is null"))?;

        Ok(Self {
            ctx,
            shader,
            params_buf,
            nv12_tex,
            y_uav,
            uv_uav,
            dst_width,
            dst_height,
            cached_src_tex: None,
            cached_src_srv: None,
        })
    }

    /// Output NV12 texture owned by the converter. Copy from it into FFmpeg's hwframe pool.
    pub fn output_texture(&self) -> &ID3D11Texture2D {
        &self.nv12_tex
    }

    /// Convert a BGRA8 texture on the GPU into the internal NV12 texture.
    pub fn convert(&mut self, src: &ID3D11Texture2D, src_width: u32, src_height: u32) -> Result<&ID3D11Texture2D> {
        let needs_rebuild = match self.cached_src_tex.as_ref() {
            Some(prev) => prev != src || self.cached_src_srv.is_none(),
            None => true,
        };
        if needs_rebuild {
            // Explicitly use B8G8R8A8_UNORM (never _SRGB) to avoid double gamma/washed-out image.
            let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let mut srv: Option<ID3D11ShaderResourceView> = None;
            unsafe {
                self.ctx
                    .device
                    .CreateShaderResourceView(src, Some(&srv_desc), Some(&mut srv))
                    .context("CreateShaderResourceView (BGRA src) failed")?;
            }
            self.cached_src_srv = srv;
            self.cached_src_tex = Some(src.clone());
        }

        let params = ConvertParams {
            src_w: src_width,
            src_h: src_height,
            dst_w: self.dst_width,
            dst_h: self.dst_height,
        };
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .context
                .Map(&self.params_buf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .context("Map ConvertParams failed")?;
            *(mapped.pData as *mut ConvertParams) = params;
            self.ctx.context.Unmap(&self.params_buf, 0);

            let y_base: ID3D11UnorderedAccessView = windows::core::Interface::cast(&self.y_uav)?;
            let uv_base: ID3D11UnorderedAccessView = windows::core::Interface::cast(&self.uv_uav)?;
            let uavs = [Some(y_base), Some(uv_base)];
            let srvs = [self.cached_src_srv.clone()];
            let cbs = [Some(self.params_buf.clone())];

            self.ctx.context.CSSetShader(&self.shader, None);
            self.ctx.context.CSSetConstantBuffers(0, Some(&cbs));
            self.ctx.context.CSSetShaderResources(0, Some(&srvs));
            self.ctx.context.CSSetUnorderedAccessViews(0, 2, Some(uavs.as_ptr()), None);

            let gx = (self.dst_width / 2).div_ceil(8);
            let gy = (self.dst_height / 2).div_ceil(8);
            self.ctx.context.Dispatch(gx, gy, 1);

            // Unbind to prevent resource hazards when FFmpeg copies from nv12_tex.
            let null_srvs: [Option<ID3D11ShaderResourceView>; 1] = [None];
            let null_uavs: [Option<ID3D11UnorderedAccessView>; 2] = [None, None];
            self.ctx.context.CSSetShaderResources(0, Some(&null_srvs));
            self.ctx.context.CSSetUnorderedAccessViews(0, 2, Some(null_uavs.as_ptr()), None);
        }

        Ok(&self.nv12_tex)
    }
}

pub(crate) fn compile_cs(source: &str, entry: &str) -> Result<ID3DBlob> {
    let entry_c = std::ffi::CString::new(entry)?;
    let mut code: Option<ID3DBlob> = None;
    let mut err: Option<ID3DBlob> = None;
    let hr = unsafe {
        D3DCompile(
            source.as_ptr() as *const std::ffi::c_void,
            source.len(),
            s!("prismcast_cs.hlsl"),
            None,
            None,
            windows::core::PCSTR(entry_c.as_ptr() as *const u8),
            s!("cs_5_0"),
            0,
            0,
            &mut code,
            Some(&mut err),
        )
    };
    if hr.is_err() {
        let msg = err
            .map(|b| unsafe {
                let slice = std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize());
                String::from_utf8_lossy(slice).into_owned()
            })
            .unwrap_or_else(|| format!("{hr:?}"));
        return Err(anyhow!("HLSL compute shader compile error: {msg}"));
    }
    code.ok_or_else(|| anyhow!("D3DCompile returned null blob"))
}
