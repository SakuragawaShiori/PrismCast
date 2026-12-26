use rsmpeg::avcodec::AVCodec;
use rsmpeg::ffi;
use serde::Serialize;
use std::ffi::CString;

#[derive(Debug, Clone, Serialize)]
pub struct CodecProbeReport {
    pub ffmpeg_version: String,
    pub av1_amf_encoder: bool,
    pub hevc_amf_encoder: bool,
    pub h264_amf_encoder: bool,
    pub av1_nvenc_encoder: bool,
    pub hevc_nvenc_encoder: bool,
    pub av1_decoder: bool,
    pub hevc_decoder: bool,
}

fn has_encoder(name: &str) -> bool {
    let c = CString::new(name).unwrap();
    AVCodec::find_encoder_by_name(&c).is_some()
}

fn has_decoder(name: &str) -> bool {
    let c = CString::new(name).unwrap();
    AVCodec::find_decoder_by_name(&c).is_some()
}

pub fn probe_codecs() -> CodecProbeReport {
    let version = unsafe {
        let ptr = ffi::av_version_info();
        if ptr.is_null() {
            "unknown".to_string()
        } else {
            std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    };

    CodecProbeReport {
        ffmpeg_version: version,
        av1_amf_encoder: has_encoder("av1_amf"),
        hevc_amf_encoder: has_encoder("hevc_amf"),
        h264_amf_encoder: has_encoder("h264_amf"),
        av1_nvenc_encoder: has_encoder("av1_nvenc"),
        hevc_nvenc_encoder: has_encoder("hevc_nvenc"),
        av1_decoder: has_decoder("av1"),
        hevc_decoder: has_decoder("hevc"),
    }
}
