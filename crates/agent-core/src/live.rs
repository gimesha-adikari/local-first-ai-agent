//! Typed live-session contracts. IPC uses the status and receipt metadata.
//! Native byte and text payloads are bounded, zeroed on drop, and deliberately
//! implement neither serde nor Debug. Event envelopes can be serialized with
//! an explicitly chosen payload representation.

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

pub const MAX_LIVE_PAYLOAD_BYTES: u32 = 1_048_576;
pub const MAX_LIVE_CHANNEL_ITEMS: u8 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveSessionKind {
    Audio,
    Screen,
    Camera,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveSource {
    Synthetic,
    PortalScreen,
    Microphone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChannelBounds {
    pub input_groups: u8,
    pub output_events: u8,
    pub payload_bytes: u32,
}

impl ChannelBounds {
    pub const LOOPBACK: Self = Self {
        input_groups: 4,
        output_events: 4,
        payload_bytes: 64 * 1024,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LiveSessionOffer {
    pub kind: LiveSessionKind,
    pub bounds: ChannelBounds,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NegotiationError {
    IncompatibleKind,
    EmptyChannel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveNegotiation {
    pub kind: LiveSessionKind,
    pub bounds: ChannelBounds,
}

impl LiveNegotiation {
    pub fn negotiate(
        requested: LiveSessionOffer,
        offered: LiveSessionOffer,
    ) -> Result<Self, NegotiationError> {
        if requested.kind != offered.kind {
            return Err(NegotiationError::IncompatibleKind);
        }
        let (request, offer) = (requested.bounds, offered.bounds);
        let bounds = ChannelBounds {
            input_groups: request
                .input_groups
                .min(offer.input_groups)
                .min(MAX_LIVE_CHANNEL_ITEMS),
            output_events: request
                .output_events
                .min(offer.output_events)
                .min(MAX_LIVE_CHANNEL_ITEMS),
            payload_bytes: request
                .payload_bytes
                .min(offer.payload_bytes)
                .min(MAX_LIVE_PAYLOAD_BYTES),
        };
        if bounds.input_groups == 0 || bounds.output_events == 0 || bounds.payload_bytes == 0 {
            return Err(NegotiationError::EmptyChannel);
        }
        Ok(Self {
            kind: requested.kind,
            bounds,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalReason {
    Completed,
    UserStopped,
    LeaseExpired,
    IdleTimeout,
    Revoked,
    SourceEnded,
    ProviderError,
    Cancelled,
    ResourcePreempted,
    ResourceBusy,
}

pub type LiveSessionId = u64;

/// Set by the engine at native ingress. Each chunk is one group. A missing
/// sequence number denotes a dropped group, including backpressure drops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveProvenance {
    pub session_id: LiveSessionId,
    pub kind: LiveSessionKind,
    pub source: LiveSource,
    pub sequence: u64,
    pub elapsed_ms: u64,
}

pub struct LiveBytes(Zeroizing<Vec<u8>>);

impl LiveBytes {
    pub fn new(bytes: &[u8]) -> Option<Self> {
        (bytes.len() <= MAX_LIVE_PAYLOAD_BYTES as usize)
            .then(|| Self(Zeroizing::new(bytes.to_vec())))
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

pub struct LiveText(Zeroizing<String>);

impl LiveText {
    pub fn new(text: &str) -> Option<Self> {
        (text.len() <= MAX_LIVE_PAYLOAD_BYTES as usize)
            .then(|| Self(Zeroizing::new(text.to_owned())))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveInputChunk<Bytes = LiveBytes> {
    pub provenance: LiveProvenance,
    pub bytes: Bytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveErrorKind {
    ProviderFailed,
    ProviderDisconnected,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum LiveEvent<Bytes = LiveBytes, Text = LiveText> {
    SessionCreated {
        status: LiveStatus,
    },
    SessionClosed {
        receipt: LiveReceipt,
    },
    InputChunk(LiveInputChunk<Bytes>),
    TranscriptPartial {
        provenance: LiveProvenance,
        text: Text,
    },
    TranscriptFinal {
        provenance: LiveProvenance,
        text: Text,
    },
    OutputAudio {
        provenance: LiveProvenance,
        bytes: Bytes,
    },
    OutputText {
        provenance: LiveProvenance,
        text: Text,
    },
    Interrupted,
    Error {
        kind: LiveErrorKind,
    },
    Usage {
        usage: LiveUsage,
    },
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveUsage {
    pub accepted_input: u64,
    pub input_gaps: u64,
    pub delivered_to_loopback: u64,
    pub discarded_input: u64,
    pub discarded_output: u64,
    pub transmitted_groups: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveRetention {
    None,
    NativeMemoryForSession,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveReceipt {
    pub id: LiveSessionId,
    pub kind: LiveSessionKind,
    pub source: LiveSource,
    pub reason: TerminalReason,
    pub elapsed_ms: u64,
    pub usage: LiveUsage,
    pub local_retention: LiveRetention,
    pub provider_retention: LiveRetention,
    pub provider_error: Option<LiveErrorKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum LivePhase {
    Running,
    Closing { reason: TerminalReason },
    Closed { receipt: LiveReceipt },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveStatus {
    pub id: LiveSessionId,
    pub source: LiveSource,
    pub negotiation: LiveNegotiation,
    pub remaining_ms: u64,
    pub phase: LivePhase,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiation_intersects_limits_and_rejects_incompatible_offers() {
        let offer = LiveSessionOffer {
            kind: LiveSessionKind::Screen,
            bounds: ChannelBounds::LOOPBACK,
        };
        let mut request = LiveSessionOffer {
            kind: offer.kind,
            bounds: ChannelBounds {
                input_groups: 255,
                output_events: 1,
                payload_bytes: u32::MAX,
            },
        };
        let expected = ChannelBounds {
            input_groups: 4,
            output_events: 1,
            payload_bytes: 65_536,
        };
        assert_eq!(
            LiveNegotiation::negotiate(request, offer).unwrap().bounds,
            expected
        );
        request.bounds.payload_bytes = 0;
        assert_eq!(
            LiveNegotiation::negotiate(request, offer),
            Err(NegotiationError::EmptyChannel)
        );
        request.kind = LiveSessionKind::Camera;
        assert_eq!(
            LiveNegotiation::negotiate(request, offer),
            Err(NegotiationError::IncompatibleKind)
        );
    }

    #[test]
    fn native_payloads_are_bounded_by_bytes() {
        assert!(LiveBytes::new(&vec![0; MAX_LIVE_PAYLOAD_BYTES as usize]).is_some());
        assert!(LiveBytes::new(&vec![0; MAX_LIVE_PAYLOAD_BYTES as usize + 1]).is_none());
        assert!(LiveText::new(&"é".repeat(MAX_LIVE_PAYLOAD_BYTES as usize / 2 + 1)).is_none());
    }
}
