use anyhow::{anyhow, Context, Result};
use prismcast_capture::D3dContext;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::core::{s, Interface};
use windows::Win32::Foundation::{CloseHandle, BOOL, HANDLE, HWND};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    ID3DBlob, D3D11_SRV_DIMENSION_TEXTURE2D, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader, D3D11_COMPARISON_NEVER, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    D3D11_SAMPLER_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_TEX2D_SRV,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_UNSPECIFIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGIFactory5, IDXGISwapChain1, IDXGISwapChain2,
    DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_PRESENT_ALLOW_TEARING, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::System::Threading::WaitForSingleObjectEx;
use winit::window::Window;

// Fullscreen triangle + BT.709 limited-range NV12 -> RGB shader.
const NV12_RENDER_HLSL: &str = r#"
struct VSOut {
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};

VSOut vs_main(uint id : SV_VertexID) {
    VSOut o;
    float2 pos = float2((id == 2) ? 3.0 : -1.0, (id == 1) ? 3.0 : -1.0);
    o.pos = float4(pos, 0.0, 1.0);
    o.uv  = float2((pos.x + 1.0) * 0.5, 1.0 - (pos.y + 1.0) * 0.5);
    return o;
}

Texture2D<float>  TexY  : register(t0);
Texture2D<float2> TexUV : register(t1);
SamplerState Samp : register(s0);

float4 ps_main(VSOut i) : SV_TARGET {
    float y = TexY.Sample(Samp, i.uv);
    float2 uv = TexUV.Sample(Samp, i.uv);

    float yp = 1.16438356 * (y - 0.06274510);
    float cb = uv.x - 0.50196078;
    float cr = uv.y - 0.50196078;

    float r = yp + 1.79274107 * cr;
    float g = yp - 0.21324861 * cb - 0.53290933 * cr;
    float b = yp + 2.11240179 * cb;
    return float4(saturate(float3(r, g, b)), 1.0);
}
"#;

/// Standalone native HWND + D3D11 Flip SwapChain presenter.
/// Completely bypasses WebView2 / browser compositing for minimal latency at 2K120 / 4K60.
pub struct NativeD3d11Presenter {
    ctx: D3dContext,
    swapchain: IDXGISwapChain1,
    rtv: Option<ID3D11RenderTargetView>,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    width: u32,
    height: u32,
    allow_tearing: bool,
    swap_flags: u32,
    waitable_handle: HANDLE,
    // Strong COM ref prevents pointer-reuse ABA bugs when caching SRVs.
    cached_nv12_tex: Option<ID3D11Texture2D>,
    y_srv: Option<ID3D11ShaderResourceView>,
    uv_srv: Option<ID3D11ShaderResourceView>,
}

impl NativeD3d11Presenter {
    pub fn new(ctx: D3dContext, window: &Window) -> Result<Self> {
        let hwnd = match window.window_handle()?.as_raw() {
            RawWindowHandle::Win32(h) => HWND(h.hwnd.get() as *mut std::ffi::c_void),
            _ => return Err(anyhow!("NativeD3d11Presenter requires a Win32 HWND")),
        };

        let size = window.inner_size();
        let width = size.width.max(2);
        let height = size.height.max(2);

        let dxgi_device: IDXGIDevice = ctx.device.cast()?;
        let adapter = unsafe { dxgi_device.GetAdapter()? };
        let factory: IDXGIFactory2 = unsafe { adapter.GetParent()? };

        let allow_tearing = if let Ok(f5) = factory.cast::<IDXGIFactory5>() {
            let mut tearing: BOOL = BOOL(0);
            let ok = unsafe {
                f5.CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                    &mut tearing as *mut _ as *mut std::ffi::c_void,
                    std::mem::size_of::<BOOL>() as u32,
                )
            };
            ok.is_ok() && tearing.as_bool()
        } else {
            false
        };

        let mut swap_flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
        if allow_tearing {
            swap_flags |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32;
        }

        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_UNSPECIFIED,
            Flags: swap_flags,
        };

        let swapchain = unsafe { factory.CreateSwapChainForHwnd(&ctx.device, hwnd, &desc, None, None) }
            .context("CreateSwapChainForHwnd failed")?;

        let waitable_handle = if let Ok(sc2) = swapchain.cast::<IDXGISwapChain2>() {
            unsafe {
                let _ = sc2.SetMaximumFrameLatency(1);
                sc2.GetFrameLatencyWaitableObject()
            }
        } else {
            HANDLE::default()
        };

        let vs_blob = compile_shader(NV12_RENDER_HLSL, "vs_main", "vs_5_0")?;
        let ps_blob = compile_shader(NV12_RENDER_HLSL, "ps_main", "ps_5_0")?;

        let mut vs: Option<ID3D11VertexShader> = None;
        let mut ps: Option<ID3D11PixelShader> = None;
        unsafe {
            let vs_bytes = std::slice::from_raw_parts(
                vs_blob.GetBufferPointer() as *const u8,
                vs_blob.GetBufferSize(),
            );
            let ps_bytes = std::slice::from_raw_parts(
                ps_blob.GetBufferPointer() as *const u8,
                ps_blob.GetBufferSize(),
            );
            ctx.device
                .CreateVertexShader(vs_bytes, None, Some(&mut vs))
                .context("CreateVertexShader failed")?;
            ctx.device
                .CreatePixelShader(ps_bytes, None, Some(&mut ps))
                .context("CreatePixelShader failed")?;
        }

        let samp_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut sampler: Option<ID3D11SamplerState> = None;
        unsafe {
            ctx.device
                .CreateSamplerState(&samp_desc, Some(&mut sampler))
                .context("CreateSamplerState failed")?;
        }

        let mut presenter = Self {
            ctx,
            swapchain,
            rtv: None,
            vs: vs.ok_or_else(|| anyhow!("VS null"))?,
            ps: ps.ok_or_else(|| anyhow!("PS null"))?,
            sampler: sampler.ok_or_else(|| anyhow!("Sampler null"))?,
            width,
            height,
            allow_tearing,
            swap_flags,
            waitable_handle,
            cached_nv12_tex: None,
            y_srv: None,
            uv_srv: None,
        };
        presenter.create_backbuffer_rtv()?;
        Ok(presenter)
    }

    fn create_backbuffer_rtv(&mut self) -> Result<()> {
        let backbuf: ID3D11Texture2D = unsafe { self.swapchain.GetBuffer(0)? };
        let mut rtv: Option<ID3D11RenderTargetView> = None;
        unsafe {
            self.ctx
                .device
                .CreateRenderTargetView(&backbuf, None, Some(&mut rtv))
                .context("CreateRenderTargetView failed")?;
        }
        self.rtv = rtv;
        Ok(())
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if width < 2 || height < 2 || (width == self.width && height == self.height) {
            return Ok(());
        }
        self.rtv = None;
        unsafe {
            self.swapchain
                .ResizeBuffers(
                    2,
                    width,
                    height,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(self.swap_flags as i32),
                )
                .context("ResizeBuffers failed")?;
        }
        self.width = width;
        self.height = height;
        self.create_backbuffer_rtv()
    }

    /// Render a single-slice `DXGI_FORMAT_NV12` texture (owned copy, not a Texture2DArray) and present.
    pub fn present_nv12(&mut self, nv12_tex: &ID3D11Texture2D) -> Result<()> {
        if !self.waitable_handle.is_invalid() {
            unsafe {
                let _ = WaitForSingleObjectEx(self.waitable_handle, 50, false);
            }
        }

        let needs_rebuild = match self.cached_nv12_tex.as_ref() {
            Some(prev) => prev != nv12_tex || self.y_srv.is_none(),
            None => true,
        };
        if needs_rebuild {
            let y_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R8_UNORM,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let uv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R8G8_UNORM,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let mut y_srv = None;
            let mut uv_srv = None;
            unsafe {
                self.ctx
                    .device
                    .CreateShaderResourceView(nv12_tex, Some(&y_desc), Some(&mut y_srv))
                    .context("CreateShaderResourceView (Y) failed")?;
                self.ctx
                    .device
                    .CreateShaderResourceView(nv12_tex, Some(&uv_desc), Some(&mut uv_srv))
                    .context("CreateShaderResourceView (UV) failed")?;
            }
            self.y_srv = y_srv;
            self.uv_srv = uv_srv;
            self.cached_nv12_tex = Some(nv12_tex.clone());
        }

        let rtv = self
            .rtv
            .as_ref()
            .ok_or_else(|| anyhow!("Swapchain RTV is missing"))?;

        let vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: self.width as f32,
            Height: self.height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        unsafe {
            let rtvs = [Some(rtv.clone())];
            self.ctx.context.OMSetRenderTargets(Some(&rtvs), None);
            self.ctx.context.RSSetViewports(Some(&[vp]));
            self.ctx.context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.ctx.context.IASetInputLayout(None);
            self.ctx.context.VSSetShader(&self.vs, None);
            self.ctx.context.PSSetShader(&self.ps, None);
            let srvs = [self.y_srv.clone(), self.uv_srv.clone()];
            self.ctx.context.PSSetShaderResources(0, Some(&srvs));
            let samps = [Some(self.sampler.clone())];
            self.ctx.context.PSSetSamplers(0, Some(&samps));
            self.ctx.context.Draw(3, 0);

            let null_srvs: [Option<ID3D11ShaderResourceView>; 2] = [None, None];
            self.ctx.context.PSSetShaderResources(0, Some(&null_srvs));

            let (sync_interval, present_flags) = if self.allow_tearing {
                (0, DXGI_PRESENT_ALLOW_TEARING)
            } else {
                (1, windows::Win32::Graphics::Dxgi::DXGI_PRESENT(0))
            };
            let hr = self.swapchain.Present(sync_interval, present_flags);
            hr.ok().context("IDXGISwapChain::Present failed")?;
        }
        Ok(())
    }
}

impl Drop for NativeD3d11Presenter {
    fn drop(&mut self) {
        if !self.waitable_handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.waitable_handle);
            }
        }
    }
}

fn compile_shader(source: &str, entry: &str, target: &str) -> Result<ID3DBlob> {
    let entry_c = std::ffi::CString::new(entry)?;
    let target_c = std::ffi::CString::new(target)?;
    let mut code: Option<ID3DBlob> = None;
    let mut err: Option<ID3DBlob> = None;
    let hr = unsafe {
        D3DCompile(
            source.as_ptr() as *const std::ffi::c_void,
            source.len(),
            s!("prismcast_render.hlsl"),
            None,
            None,
            windows::core::PCSTR(entry_c.as_ptr() as *const u8),
            windows::core::PCSTR(target_c.as_ptr() as *const u8),
            0,
            0,
            &mut code,
            Some(&mut err),
        )
    };
    if hr.is_err() {
        let msg = err
            .map(|b| unsafe {
                let slice =
                    std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize());
                String::from_utf8_lossy(slice).into_owned()
            })
            .unwrap_or_else(|| format!("{hr:?}"));
        return Err(anyhow!("Render shader compile error ({entry}): {msg}"));
    }
    code.ok_or_else(|| anyhow!("D3DCompile returned null blob"))
}
