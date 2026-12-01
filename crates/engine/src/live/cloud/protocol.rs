//! The application's own events for a realtime voice server. Only
//! [`super::wire`] knows how a provider spells them.

use zeroize::Zeroizing;

/// Largest text delta accepted.
pub(super) const MAX_TEXT: usize = 64 * 1024;
/// Largest audio delta accepted, in bytes of PCM: about ten seconds.
pub(super) const MAX_AUDIO: usize = 512 * 1024;
/// Longest response identifier accepted.
pub(super) const MAX_ID: usize = 128;

pub(super) enum ClientEvent<'a> {
    /// PCM16 in both directions, server turn detection, audio and text out.
    Configure,
    /// 24 kHz PCM16.
    AppendAudio(&'a [i16]),
    ClearAudio,
    CancelResponse,
}

#[derive(Debug)]
pub(super) enum ServerEvent {
    SessionCreated,
    /// The server closed the person's turn.
    InputCommitted,
    ResponseStarted {
        id: Option<String>,
    },
    AudioDelta {
        id: Option<String>,
        samples: Zeroizing<Vec<i16>>,
    },
    TextDelta {
        id: Option<String>,
        text: Zeroizing<String>,
    },
    ResponseDone {
        id: Option<String>,
    },
    Error(ServerError),
    /// A type this application does not use. Ignored and counted.
    Unknown,
}

/// What an error event means. The server's own words are never kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ServerError {
    RateLimited,
    Authentication,
    /// A cancellation arrived after the response had ended.
    NothingToCancel,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WireError {
    Malformed,
    Oversized,
}
