//! Phase 1B / Phase 3 WebRTC transport and cascade relay contracts.
//!
//! Planned implementation:
//! - `str0m` sans-IO WebRTC stack (ICE, STUN, TURN, SRTP, NACK, TWCC, BWE).
//! - IPv6-first candidate preference with physical NIC binding to bypass proxy TUNs.
//! - Rate-paced packet emission to eliminate IDR bursts on 50 Mbps uplinks.
//! - Two-branch cascade relay (depth <= 2, max 1 downstream per viewer) for 1v3..5.

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("transport backend not yet wired (Phase 1B)")]
    NotImplemented,
}

/// Encoded video frame metadata handed to the packetizer / transport.
#[derive(Debug, Clone)]
pub struct EncodedVideoUnit {
    pub pts_us: u64,
    pub is_keyframe: bool,
    pub data: Vec<u8>,
}

/// Constraints for zero-cost 1v3..5 cascade relaying.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct CascadeRelayConfig {
    /// Maximum number of direct branches from the host.
    pub max_host_branches: usize,
    /// Maximum number of downstream peers a single viewer relay may serve.
    pub max_downstream_per_relay: usize,
    /// Maximum hop depth from host (2 means host -> relay -> leaf).
    pub max_depth: usize,
    /// Local packet buffer duration for serving NACK retransmissions without hitting host.
    pub nack_cache_ms: u32,
}

impl Default for CascadeRelayConfig {
    fn default() -> Self {
        Self {
            max_host_branches: 2,
            max_downstream_per_relay: 1,
            max_depth: 2,
            nack_cache_ms: 200,
        }
    }
}

/// Maximum safe viewers reachable within `max_host_branches`, `max_downstream_per_relay`, and `max_depth`.
pub fn max_cascade_viewers(cfg: CascadeRelayConfig) -> usize {
    if cfg.max_depth == 0 || cfg.max_host_branches == 0 {
        return 0;
    }
    let mut total = cfg.max_host_branches;
    let mut frontier = cfg.max_host_branches;
    for _hop in 2..=cfg.max_depth {
        frontier *= cfg.max_downstream_per_relay;
        total += frontier;
    }
    total
}

/// Abstract packet transport trait implemented by `str0m` in Phase 1B.
pub trait PacketTransport: Send {
    fn send_video(&mut self, unit: &EncodedVideoUnit) -> Result<(), TransportError>;
    fn request_keyframe(&mut self) -> Result<(), TransportError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_two_branch_cascade_serves_four_viewers() {
        let cfg = CascadeRelayConfig::default();
        assert_eq!(max_cascade_viewers(cfg), 4);
    }
}
