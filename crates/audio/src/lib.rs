//! Phase 1B audio capture/encoding contracts.
//!
//! Planned implementation:
//! - Windows WASAPI Application Loopback (`PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`)
//!   to avoid echo and capture browser Audio Service subprocesses.
//! - Explicit 48 kHz stereo float32 mix format (never relying on `GetMixFormat`).
//! - Silence padding when idle to keep A/V QPC clocks aligned.
//! - Opus 48 kHz / 128 kbps / 10 ms frame encoding.

use thiserror::Error;

/// Minimum Windows build officially supporting WASAPI Process Loopback.
pub const MIN_PROCESS_LOOPBACK_BUILD: u32 = 20348;

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("WASAPI process loopback is not yet wired (Phase 1B)")]
    NotImplemented,
    #[error("unsupported Windows build {0}; requires >= {MIN_PROCESS_LOOPBACK_BUILD}")]
    UnsupportedOsBuild(u32),
}

/// Target mode for audio capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCaptureMode {
    /// Capture only the target PID and its child process tree (e.g., browser audio service).
    ProcessTree { pid: u32 },
    /// Fallback system loopback capture.
    SystemLoopback,
}

/// Audio encoding preset for low-latency screen sharing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioConfig {
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub bitrate_bps: u32,
    pub frame_duration_ms: u32,
    pub mode: AudioCaptureMode,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            sample_rate_hz: 48_000,
            channels: 2,
            bitrate_bps: 128_000,
            frame_duration_ms: 10,
            mode: AudioCaptureMode::SystemLoopback,
        }
    }
}

/// Encoded Opus packet timestamped on the shared QPC monotonic clock.
#[derive(Debug, Clone)]
pub struct AudioPacket {
    pub pts_us: u64,
    pub payload: Vec<u8>,
}

/// Trait implemented in Phase 1B by the WASAPI + Opus backend.
pub trait AudioCapturer: Send {
    fn config(&self) -> AudioConfig;
    fn try_recv(&mut self) -> Result<Option<AudioPacket>, AudioError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_audio_config_matches_opus_low_latency_spec() {
        let cfg = AudioConfig::default();
        assert_eq!(cfg.sample_rate_hz, 48_000);
        assert_eq!(cfg.channels, 2);
        assert_eq!(cfg.bitrate_bps, 128_000);
        assert_eq!(cfg.frame_duration_ms, 10);
    }
}
