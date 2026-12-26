use crate::d3d::{primary_monitor, D3dContext, MonitorInfo};
use anyhow::{anyhow, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{IInspectable, Interface};
use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::{EventRegistrationToken, TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind,
    GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

struct SendWinrtDevice(IDirect3DDevice);
unsafe impl Send for SendWinrtDevice {}

struct SharedLatestFrame {
    // Double-buffered staging textures prevent callback writes from clobbering the texture
    // currently bound as an SRV on the GPU encode thread.
    slots: [Option<ID3D11Texture2D>; 2],
    latest_slot: usize,
    width: u32,
    height: u32,
    seq: u64,
    content_size: SizeInt32,
}

// Safety: D3D11 device has multithread protection enabled and accesses are serialized by Mutex.
unsafe impl Send for SharedLatestFrame {}

/// Windows.Graphics.Capture monitor capturer using a free-threaded frame pool.
///
/// Key safeguards:
/// - Drains `TryGetNextFrame` to the latest frame and copies immediately into an owned GPU
///   texture before dropping the WGC frame (prevents silent pool starvation).
/// - Uses `CreateFreeThreaded` (no DispatcherQueue needed).
/// - Removes event handler before closing session and pool to avoid teardown deadlocks.
pub struct WgcCapturer {
    ctx: D3dContext,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    d3d_winrt_device: IDirect3DDevice,
    event_token: EventRegistrationToken,
    closing: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedLatestFrame>>,
    last_seq: u64,
    pub monitor_info: MonitorInfo,
}

impl WgcCapturer {
    pub fn new_primary(ctx: D3dContext) -> Result<Self> {
        unsafe {
            // S_OK or S_FALSE (already initialized on this thread) are both acceptable.
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }

        let (hmon, monitor_info) = primary_monitor()?;
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("Failed to get IGraphicsCaptureItemInterop factory")?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(hmon) }
            .context("IGraphicsCaptureItemInterop::CreateForMonitor failed")?;
        let initial_size = item.Size().context("GraphicsCaptureItem::Size failed")?;

        let dxgi_device: IDXGIDevice = ctx.device.cast()?;
        let inspectable: IInspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .context("CreateDirect3D11DeviceFromDXGIDevice failed")?;
        let d3d_winrt_device: IDirect3DDevice = inspectable.cast()?;

        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &d3d_winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            initial_size,
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded failed")?;

        let session = pool
            .CreateCaptureSession(&item)
            .context("CreateCaptureSession failed")?;

        // Best-effort borderless capture (Win11+).
        if let Ok(op) = GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless) {
            let _ = op.get();
        }
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(true);

        // Win11 24H2+ defaults MinUpdateInterval higher unless explicitly lowered.
        if let Ok(present) = ApiInformation::IsPropertyPresent(
            &windows::core::HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
            &windows::core::HSTRING::from("MinUpdateInterval"),
        ) {
            if present {
                // 1 ms = 10,000 * 100ns ticks.
                let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000 });
            }
        }

        let tex0 = ctx.create_bgra_texture(
            initial_size.Width.max(2) as u32,
            initial_size.Height.max(2) as u32,
            false,
        )?;
        let tex1 = ctx.create_bgra_texture(
            initial_size.Width.max(2) as u32,
            initial_size.Height.max(2) as u32,
            false,
        )?;
        let closing = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(SharedLatestFrame {
            slots: [Some(tex0), Some(tex1)],
            latest_slot: 0,
            width: initial_size.Width.max(2) as u32,
            height: initial_size.Height.max(2) as u32,
            seq: 0,
            content_size: initial_size,
        }));

        let shared_cb = Arc::clone(&shared);
        let closing_cb = Arc::clone(&closing);
        let ctx_cb = ctx.clone();
        let dev_cb = SendWinrtDevice(d3d_winrt_device.clone());

        let handler = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
            move |pool_opt, _| {
                if closing_cb.load(Ordering::Acquire) {
                    return Ok(());
                }
                let Some(pool) = pool_opt else {
                    return Ok(());
                };
                let dev_cb_ref = &dev_cb;
                // Drain all queued frames; keep only the newest one and release WGC frames immediately.
                let mut newest = None;
                while let Ok(frame) = pool.TryGetNextFrame() {
                    newest = Some(frame);
                }
                let Some(frame) = newest else {
                    return Ok(());
                };

                let frame_size = frame.ContentSize()?;
                let surface = frame.Surface()?;
                let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
                let src_tex: ID3D11Texture2D = unsafe { access.GetInterface()? };

                if let Ok(mut guard) = shared_cb.lock() {
                    let w = frame_size.Width.max(2) as u32;
                    let h = frame_size.Height.max(2) as u32;
                    if guard.width != w || guard.height != h || guard.slots[0].is_none() || guard.slots[1].is_none() {
                        if let (Ok(t0), Ok(t1)) = (
                            ctx_cb.create_bgra_texture(w, h, false),
                            ctx_cb.create_bgra_texture(w, h, false),
                        ) {
                            guard.slots = [Some(t0), Some(t1)];
                            guard.width = w;
                            guard.height = h;
                        }
                        if guard.content_size != frame_size {
                            guard.content_size = frame_size;
                            let _ = pool.Recreate(
                                &dev_cb_ref.0,
                                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                                2,
                                frame_size,
                            );
                        }
                    }

                    let write_slot = 1 - guard.latest_slot;
                    if let Some(dst) = guard.slots[write_slot].as_ref() {
                        unsafe {
                            ctx_cb.context.CopyResource(dst, &src_tex);
                        }
                        guard.latest_slot = write_slot;
                        guard.seq = guard.seq.wrapping_add(1);
                    }
                }
                // `frame` is dropped here, immediately returning the slot to WGC's pool.
                Ok(())
            },
        );

        let event_token = pool
            .FrameArrived(&handler)
            .context("Failed to register FrameArrived handler")?;

        session
            .StartCapture()
            .context("GraphicsCaptureSession::StartCapture failed")?;

        Ok(Self {
            ctx,
            pool,
            session,
            d3d_winrt_device,
            event_token,
            closing,
            shared,
            last_seq: 0,
            monitor_info,
        })
    }

    /// Wait up to `timeout` for a new frame; if the desktop is static, returns the last captured
    /// texture along with `is_new = false` so callers can choose to re-encode or skip.
    pub fn grab_latest(&mut self, timeout: Duration) -> Result<(ID3D11Texture2D, u32, u32, bool)> {
        let deadline = Instant::now() + timeout;
        loop {
            {
                let guard = self
                    .shared
                    .lock()
                    .map_err(|_| anyhow!("WGC shared state poisoned"))?;
                if guard.seq != self.last_seq {
                    if let Some(tex) = guard.slots[guard.latest_slot].clone() {
                        self.last_seq = guard.seq;
                        return Ok((tex, guard.width, guard.height, true));
                    }
                }
            }
            if Instant::now() >= deadline {
                let guard = self
                    .shared
                    .lock()
                    .map_err(|_| anyhow!("WGC shared state poisoned"))?;
                let tex = guard.slots[guard.latest_slot]
                    .clone()
                    .ok_or_else(|| anyhow!("No WGC texture available yet"))?;
                return Ok((tex, guard.width, guard.height, false));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[allow(dead_code)]
    pub fn winrt_device(&self) -> &IDirect3DDevice {
        &self.d3d_winrt_device
    }

    #[allow(dead_code)]
    pub fn context(&self) -> &D3dContext {
        &self.ctx
    }
}

impl Drop for WgcCapturer {
    fn drop(&mut self) {
        // Strict teardown order to avoid deadlock: signal closing -> detach handler -> close session -> close pool.
        self.closing.store(true, Ordering::Release);
        let _ = self.pool.RemoveFrameArrived(self.event_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
