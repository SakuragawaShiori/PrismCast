use crate::d3d11_encoder::{create_d3d11_hwdevice_ctx, ff_err, EncodedPacket};
use anyhow::{anyhow, Context, Result};
use prismcast_capture::D3dContext;
use prismcast_core::VideoCodec;
use rsmpeg::ffi;
use std::ffi::CString;
use std::mem::ManuallyDrop;
use std::ptr;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_BOX};

unsafe extern "C" fn select_d3d11_format(
    _ctx: *mut ffi::AVCodecContext,
    pix_fmts: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    let mut p = pix_fmts;
    while !p.is_null() && *p != ffi::AV_PIX_FMT_NONE {
        if *p == ffi::AV_PIX_FMT_D3D11 {
            return ffi::AV_PIX_FMT_D3D11;
        }
        p = p.add(1);
    }
    ffi::AV_PIX_FMT_NONE
}

/// Zero-copy GPU hardware decoder wrapping FFmpeg `d3d11va` (`AV_PIX_FMT_D3D11`).
///
/// Copies each decoded subresource slice into an owned single-slice `DXGI_FORMAT_NV12` texture
/// (`SHADER_RESOURCE`) and immediately unrefs FFmpeg's `AVFrame`. This avoids:
/// - `Texture2DArray` HLSL sampling black-screen traps,
/// - vendor driver restrictions on `BIND_DECODER | BIND_SHADER_RESOURCE`, and
/// - decoder reference pool stalls caused by holding decoded `AVFrame`s during present.
pub struct D3d11HwDecoder {
    d3d: D3dContext,
    avctx: *mut ffi::AVCodecContext,
    hw_device_ref: *mut ffi::AVBufferRef,
    frame: *mut ffi::AVFrame,
    pkt: *mut ffi::AVPacket,
    out_nv12: Option<ID3D11Texture2D>,
    out_width: u32,
    out_height: u32,
    pub codec: VideoCodec,
}

unsafe impl Send for D3d11HwDecoder {}

impl D3d11HwDecoder {
    pub fn new(d3d: D3dContext, codec: VideoCodec) -> Result<Self> {
        let dec_name = CString::new(codec.decoder_name())?;
        unsafe {
            let avcodec = ffi::avcodec_find_decoder_by_name(dec_name.as_ptr());
            let avcodec = if avcodec.is_null() {
                let codec_id = match codec {
                    VideoCodec::Av1 => ffi::AV_CODEC_ID_AV1,
                    VideoCodec::Hevc => ffi::AV_CODEC_ID_HEVC,
                };
                ffi::avcodec_find_decoder(codec_id)
            } else {
                avcodec
            };
            if avcodec.is_null() {
                return Err(anyhow!("Decoder for {} not found", codec.display_name()));
            }

            let mut avctx = ffi::avcodec_alloc_context3(avcodec);
            if avctx.is_null() {
                return Err(anyhow!("avcodec_alloc_context3 (decoder) failed"));
            }

            let hw_device_ref = match create_d3d11_hwdevice_ctx(&d3d) {
                Ok(r) => r,
                Err(e) => {
                    ffi::avcodec_free_context(&mut avctx);
                    return Err(e);
                }
            };

            (*avctx).hw_device_ctx = ffi::av_buffer_ref(hw_device_ref);
            (*avctx).get_format = Some(select_d3d11_format);
            (*avctx).flags |= ffi::AV_CODEC_FLAG_LOW_DELAY as i32;
            (*avctx).thread_count = 1;

            let open_ret = ffi::avcodec_open2(avctx, avcodec, ptr::null_mut());
            if open_ret < 0 {
                let mut dev = hw_device_ref;
                ffi::av_buffer_unref(&mut dev);
                ffi::avcodec_free_context(&mut avctx);
                return Err(anyhow!(
                    "avcodec_open2 (decoder {}) failed: {}",
                    codec.display_name(),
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
                let mut dev = hw_device_ref;
                ffi::av_buffer_unref(&mut dev);
                ffi::avcodec_free_context(&mut avctx);
                return Err(anyhow!("Failed to allocate decoder AVFrame/AVPacket"));
            }

            Ok(Self {
                d3d,
                avctx,
                hw_device_ref,
                frame,
                pkt,
                out_nv12: None,
                out_width: 0,
                out_height: 0,
                codec,
            })
        }
    }

    /// Hardware-decode a packet and return our owned single-slice NV12 GPU texture if a frame is ready.
    pub fn decode_packet(&mut self, packet: &EncodedPacket) -> Result<Option<(ID3D11Texture2D, u32, u32)>> {
        unsafe {
            ffi::av_packet_unref(self.pkt);
            let alloc_ret = ffi::av_new_packet(self.pkt, packet.data.len() as i32);
            if alloc_ret < 0 {
                return Err(anyhow!("av_new_packet failed: {}", ff_err(alloc_ret)));
            }
            ptr::copy_nonoverlapping(packet.data.as_ptr(), (*self.pkt).data, packet.data.len());
            (*self.pkt).pts = packet.pts;
            if packet.is_keyframe {
                (*self.pkt).flags |= ffi::AV_PKT_FLAG_KEY as i32;
            }

            let send_ret = ffi::avcodec_send_packet(self.avctx, self.pkt);
            ffi::av_packet_unref(self.pkt);
            if send_ret < 0 {
                return Err(anyhow!("avcodec_send_packet failed: {}", ff_err(send_ret)));
            }

            let mut latest: Option<(ID3D11Texture2D, u32, u32)> = None;
            loop {
                ffi::av_frame_unref(self.frame);
                let recv_ret = ffi::avcodec_receive_frame(self.avctx, self.frame);
                if recv_ret == ffi::AVERROR(ffi::EAGAIN) || recv_ret == ffi::AVERROR_EOF {
                    break;
                }
                if recv_ret < 0 {
                    return Err(anyhow!("avcodec_receive_frame failed: {}", ff_err(recv_ret)));
                }

                let w = ((*self.frame).width.max(2) as u32) & !1;
                let h = ((*self.frame).height.max(2) as u32) & !1;

                if (*self.frame).format == ffi::AV_PIX_FMT_D3D11 {
                    let src_raw = (*self.frame).data[0] as *mut std::ffi::c_void;
                    let src_sub = (*self.frame).data[1] as usize as u32;
                    if src_raw.is_null() {
                        continue;
                    }

                    if self.out_nv12.is_none() || self.out_width != w || self.out_height != h {
                        let tex = self
                            .d3d
                            .create_nv12_texture(w, h, false)
                            .context("Failed to allocate decoded NV12 output texture")?;
                        self.out_nv12 = Some(tex);
                        self.out_width = w;
                        self.out_height = h;
                    }

                    let src_tex: ManuallyDrop<ID3D11Texture2D> =
                        ManuallyDrop::new(ID3D11Texture2D::from_raw(src_raw));
                    let dst_tex = self.out_nv12.as_ref().unwrap();
                    // Explicit crop box prevents silent failures when D3D11VA pads surfaces (e.g., 1440->1536, 2160->2176).
                    let src_box = D3D11_BOX {
                        left: 0,
                        top: 0,
                        front: 0,
                        right: w,
                        bottom: h,
                        back: 1,
                    };
                    self.d3d.context.CopySubresourceRegion(
                        dst_tex,
                        0,
                        0,
                        0,
                        0,
                        &*src_tex,
                        src_sub,
                        Some(&src_box),
                    );
                    latest = Some((dst_tex.clone(), w, h));
                } else {
                    return Err(anyhow!(
                        "Decoder fell back from D3D11VA to format {} (expected AV_PIX_FMT_D3D11)",
                        (*self.frame).format
                    ));
                }
            }
            ffi::av_frame_unref(self.frame);
            Ok(latest)
        }
    }
}

impl Drop for D3d11HwDecoder {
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
            if !self.hw_device_ref.is_null() {
                ffi::av_buffer_unref(&mut self.hw_device_ref);
            }
        }
    }
}
