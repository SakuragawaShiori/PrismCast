use crate::d3d::D3dContext;
use crate::shader::compile_cs;
use anyhow::{anyhow, Context, Result};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11ComputeShader, ID3D11Texture2D, ID3D11UnorderedAccessView,
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE_DISCARD, D3D11_TEX2D_UAV,
    D3D11_UAV_DIMENSION_TEXTURE2D, D3D11_UNORDERED_ACCESS_VIEW_DESC, D3D11_USAGE_DYNAMIC,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

// High-motion animated gradient + scrolling grid + bouncing reticle for stress-testing
// encoder rate control, motion clarity, and frame pacing entirely on the GPU.
const PATTERN_HLSL: &str = r#"
RWTexture2D<unorm float4> OutBGRA : register(u0);

cbuffer PatternParams : register(b0) {
    uint2 Size;
    uint FrameIndex;
    float TimeSec;
};

[numthreads(8, 8, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    if (tid.x >= Size.x || tid.y >= Size.y) {
        return;
    }

    float2 uv = float2(tid.xy) / float2(Size);
    float2 px = float2(tid.xy);

    // Rich animated color sweep (exercises color gamut & banding)
    float3 col;
    col.r = 0.5 + 0.45 * sin(TimeSec * 0.9 + uv.x * 6.28318);
    col.g = 0.5 + 0.45 * sin(TimeSec * 1.1 + uv.y * 6.28318 + 2.094);
    col.b = 0.5 + 0.45 * cos(TimeSec * 0.7 + (uv.x + uv.y) * 4.5);

    // Scrolling fine grid (exposes compression artifacts & motion blur)
    float gx = fmod(px.x + TimeSec * 420.0, 64.0);
    float gy = fmod(px.y + TimeSec * 180.0, 64.0);
    if (gx < 2.0 || gy < 2.0) {
        col = lerp(col, float3(0.95, 0.97, 1.0), 0.55);
    }

    // High-contrast bouncing block (great for latency & tearing checks)
    float bx = abs(frac(TimeSec * 0.65) * 2.0 - 1.0) * (float(Size.x) - 220.0);
    float by = abs(frac(TimeSec * 0.43 + 0.25) * 2.0 - 1.0) * (float(Size.y) - 160.0);
    if (px.x >= bx && px.x < bx + 220.0 && px.y >= by && px.y < by + 160.0) {
        bool border = (px.x < bx + 6.0 || px.x > bx + 214.0 || px.y < by + 6.0 || px.y > by + 154.0);
        col = border ? float3(1.0, 0.25, 0.15) : float3(0.08, 0.92, 0.85);
    }

    // Frame parity bar at top edge for visual frame-drop detection
    if (tid.y < 18) {
        float barX = float((FrameIndex % 60) * Size.x) / 60.0;
        float barW = float(Size.x) / 60.0;
        col = (px.x >= barX && px.x < barX + barW) ? float3(1.0, 1.0, 1.0) : float3(0.06, 0.06, 0.08);
    }

    OutBGRA[tid.xy] = float4(saturate(col), 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct PatternParams {
    w: u32,
    h: u32,
    frame_index: u32,
    time_sec: f32,
}

/// Pure GPU dynamic pattern generator producing BGRA8 textures without CPU readback.
pub struct GpuPatternGenerator {
    ctx: D3dContext,
    shader: ID3D11ComputeShader,
    params_buf: ID3D11Buffer,
    tex: ID3D11Texture2D,
    uav: ID3D11UnorderedAccessView,
    pub width: u32,
    pub height: u32,
    frame_index: u32,
}

impl GpuPatternGenerator {
    pub fn new(ctx: D3dContext, width: u32, height: u32) -> Result<Self> {
        let blob = compile_cs(PATTERN_HLSL, "main")?;
        let bytecode = unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
        };
        let mut shader: Option<ID3D11ComputeShader> = None;
        unsafe {
            ctx.device
                .CreateComputeShader(bytecode, None, Some(&mut shader))
                .context("CreateComputeShader (Pattern) failed")?;
        }
        let shader = shader.ok_or_else(|| anyhow!("Pattern ComputeShader is null"))?;

        let buf_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<PatternParams>() as u32,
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
                .context("CreateBuffer (PatternParams) failed")?;
        }
        let params_buf = params_buf.ok_or_else(|| anyhow!("PatternParams buffer is null"))?;

        let tex = ctx.create_bgra_texture(width, height, true)?;
        let uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
            Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
            },
        };
        let mut uav: Option<ID3D11UnorderedAccessView> = None;
        unsafe {
            ctx.device
                .CreateUnorderedAccessView(&tex, Some(&uav_desc), Some(&mut uav))
                .context("CreateUnorderedAccessView (Pattern) failed")?;
        }
        let uav = uav.ok_or_else(|| anyhow!("Pattern UAV is null"))?;

        Ok(Self {
            ctx,
            shader,
            params_buf,
            tex,
            uav,
            width,
            height,
            frame_index: 0,
        })
    }

    pub fn render_next(&mut self, time_sec: f32) -> Result<&ID3D11Texture2D> {
        let params = PatternParams {
            w: self.width,
            h: self.height,
            frame_index: self.frame_index,
            time_sec,
        };
        self.frame_index = self.frame_index.wrapping_add(1);

        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .context
                .Map(&self.params_buf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .context("Map PatternParams failed")?;
            *(mapped.pData as *mut PatternParams) = params;
            self.ctx.context.Unmap(&self.params_buf, 0);

            let cbs = [Some(self.params_buf.clone())];
            let uavs = [Some(self.uav.clone())];
            self.ctx.context.CSSetShader(&self.shader, None);
            self.ctx.context.CSSetConstantBuffers(0, Some(&cbs));
            self.ctx
                .context
                .CSSetUnorderedAccessViews(0, 1, Some(uavs.as_ptr()), None);
            self.ctx
                .context
                .Dispatch(self.width.div_ceil(8), self.height.div_ceil(8), 1);

            let null_uavs: [Option<ID3D11UnorderedAccessView>; 1] = [None];
            self.ctx
                .context
                .CSSetUnorderedAccessViews(0, 1, Some(null_uavs.as_ptr()), None);
        }

        Ok(&self.tex)
    }
}
