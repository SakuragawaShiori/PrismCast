use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::time::Instant;

/// Supported hardware video codecs in PrismCast.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    /// Primary codec for RDNA 3 / RTX 40+ / Arc hosts and modern decoders.
    Av1,
    /// Universal fallback codec for mixed A/N setups and older GPUs.
    Hevc,
}

impl VideoCodec {
    pub fn amf_encoder_name(self) -> &'static str {
        match self {
            VideoCodec::Av1 => "av1_amf",
            VideoCodec::Hevc => "hevc_amf",
        }
    }

    pub fn decoder_name(self) -> &'static str {
        match self {
            VideoCodec::Av1 => "av1",
            VideoCodec::Hevc => "hevc",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            VideoCodec::Av1 => "AV1",
            VideoCodec::Hevc => "HEVC",
        }
    }
}

/// Capture input source selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptureSource {
    /// Windows.Graphics.Capture monitor capture.
    Wgc,
    /// Pure GPU animated test pattern (steady 2K120 / 4K60 benchmarking).
    Pattern,
}

/// Core stream configuration.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct StreamConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Target video bitrate in Mbps.
    pub bitrate_mbps: u32,
    pub codec: VideoCodec,
    pub source: CaptureSource,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            width: 2560,
            height: 1440,
            fps: 120,
            bitrate_mbps: 30,
            codec: VideoCodec::Av1,
            source: CaptureSource::Pattern,
        }
    }
}

/// Multi-viewer topology mode tuned for ~50 Mbps home broadband uplink.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TopologyMode {
    /// 1v1 direct peer-to-peer stream.
    DirectOneToOne,
    /// 1v2 star direct stream (each viewer gets half the budget).
    StarOneToTwo,
    /// 1v3..5 two-branch cascade relay (depth <= 2, max 1 downstream per relay).
    CascadeRelay,
}

/// Recommended bitrate preset for a given viewer count and measured uplink.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct BitrateRecommendation {
    pub topology: TopologyMode,
    pub per_stream_mbps: u32,
    pub host_total_uplink_mbps: f64,
    pub recommended_fps: u32,
    pub recommended_resolution: (u32, u32),
    pub protocol_overhead_ratio: f64,
}

/// Compute a conservative bitrate plan from sustained measured uplink (Mbps).
/// Uses a 75% safety factor and 15% RTP/SRTP/FEC overhead estimate.
pub fn recommend_for_broadband(
    sustained_uplink_mbps: f64,
    viewer_count: usize,
) -> BitrateRecommendation {
    let overhead = 1.15;
    let audio_mbps = 0.13;
    let safe_total = (sustained_uplink_mbps * 0.78).max(6.0);

    match viewer_count {
        0 | 1 => {
            let video = ((safe_total / overhead) - audio_mbps).clamp(6.0, 45.0).round() as u32;
            BitrateRecommendation {
                topology: TopologyMode::DirectOneToOne,
                per_stream_mbps: video,
                host_total_uplink_mbps: (video as f64 + audio_mbps) * overhead,
                recommended_fps: if video >= 25 { 120 } else { 60 },
                recommended_resolution: (2560, 1440),
                protocol_overhead_ratio: overhead,
            }
        }
        2 => {
            let per_branch = safe_total / 2.0;
            let video = ((per_branch / overhead) - audio_mbps).clamp(4.0, 22.0).round() as u32;
            BitrateRecommendation {
                topology: TopologyMode::StarOneToTwo,
                per_stream_mbps: video,
                host_total_uplink_mbps: 2.0 * (video as f64 + audio_mbps) * overhead,
                recommended_fps: if video >= 16 { 120 } else { 60 },
                recommended_resolution: (2560, 1440),
                protocol_overhead_ratio: overhead,
            }
        }
        _ => {
            // Host pushes 2 branches; each first-hop peer relays at most 1 downstream.
            let per_branch = safe_total / 2.0;
            let video = ((per_branch / overhead) - audio_mbps).clamp(4.0, 18.0).round() as u32;
            BitrateRecommendation {
                topology: TopologyMode::CascadeRelay,
                per_stream_mbps: video,
                host_total_uplink_mbps: 2.0 * (video as f64 + audio_mbps) * overhead,
                recommended_fps: 60,
                recommended_resolution: if video >= 12 {
                    (2560, 1440)
                } else {
                    (1920, 1080)
                },
                protocol_overhead_ratio: overhead,
            }
        }
    }
}

/// Monotonic high-resolution timestamp helper in microseconds.
#[derive(Debug, Clone)]
pub struct MonotonicClock {
    origin: Instant,
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl MonotonicClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }

    /// Elapsed microseconds since clock creation (backed by QPC on Windows).
    pub fn now_us(&self) -> u64 {
        self.origin.elapsed().as_micros() as u64
    }
}

/// Per-frame timing sample in milliseconds.
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameSample {
    pub capture_ms: f64,
    pub convert_ms: f64,
    pub encode_ms: f64,
    pub decode_ms: f64,
    pub present_ms: f64,
    pub total_ms: f64,
    pub encoded_bytes: usize,
    pub is_keyframe: bool,
}

/// Percentile summary for a latency stage.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct LatencySummary {
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub mean_ms: f64,
}

/// Aggregated pipeline telemetry snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct StatsSnapshot {
    pub frames: u64,
    pub dropped_frames: u64,
    pub keyframes: u64,
    pub elapsed_s: f64,
    pub effective_fps: f64,
    pub avg_bitrate_mbps: f64,
    pub capture: LatencySummary,
    pub convert: LatencySummary,
    pub encode: LatencySummary,
    pub decode: LatencySummary,
    pub present: LatencySummary,
    pub total: LatencySummary,
}

/// Rolling pipeline statistics collector.
pub struct PipelineStats {
    window_cap: usize,
    samples: VecDeque<FrameSample>,
    started_at: Instant,
    total_frames: u64,
    dropped_frames: u64,
    keyframes: u64,
    total_bytes: u64,
}

impl PipelineStats {
    pub fn new(window_cap: usize) -> Self {
        Self {
            window_cap: window_cap.max(1),
            samples: VecDeque::with_capacity(window_cap.max(1)),
            started_at: Instant::now(),
            total_frames: 0,
            dropped_frames: 0,
            keyframes: 0,
            total_bytes: 0,
        }
    }

    pub fn record(&mut self, sample: FrameSample) {
        self.total_frames += 1;
        if sample.is_keyframe {
            self.keyframes += 1;
        }
        self.total_bytes += sample.encoded_bytes as u64;
        if self.samples.len() == self.window_cap {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    pub fn record_drop(&mut self) {
        self.dropped_frames += 1;
    }

    pub fn snapshot(&self) -> StatsSnapshot {
        let elapsed_s = self.started_at.elapsed().as_secs_f64().max(1e-6);
        let effective_fps = self.total_frames as f64 / elapsed_s;
        let avg_bitrate_mbps = (self.total_bytes as f64 * 8.0) / (elapsed_s * 1_000_000.0);

        StatsSnapshot {
            frames: self.total_frames,
            dropped_frames: self.dropped_frames,
            keyframes: self.keyframes,
            elapsed_s,
            effective_fps,
            avg_bitrate_mbps,
            capture: summarize(self.samples.iter().map(|s| s.capture_ms)),
            convert: summarize(self.samples.iter().map(|s| s.convert_ms)),
            encode: summarize(self.samples.iter().map(|s| s.encode_ms)),
            decode: summarize(self.samples.iter().map(|s| s.decode_ms)),
            present: summarize(self.samples.iter().map(|s| s.present_ms)),
            total: summarize(self.samples.iter().map(|s| s.total_ms)),
        }
    }
}

fn summarize(iter: impl Iterator<Item = f64>) -> LatencySummary {
    let mut vals: Vec<f64> = iter.collect();
    if vals.is_empty() {
        return LatencySummary::default();
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let n = vals.len();
    let sum: f64 = vals.iter().sum();
    let p50_idx = ((n - 1) as f64 * 0.50).round() as usize;
    let p95_idx = ((n - 1) as f64 * 0.95).round() as usize;
    LatencySummary {
        p50_ms: vals[p50_idx],
        p95_ms: vals[p95_idx],
        max_ms: vals[n - 1],
        mean_ms: sum / n as f64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadband_plan_for_44mbps_telecom() {
        let r1 = recommend_for_broadband(43.6, 1);
        assert_eq!(r1.topology, TopologyMode::DirectOneToOne);
        assert!((28..=32).contains(&r1.per_stream_mbps));

        let r2 = recommend_for_broadband(43.6, 2);
        assert_eq!(r2.topology, TopologyMode::StarOneToTwo);
        assert!((13..=16).contains(&r2.per_stream_mbps));

        let r4 = recommend_for_broadband(43.6, 4);
        assert_eq!(r4.topology, TopologyMode::CascadeRelay);
        assert!(r4.host_total_uplink_mbps <= 43.6);
    }

    #[test]
    fn stats_percentiles_are_accurate() {
        let mut st = PipelineStats::new(100);
        for i in 1..=20 {
            st.record(FrameSample {
                encode_ms: i as f64,
                total_ms: (i * 2) as f64,
                encoded_bytes: 1000,
                is_keyframe: i == 1,
                ..Default::default()
            });
        }
        let snap = st.snapshot();
        assert_eq!(snap.frames, 20);
        assert_eq!(snap.keyframes, 1);
        assert!(snap.encode.p50_ms >= 10.0 && snap.encode.p50_ms <= 11.0);
        assert!(snap.encode.p95_ms >= 19.0);
        assert_eq!(snap.encode.max_ms, 20.0);
    }
}
