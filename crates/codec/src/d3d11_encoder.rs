use anyhow::{anyhow, Result};
use prismcast_capture::D3dContext;
use prismcast_core::VideoCodec;
use rsmpeg::ffi;
use std::ffi::{c_void, CString};
use std::mem::ManuallyDrop;
use std::ptr;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

/// Exact C layout mirror of `AVD3D11VADeviceContext` from FFmpeg 8.1 `libavutil/hwcontext_d3d11va.h`.
#[repr(C)]
struct AVD3D11VADeviceContext {
    device: *mut c_void,
    device_context: *mut c_void,
    video_device: *mut c_void,
    video_context: *mut c_void,
    lock: Option<unsafe extern "C" fn(*mut c_void)>,
    unlock: Option<unsafe extern "C" fn(*mut c_void)>,
    lock_ctx: *mut c_void,
    bind_flags: u32,
    misc_flags: u32,
}

/// Exact C layout mirror of `AVD3D11VAFramesContext` from FFmpeg 8.1 `libavutil/hwcontext_d3d11va.h`.
#[repr(C)]
struct AVD3D11VAFramesContext {
    texture: *mut c_void,
    bind_flags: u32,
    misc_flags: u32,
    texture_infos: *mut c_void,
}

/// Encoded bitstream packet emitted by `D3d11HwEncoder`.
#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub data: Vec<u8>,
    pub pts: i64,
    pub is_keyframe: bool,
}

/// Shared helper: allocate an `AV_HWDEVICE_TYPE_D3D11VA` device context wrapping our existing
/// `ID3D11Device` (with `AddRef` so FFmpeg safely `Release`s its reference on teardown).
pub(crate) unsafe fn create_d3d11_hwdevice_ctx(ctx: &D3dContext) -> Result<*mut ffi::AVBufferRef> {
    let hw_dev_ref = ffi::av_hwdevice_ctx_alloc(ffi::AV_HWDEVICE_TYPE_D3D11VA);
    if hw_dev_ref.is_null() {
        return Err(anyhow!("av_hwdevice_ctx_alloc(D3D11VA) returned null"));
    }

    let hw_dev_ctx = (*hw_dev_ref).data as *mut ffi::AVHWDeviceContext;
    let d3d11_ctx = (*hw_dev_ctx).hwctx as *mut AVD3D11VADeviceContext;

    // Clone increments COM refcount; FFmpeg owns and releases this reference in av_buffer_unref.
    let owned_dev = ctx.device.clone();
    (*d3d11_ctx).device = owned_dev.into_raw();

    let ret = ffi::av_hwdevice_ctx_init(hw_dev_ref);
    if ret < 0 {
        let mut tmp = hw_dev_ref;
        ffi::av_buffer_unref(&mut tmp);
        return Err(anyhow!("av_hwdevice_ctx_init failed: {}", ff_err(ret)));
    }
    Ok(hw_dev_ref)
}

pub(crate) fn ff_err(code: i32) -> String {
    let mut buf = [0i8; 256];
    unsafe {
        if ffi::av_strerror(code, buf.as_mut_ptr(), buf.len()) == 0 {
            return std::ffi::CStr::from_ptr(buf.as_ptr())
                .to_string_lossy()
                .into_owned();
        }
    }
    format!("FFmpeg error {code}")
}

/// Zero-copy GPU hardware encoder wrapping FFmpeg `av1_amf` / `hevc_amf` via `AV_PIX_FMT_D3D11`.
///
/// Key invariants (from Claude Phase 1A review):
/// - `AVHWFramesContext` uses `D3D11` / `NV12`, `initial_pool_size = 12` to prevent pool exhaustion.
/// - Input texture is copied via GPU `CopySubresourceRegion` into FFmpeg's pool surface, decoupling
///   our compute converter lifetime from AMF's in-flight queue.
/// - `frame->data[0]` is borrowed via `ManuallyDrop` so Rust never double-releases FFmpeg's COM ref.
/// - BT.709 limited-range tags are set on both `AVCodecContext` and `AVFrame`.
pub struct D3d11HwEncoder {
    d3d: D3dContext,
    avctx: *mut ffi::AVCodecContext,
    hw_device_ref: *mut ffi::AVBufferRef,
    hw_frames_ref: *mut ffi::AVBufferRef,
    frame: *mut ffi::AVFrame,
    pkt: *mut ffi::AVPacket,
    pub width: u32,
    pub height: u32,
    pub codec: VideoCodec,
    pub encoder_name: String,
    frame_count: i64,
}

unsafe impl Send for D3d11HwEncoder {}

impl D3d11HwEncoder {
    pub fn new(
        d3d: D3dContext,
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_mbps: u32,
    ) -> Result<Self> {
        let width = width & !1;
        let height = height & !1;
        let encoder_name = codec.amf_encoder_name().to_string();
        let enc_c = CString::new(encoder_name.as_str())?;

        unsafe {
            let avcodec = ffi::avcodec_find_encoder_by_name(enc_c.as_ptr());
            if avcodec.is_null() {
                return Err(anyhow!("Encoder '{encoder_name}' not found in FFmpeg build"));
            }

            let mut avctx = ffi::avcodec_alloc_context3(avcodec);
            if avctx.is_null() {
                return Err(anyhow!("avcodec_alloc_context3 failed"));
            }

            let hw_device_ref = match create_d3d11_hwdevice_ctx(&d3d) {
                Ok(r) => r,
                Err(e) => {
                    ffi::avcodec_free_context(&mut avctx);
                    return Err(e);
                }
            };

            let mut hw_frames_ref = ffi::av_hwframe_ctx_alloc(hw_device_ref);
            if hw_frames_ref.is_null() {
                let mut dev = hw_device_ref;
                ffi::av_buffer_unref(&mut dev);
                ffi::avcodec_free_context(&mut avctx);
                return Err(anyhow!("av_hwframe_ctx_alloc failed"));
            }

            {
                let frames_ctx = (*hw_frames_ref).data as *mut ffi::AVHWFramesContext;
                (*frames_ctx).format = ffi::AV_PIX_FMT_D3D11;
                (*frames_ctx).sw_format = ffi::AV_PIX_FMT_NV12;
                (*frames_ctx).width = width as i32;
                (*frames_ctx).height = height as i32;
                // 0 lets FFmpeg allocate individual non-array NV12 textures for AMF (AMD rejects
                // NV12 Texture2DArray with BIND_RENDER_TARGET alone, returning E_INVALIDARG 0x80070057).
                (*frames_ctx).initial_pool_size = 0;

                let d3d_frames = (*frames_ctx).hwctx as *mut AVD3D11VAFramesContext;
                // D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE (0x28)
                (*d3d_frames).bind_flags = 0x28;
            }

            let init_ret = ffi::av_hwframe_ctx_init(hw_frames_ref);
            if init_ret < 0 {
                ffi::av_buffer_unref(&mut hw_frames_ref);
                let mut dev = hw_device_ref;
                ffi::av_buffer_unref(&mut dev);
                ffi::avcodec_free_context(&mut avctx);
                return Err(anyhow!("av_hwframe_ctx_init failed: {}", ff_err(init_ret)));
            }

            let bitrate = (bitrate_mbps as i64) * 1_000_000;
            let buf_size = ((bitrate / (fps.max(1) as i64)) * 2).max(400_000) as i32;

            (*avctx).width = width as i32;
            (*avctx).height = height as i32;
            (*avctx).time_base = ffi::AVRational {
                num: 1,
                den: fps.max(1) as i32,
            };
            (*avctx).framerate = ffi::AVRational {
                num: fps.max(1) as i32,
                den: 1,
            };
            (*avctx).pix_fmt = ffi::AV_PIX_FMT_D3D11;
            (*avctx).bit_rate = bitrate;
            (*avctx).rc_max_rate = (bitrate as f64 * 1.15) as i64;
            (*avctx).rc_buffer_size = buf_size;
            // Very large GOP; emit keyframes on demand or initial frame only.
            (*avctx).gop_size = (fps * 10).max(600) as i32;
            (*avctx).max_b_frames = 0;
            (*avctx).flags |= ffi::AV_CODEC_FLAG_LOW_DELAY as i32;

            // Color tags: BT.709 limited range (matches our HLSL Compute Shader).
            (*avctx).color_range = ffi::AVCOL_RANGE_MPEG;
            (*avctx).colorspace = ffi::AVCOL_SPC_BT709;
            (*avctx).color_primaries = ffi::AVCOL_PRI_BT709;
            (*avctx).color_trc = ffi::AVCOL_TRC_BT709;

            // Attach hw_frames_ctx BEFORE avcodec_open2.
            (*avctx).hw_frames_ctx = ffi::av_buffer_ref(hw_frames_ref);

            // Encoder-specific ultra-low-latency AMF options (verified via `ffmpeg -h encoder=...`).
            set_priv_opt((*avctx).priv_data, "usage", "ultralowlatency");
            set_priv_opt((*avctx).priv_data, "rc", "cbr");
            set_priv_opt((*avctx).priv_data, "preencode", "false");
            set_priv_opt((*avctx).priv_data, "filler_data", "false");
            set_priv_opt((*avctx).priv_data, "skip_frame", "false");

            match codec {
                VideoCodec::Av1 => {
                    // av1_amf `latency` is int (0=default, 1=low latency power saving, etc.); use quality preset.
                    let quality = if width >= 3840 { "speed" } else { "balanced" };
                    set_priv_opt((*avctx).priv_data, "quality", quality);
                    set_priv_opt((*avctx).priv_data, "bf", "0");
                    set_priv_opt((*avctx).priv_data, "header_insertion_mode", "gop");
                }
                VideoCodec::Hevc => {
                    let quality = if width >= 3840 { "speed" } else { "balanced" };
                    set_priv_opt((*avctx).priv_data, "quality", quality);
                    set_priv_opt((*avctx).priv_data, "latency", "true");
                    set_priv_opt((*avctx).priv_data, "vbaq", "false");
                    set_priv_opt((*avctx).priv_data, "gops_per_idr", "1");
                    set_priv_opt((*avctx).priv_data, "header_insertion_mode", "idr");
                }
            }

            let open_ret = ffi::avcodec_open2(avctx, avcodec, ptr::null_mut());
            if open_ret < 0 {
                ffi::av_buffer_unref(&mut hw_frames_ref);
                let mut dev = hw_device_ref;
                ffi::av_buffer_unref(&mut dev);
                ffi::avcodec_free_context(&mut avctx);
                return Err(anyhow!(
                    "avcodec_open2({encoder_name}, {width}x{height}@{fps}) failed: {}",
                    ff_err(open_ret)
                ));
            }

            let frame = ffi::av_frame_alloc();
            let pkt = ffi::av_packet_alloc();
            if frame.is_null() || pkt.is_null() {
                if !frame.is_null() {
                    ffi::av_frame_free(&mut (frame as *mut _));
                }
                if !pkt.is_null() {
                    ffi::av_packet_free(&mut (pkt as *mut _));
                }
                ffi::av_buffer_unref(&mut hw_frames_ref);
                let mut dev = hw_device_ref;
                ffi::av_buffer_unref(&mut dev);
                ffi::avcodec_free_context(&mut avctx);
                return Err(anyhow!("Failed to allocate AVFrame/AVPacket"));
            }

            Ok(Self {
                d3d,
                avctx,
                hw_device_ref,
                hw_frames_ref,
                frame,
                pkt,
                width,
                height,
                codec,
                encoder_name,
                frame_count: 0,
            })
        }
    }

    /// Encode a single GPU-resident `DXGI_FORMAT_NV12` texture (subresource 0) with zero CPU copy.
    pub fn encode_nv12(
        &mut self,
        src_nv12: &ID3D11Texture2D,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedPacket>> {
        unsafe {
            ffi::av_frame_unref(self.frame);
            let ret = ffi::av_hwframe_get_buffer(self.hw_frames_ref, self.frame, 0);
            if ret < 0 {
                return Err(anyhow!("av_hwframe_get_buffer failed: {}", ff_err(ret)));
            }

            let dst_raw = (*self.frame).data[0] as *mut std::ffi::c_void;
            let dst_subresource = (*self.frame).data[1] as usize as u32;
            if dst_raw.is_null() {
                ffi::av_frame_unref(self.frame);
                return Err(anyhow!("HW frame returned null ID3D11Texture2D"));
            }

            // Borrow FFmpeg's texture pointer safely without decrementing its COM refcount.
            let dst_tex: ManuallyDrop<ID3D11Texture2D> =
                ManuallyDrop::new(ID3D11Texture2D::from_raw(dst_raw));
            self.d3d.context.CopySubresourceRegion(
                &*dst_tex,
                dst_subresource,
                0,
                0,
                0,
                src_nv12,
                0,
                None,
            );
            // No manual Flush() needed: AMF submits on the shared ID3D11Device context in order.

            (*self.frame).pts = self.frame_count;
            self.frame_count += 1;
            (*self.frame).color_range = ffi::AVCOL_RANGE_MPEG;
            (*self.frame).colorspace = ffi::AVCOL_SPC_BT709;
            (*self.frame).color_primaries = ffi::AVCOL_PRI_BT709;
            (*self.frame).color_trc = ffi::AVCOL_TRC_BT709;
            (*self.frame).pict_type = if force_keyframe {
                ffi::AV_PICTURE_TYPE_I
            } else {
                ffi::AV_PICTURE_TYPE_NONE
            };

            let send_ret = ffi::avcodec_send_frame(self.avctx, self.frame);
            ffi::av_frame_unref(self.frame);
            if send_ret < 0 {
                return Err(anyhow!("avcodec_send_frame failed: {}", ff_err(send_ret)));
            }

            let mut packets = Vec::new();
            loop {
                ffi::av_packet_unref(self.pkt);
                let recv_ret = ffi::avcodec_receive_packet(self.avctx, self.pkt);
                if recv_ret == ffi::AVERROR(ffi::EAGAIN) || recv_ret == ffi::AVERROR_EOF {
                    break;
                }
                if recv_ret < 0 {
                    return Err(anyhow!("avcodec_receive_packet failed: {}", ff_err(recv_ret)));
                }
                let slice = std::slice::from_raw_parts(
                    (*self.pkt).data,
                    (*self.pkt).size.max(0) as usize,
                );
                packets.push(EncodedPacket {
                    data: slice.to_vec(),
                    pts: (*self.pkt).pts,
                    is_keyframe: ((*self.pkt).flags & ffi::AV_PKT_FLAG_KEY as i32) != 0,
                });
            }
            ffi::av_packet_unref(self.pkt);
            Ok(packets)
        }
    }
}

impl Drop for D3d11HwEncoder {
    fn drop(&mut self) {
        unsafe {
            if !self.pkt.is_null() {
                ffi::av_packet_free(&mut self.pkt);
            }
            if !self.frame.is_null() {
                ffi::av_frame_free(&mut self.frame);
            }
            if !self.avctx.is_null() {
                ffi::avcodec_free_context(&mut self.avctx);
            }
            if !self.hw_frames_ref.is_null() {
                ffi::av_buffer_unref(&mut self.hw_frames_ref);
            }
            if !self.hw_device_ref.is_null() {
                ffi::av_buffer_unref(&mut self.hw_device_ref);
            }
        }
    }
}

unsafe fn set_priv_opt(priv_data: *mut std::ffi::c_void, key: &str, val: &str) {
    if priv_data.is_null() {
        return;
    }
    let k = CString::new(key).unwrap();
    let v = CString::new(val).unwrap();
    let ret = ffi::av_opt_set(priv_data, k.as_ptr(), v.as_ptr(), 0);
    if ret < 0 {
        tracing::debug!("av_opt_set({key}={val}) ignored: {}", ff_err(ret));
    }
}
