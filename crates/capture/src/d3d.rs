use anyhow::{anyhow, Context, Result};
use windows::core::Interface;
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11Device3, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BIND_UNORDERED_ACCESS, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIAdapter};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, HMONITOR, MONITORINFOEXW, MONITOR_DEFAULTTOPRIMARY};

#[derive(Debug, Clone)]
pub struct GpuAdapterInfo {
    pub description: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub dedicated_vram_mb: u64,
}

#[derive(Debug, Clone)]
pub struct MonitorInfo {
    pub device_name: String,
    pub width: u32,
    pub height: u32,
}

/// Shared Direct3D 11 device & immediate context with multithread protection enabled.
/// Used across capture, compute conversion, FFmpeg D3D11VA encode/decode, and swapchain present.
#[derive(Clone)]
pub struct D3dContext {
    pub device: ID3D11Device,
    pub device3: ID3D11Device3,
    pub context: ID3D11DeviceContext,
    pub adapter_info: GpuAdapterInfo,
}

// Safety: ID3D10/ID3D11Multithread::SetMultithreadProtected(true) is enabled on creation.
unsafe impl Send for D3dContext {}
unsafe impl Sync for D3dContext {}

impl D3dContext {
    pub fn new() -> Result<Self> {
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];

        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let mut actual_level = D3D_FEATURE_LEVEL_11_0;

        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut actual_level),
                Some(&mut context),
            )
            .context("D3D11CreateDevice failed")?;
        }

        let device = device.ok_or_else(|| anyhow!("D3D11CreateDevice returned null device"))?;
        let context = context.ok_or_else(|| anyhow!("D3D11CreateDevice returned null context"))?;

        // Mandatory when sharing ID3D11Device with WGC and FFmpeg D3D11VA.
        let mt: ID3D11Multithread = device
            .cast()
            .context("Failed to query ID3D11Multithread")?;
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }

        // Elevate GPU queue priority gently so games don't starve capture/encoding.
        // Note: D3DKMT REALTIME priority stays off by default.
        let dxgi_device: IDXGIDevice = device.cast().context("Failed to query IDXGIDevice")?;
        unsafe {
            let _ = dxgi_device.SetGPUThreadPriority(7);
        }

        let adapter: IDXGIAdapter = unsafe { dxgi_device.GetAdapter() }
            .context("Failed to get IDXGIAdapter from IDXGIDevice")?;
        let desc = unsafe { adapter.GetDesc() }.context("IDXGIAdapter::GetDesc failed")?;
        let end = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let description = String::from_utf16_lossy(&desc.Description[..end]);

        let device3: ID3D11Device3 = device
            .cast()
            .context("Failed to query ID3D11Device3 (required for NV12 PlaneSlice views)")?;

        Ok(Self {
            device,
            device3,
            context,
            adapter_info: GpuAdapterInfo {
                description,
                vendor_id: desc.VendorId,
                device_id: desc.DeviceId,
                dedicated_vram_mb: (desc.DedicatedVideoMemory as u64) / (1024 * 1024),
            },
        })
    }

    pub fn create_bgra_texture(&self, width: u32, height: u32, uav: bool) -> Result<ID3D11Texture2D> {
        let mut bind = D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0;
        if uav {
            bind |= D3D11_BIND_UNORDERED_ACCESS.0;
        }
        self.create_texture(width, height, DXGI_FORMAT_B8G8R8A8_UNORM, bind as u32)
    }

    pub fn create_nv12_texture(&self, width: u32, height: u32, uav: bool) -> Result<ID3D11Texture2D> {
        let mut bind = D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0;
        if uav {
            bind |= D3D11_BIND_UNORDERED_ACCESS.0;
        }
        self.create_texture(width, height, DXGI_FORMAT_NV12, bind as u32)
    }

    pub fn create_texture(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        bind_flags: u32,
    ) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind_flags,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .with_context(|| {
                    format!("CreateTexture2D({width}x{height}, fmt={format:?}, bind={bind_flags:#x}) failed")
                })?;
        }
        tex.ok_or_else(|| anyhow!("CreateTexture2D returned null texture"))
    }

    pub fn flush(&self) {
        unsafe {
            self.context.Flush();
        }
    }
}

pub fn primary_monitor() -> Result<(HMONITOR, MonitorInfo)> {
    let hmon = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    if hmon.is_invalid() {
        return Err(anyhow!("MonitorFromPoint returned invalid HMONITOR"));
    }
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let ok = unsafe { GetMonitorInfoW(hmon, &mut info.monitorInfo) };
    if !ok.as_bool() {
        return Err(anyhow!("GetMonitorInfoW failed"));
    }
    let end = info
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szDevice.len());
    let device_name = String::from_utf16_lossy(&info.szDevice[..end]);
    let rc = info.monitorInfo.rcMonitor;
    let width = (rc.right - rc.left).max(0) as u32;
    let height = (rc.bottom - rc.top).max(0) as u32;
    Ok((
        hmon,
        MonitorInfo {
            device_name,
            width,
            height,
        },
    ))
}
