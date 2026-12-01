//! Hybrid cloud voice (Stage 06-B1a): a live microphone session that streams
//! raw audio to an OpenAI-style realtime server the person chose.
//!
//! The host proposes settings, shows the [`CloudVoiceDisclosure`], and only
//! after an affirmative gesture turns the proposal into a grant that opens one
//! session. The session owns turn state and interruption; the host owns
//! capture and playback and must stop both when the session is not active.
//! Nothing here persists audio or text, and nothing falls back to local voice.
//!
//! The provider's message names live only in `wire.rs`, which is unverified
//! against any live provider.

mod audio;
mod config;
mod protocol;
mod provider;
mod state;
mod wire;

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use agent_core::{
    audio::microphone_labels,
    capability::{Locality, Retention},
    classification::Labels,
    intelligence::Transmission,
    live::{
        ChannelBounds, LiveRetention, LiveSessionKind, LiveSessionOffer, LiveSource, TerminalReason,
    },
    provider::ProviderRetention,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use zeroize::Zeroizing;

pub use self::config::{CloudVoiceConfig, CloudVoiceConfigError};
use self::{
    provider::{BoundaryLink, Link, Target, Timings, drive},
    state::State,
};
use super::{
    InputError, Launch, LiveControl, LiveOpenError, LiveRequest, LiveSession, NEXT_ID, UserGesture,
    deadline,
    voice::{IDLE_TIMEOUT, VoiceMode},
};
use crate::{
    Engine,
    credentials::{CredentialError, CredentialKey, CredentialStatus, Secret},
    network::{Destination, Endpoint, EndpointError, socket::CLOUD_VOICE_DESTINATION},
    policy::{Denial, GrantId},
};

/// A session's length unless the person chooses otherwise.
pub const DEFAULT_CAP: Duration = Duration::from_secs(10 * 60);
/// The longest the person may choose, and the longest one renewal adds.
pub const MAX_CAP: Duration = Duration::from_secs(30 * 60);
/// No renewal carries a session past this, counted from its start.
pub const MAX_SESSION: Duration = Duration::from_secs(60 * 60);
/// Largest piece of microphone audio taken at once: 100 ms at 48 kHz.
pub const MAX_INPUT: usize = 4800;
/// What a cloud voice session sends, as shown to the person.
pub const DATA_SENT: &str = "Raw microphone audio, which may include other people's voices";
/// Sample rate of reply audio, mono PCM16.
pub const OUTPUT_RATE: u32 = 24_000;
const CREDENTIAL_PROVIDER: &str = "cloud-voice";
const KEY_NAME: &str = "Cloud voice key";
const MAX_RECEIPTS: usize = 32;
const MAX_MODEL: usize = 128;

/// What the person set up. The model identifier has no default.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CloudVoiceSettings {
    /// The server's address, beginning `wss://`.
    pub url: String,
    pub model: String,
    /// What the person declares the server keeps. Unknown is refused.
    pub retention: ProviderRetention,
    pub mode: VoiceMode,
    pub cap_seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudVoiceSettingsError {
    Url,
    NotSecure,
    LocalAddress,
    Model,
    Cap,
    UnknownRetention,
}

impl CloudVoiceSettingsError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Url => {
                "Enter the server address, beginning wss://, without a query or user name."
            }
            Self::NotSecure => "Only an encrypted wss:// address can be used.",
            Self::LocalAddress => "The server must have a public internet address.",
            Self::Model => "Enter the model identifier: letters, digits and . _ : / - only.",
            Self::Cap => "Choose a session length of up to 30 minutes.",
            Self::UnknownRetention => "Declare what the server keeps before using it.",
        }
    }
}

/// A validated server address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudVoiceDestination(Destination);

impl CloudVoiceDestination {
    pub fn parse(url: &str) -> Result<Self, CloudVoiceSettingsError> {
        use CloudVoiceSettingsError as E;
        let url = url.trim();
        let rest = match url.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("wss") => rest,
            Some((scheme, _)) if scheme.eq_ignore_ascii_case("ws") => return Err(E::NotSecure),
            _ => return Err(E::Url),
        };
        let endpoint = Endpoint::parse(&format!("https://{rest}")).map_err(|_| E::Url)?;
        let destination = match Destination::new(
            CLOUD_VOICE_DESTINATION,
            endpoint.clone(),
            Locality::ThirdParty,
        ) {
            Ok(destination) => destination,
            // Tests run their server on this machine. No other build can.
            #[cfg(test)]
            Err(_)
                if endpoint.scope_for(Locality::SelfHosted)
                    == Ok(crate::network::NetworkScope::Loopback) =>
            {
                Destination::new(CLOUD_VOICE_DESTINATION, endpoint, Locality::SelfHosted)
                    .map_err(|_| E::Url)?
            }
            Err(EndpointError::InsecureRemote | EndpointError::PrivateName) => {
                return Err(E::LocalAddress);
            }
            Err(_) => return Err(E::Url),
        };
        Ok(Self(destination.with_credential(CREDENTIAL_PROVIDER)))
    }

    /// The host, with a port other than 443.
    pub fn host(&self) -> String {
        self.0.endpoint().authority()
    }

    pub fn url(&self) -> String {
        format!("wss://{}{}", self.host(), self.0.endpoint().base_path())
    }

    /// Where the key for this server is stored: bound to its exact origin.
    fn key(&self) -> CredentialKey {
        CredentialKey {
            provider: CREDENTIAL_PROVIDER.to_owned(),
            origin: self.0.endpoint().origin(),
        }
    }
}

/// Everything the person must see before allowing a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudVoiceDisclosure {
    pub destination: String,
    pub host: String,
    pub model: String,
    pub data: &'static str,
    pub retention_notice: String,
    pub cap_seconds: u64,
    pub max_total_seconds: u64,
    pub idle_seconds: u64,
}

fn retention_notice(host: &str, retention: ProviderRetention) -> String {
    let mut notice = match retention {
        ProviderRetention::None => {
            "You declared that this server keeps nothing. This app cannot check that."
        }
        _ => {
            "The server keeps what you send according to its provider's policy. This app cannot check or delete it."
        }
    }
    .to_owned();
    if host == "api.openai.com" {
        notice.push_str(" As documented on 2026-12-01, OpenAI keeps abuse-monitoring logs for up to 30 days by default, does not train on API data by default, and keeps nothing only for approved accounts.");
    }
    notice.push_str(" The provider may charge for this session.");
    notice
}

/// Validated settings and their disclosure, not yet allowed.
pub struct CloudVoiceProposal {
    destination: CloudVoiceDestination,
    retention: Retention,
    mode: VoiceMode,
    cap: Duration,
    disclosure: CloudVoiceDisclosure,
}

impl CloudVoiceProposal {
    pub fn disclosure(&self) -> &CloudVoiceDisclosure {
        &self.disclosure
    }

    /// Called only after the person saw this disclosure and accepted it.
    pub fn approve(self, gesture: UserGesture) -> CloudVoiceGrant {
        CloudVoiceGrant {
            proposal: self,
            gesture,
        }
    }
}

/// Permission for one session to send the disclosed data to the disclosed
/// server. It is consumed by opening it.
///
/// ```compile_fail
/// use engine::live::cloud::CloudVoiceGrant;
/// let grant: CloudVoiceGrant = serde_json::from_str("{}").unwrap();
/// ```
pub struct CloudVoiceGrant {
    proposal: CloudVoiceProposal,
    gesture: UserGesture,
}

/// Why a session ended. The strings are the application's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudVoiceError {
    MissingKey,
    KeyringLocked,
    KeyringUnavailable,
    Authentication,
    RateLimited,
    Refused,
    AddressRefused,
    Unreachable,
    Tls,
    TimedOut,
    Protocol,
    Oversized,
    Provider,
    Disconnected,
    ConsumerStalled,
    Denied,
}

impl CloudVoiceError {
    pub fn message(self) -> &'static str {
        match self {
            Self::MissingKey => "No key is stored for this server. Add one and start again.",
            Self::KeyringLocked => "The keyring is locked. Unlock it and start again.",
            Self::KeyringUnavailable => "Secure storage is unavailable, so no key can be read.",
            Self::Authentication => "The server refused the key.",
            Self::RateLimited => "The server is limiting requests. Try again later.",
            Self::Refused => "The server refused the session.",
            Self::AddressRefused => "The server's address is not a public internet address.",
            Self::Unreachable => "The server could not be reached.",
            Self::Tls => "A secure connection to the server could not be verified.",
            Self::TimedOut => "The server did not respond in time.",
            Self::Protocol => "The server sent something this app does not understand.",
            Self::Oversized => "The server sent a message that is too large.",
            Self::Provider => "The server reported an error.",
            Self::Disconnected => "The connection to the server was lost.",
            Self::ConsumerStalled => "The reply could not be played, so the session ended.",
            Self::Denied => "Permission for this session ended.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudVoicePhase {
    Connecting,
    Listening,
    Thinking,
    Speaking,
    Stopped,
}

/// What the cloud indicator shows. It is a different type from local voice
/// status so that neither can be mistaken for the other.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudVoiceStatus {
    pub id: u64,
    /// Always `cloud`.
    pub processing: &'static str,
    pub phase: CloudVoicePhase,
    /// Microphone audio is being sent now.
    pub sending: bool,
    pub remaining_ms: u64,
}

/// What became of a chunk of microphone audio.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CloudAudio {
    /// Queued to be sent.
    pub sent: bool,
    /// Speech interrupted the reply: stop playback now.
    pub interrupted: bool,
}

/// What the host receives, in order. Text and audio come from the server and
/// are untrusted.
pub enum CloudVoiceEvent {
    /// The server accepted the session.
    Connected,
    Text {
        generation: u64,
        text: Zeroizing<String>,
    },
    /// 24 kHz mono PCM16.
    Audio {
        generation: u64,
        samples: Zeroizing<Vec<i16>>,
    },
    /// All of this reply has arrived. Report when it has been played.
    ResponseFinished { generation: u64 },
    /// Stop playing this reply now.
    Interrupted { generation: u64 },
    /// The last event.
    Closed(Box<CloudVoiceReceipt>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudVoiceStop {
    UserStopped,
    LeaseCap,
    IdleTimeout,
    Revoked,
    Cancelled,
    SourceEnded,
    ProviderClosed,
    Error,
    /// The session never opened.
    NotOpened,
}

/// Metadata about one granted session, from system records only. It holds no
/// audio, text or key material, and is kept in memory.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudVoiceReceipt {
    pub id: u64,
    pub destination_host: String,
    pub model: String,
    pub start_reason: &'static str,
    pub stop_reason: CloudVoiceStop,
    pub error: Option<CloudVoiceError>,
    pub duration_ms: u64,
    /// The server accepted the session.
    pub connected: bool,
    /// Whether anything left this device: the upgrade request or later.
    pub transmission: Transmission,
    pub messages_sent: u64,
    pub bytes_sent: u64,
    pub messages_received: u64,
    pub bytes_received: u64,
    pub audio_sent_ms: u64,
    pub audio_received_ms: u64,
    /// Received and not played.
    pub audio_unplayed_ms: u64,
    pub turns: u64,
    pub interruptions: u64,
    pub input_gaps: u64,
    pub unknown_events: u64,
    pub renewals: u64,
    pub labels: Labels,
    pub authorization: Vec<GrantId>,
    pub local_retention: LiveRetention,
    /// As declared by the person.
    pub provider_retention: Retention,
    pub retention_notice: String,
}

/// The fixed part of a session's receipt.
#[derive(Clone)]
struct Subject {
    id: u64,
    host: String,
    model: String,
    retention: Retention,
    notice: String,
}

fn milliseconds(samples: u64) -> u64 {
    samples * 1000 / u64::from(OUTPUT_RATE)
}

impl Subject {
    fn receipt(
        &self,
        state: &State,
        stop_reason: CloudVoiceStop,
        duration: Duration,
    ) -> CloudVoiceReceipt {
        let counts = state.counts;
        let (transmission, authorization) = state.held.as_ref().map_or_else(
            || (Transmission::Unsent, Vec::new()),
            |held| {
                let transmission = held
                    .record
                    .lock()
                    .map_or(Transmission::Unknown, |record| record.transmission);
                (transmission, vec![held.process, held.share])
            },
        );
        CloudVoiceReceipt {
            id: self.id,
            destination_host: self.host.clone(),
            model: self.model.clone(),
            start_reason: "user_gesture",
            stop_reason,
            error: (stop_reason == CloudVoiceStop::Error)
                .then_some(state.error)
                .flatten(),
            duration_ms: duration.as_millis() as u64,
            connected: state.connected(),
            transmission,
            messages_sent: counts.messages_sent,
            bytes_sent: counts.bytes_sent,
            messages_received: counts.messages_received,
            bytes_received: counts.bytes_received,
            audio_sent_ms: milliseconds(counts.audio_sent),
            audio_received_ms: milliseconds(counts.audio_received),
            audio_unplayed_ms: milliseconds(counts.audio_unplayed),
            turns: counts.turns,
            interruptions: counts.interruptions,
            input_gaps: counts.input_gaps,
            unknown_events: counts.unknown_events,
            renewals: counts.renewals,
            labels: microphone_labels(),
            authorization,
            local_retention: LiveRetention::NativeMemoryForSession,
            provider_retention: self.retention,
            retention_notice: self.notice.clone(),
        }
    }
}

/// The latest receipts, oldest first.
#[derive(Default, Clone)]
pub(crate) struct Receipts(Arc<Mutex<VecDeque<CloudVoiceReceipt>>>);

impl Receipts {
    fn push(&self, receipt: CloudVoiceReceipt) {
        let mut receipts = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if receipts.len() == MAX_RECEIPTS {
            receipts.pop_front();
        }
        receipts.push_back(receipt);
    }

    fn all(&self) -> Vec<CloudVoiceReceipt> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }
}

/// Shared by the host's handle and the provider future. Its lock is never held
/// while taking the lease's lock.
pub(super) struct SessionShared {
    state: Mutex<State>,
    outbound: Notify,
    room: Notify,
    events: Notify,
}

impl SessionShared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("cloud voice state")
    }
}

/// The host's handle on one session. Dropping it ends the session.
pub struct CloudVoiceSession {
    live: LiveSession,
    shared: Arc<SessionShared>,
}

impl CloudVoiceSession {
    pub fn id(&self) -> u64 {
        self.live.0.id
    }

    pub fn status(&self) -> CloudVoiceStatus {
        let lease = self.live.status();
        let state = self.shared.lock();
        let ended = lease.remaining_ms == 0;
        CloudVoiceStatus {
            id: lease.id,
            processing: "cloud",
            phase: if ended {
                CloudVoicePhase::Stopped
            } else {
                state.phase()
            },
            sending: !ended && state.listens(),
            remaining_ms: lease.remaining_ms,
        }
    }

    /// A stop-only handle: revocation, a lost source and the like.
    pub fn control(&self) -> LiveControl {
        self.live.control()
    }

    /// The host is showing that cloud processing is on. No audio is accepted
    /// before this.
    pub fn confirm_indicator(&self) {
        self.shared.lock().confirm_indicator();
    }

    /// Whether the host should be copying microphone audio now.
    pub fn wants_audio(&self) -> bool {
        self.live.control().is_active() && self.shared.lock().listens()
    }

    /// Offer up to [`MAX_INPUT`] samples of 48 kHz mono capture. Audio offered
    /// while the session is not listening is ignored.
    pub fn send_audio(&self, samples: &[i16]) -> Result<CloudAudio, InputError> {
        if !self.live.control().is_active() {
            return Err(InputError::Closed);
        }
        if samples.is_empty() || samples.len() > MAX_INPUT {
            return Err(InputError::InvalidSize);
        }
        let heard = self.shared.lock().hear(samples, Instant::now());
        if heard.sent {
            self.shared.outbound.notify_one();
        }
        if heard.interrupted {
            self.shared.room.notify_one();
            self.shared.events.notify_one();
        }
        Ok(heard)
    }

    /// The next event, if one is waiting.
    pub fn try_event(&self) -> Option<CloudVoiceEvent> {
        let active = self.live.control().is_active();
        let mut state = self.shared.lock();
        if let Some(receipt) = &state.receipt {
            let receipt = receipt.clone();
            return std::mem::take(&mut state.receipt_pending)
                .then(|| CloudVoiceEvent::Closed(Box::new(receipt)));
        }
        if !active {
            return None;
        }
        let event = state.take_event();
        if event.is_some() {
            self.shared.room.notify_one();
        }
        event
    }

    /// Wait for the next event. `None` after [`CloudVoiceEvent::Closed`].
    /// There is one consumer.
    pub async fn next_event(&self) -> Option<CloudVoiceEvent> {
        loop {
            let changed = self.shared.events.notified();
            if let Some(event) = self.try_event() {
                return Some(event);
            }
            if self.shared.lock().receipt.is_some() {
                return None;
            }
            changed.await;
        }
    }

    /// Stop the current reply. Returns whether there was one.
    pub fn interrupt(&self) -> bool {
        if !self.live.control().is_active() {
            return false;
        }
        let interrupted = self.shared.lock().interrupt(false, Instant::now());
        if interrupted {
            self.shared.outbound.notify_one();
            self.shared.room.notify_one();
            self.shared.events.notify_one();
        }
        interrupted
    }

    /// Whether reply `generation` may still be queued for playback.
    pub fn is_current(&self, generation: u64) -> bool {
        self.live.control().is_active() && self.shared.lock().is_current(generation)
    }

    /// All of reply `generation` has been played.
    pub fn playback_drained(&self, generation: u64) {
        self.shared.lock().drained(generation, Instant::now());
        self.shared.outbound.notify_one();
    }

    /// Samples of reply audio the host took and will not play.
    pub fn playback_discarded(&self, samples: u64) {
        let mut state = self.shared.lock();
        if state.receipt.is_none() {
            state.counts.audio_unplayed += samples;
        }
    }

    /// Extend a connected session after another gesture: at most [`MAX_CAP`]
    /// from the gesture and never past [`MAX_SESSION`] from the start.
    pub fn renew(&self, gesture: UserGesture, lifetime: Duration) -> Result<(), Denial> {
        let held = {
            let state = self.shared.lock();
            state
                .held
                .as_ref()
                .filter(|_| state.connected())
                .map(|held| (Arc::clone(&held.operation), held.process, held.share))
        };
        let shared = &self.live.0;
        shared.renew(
            true,
            gesture,
            |gesture, now| renewed(shared.started, gesture, lifetime, now),
            |until| {
                let (operation, process, share) = held.as_ref().ok_or(Denial::Unavailable)?;
                shared.policy.extend(operation, *process, *share, until)
            },
        )?;
        self.shared.lock().counts.renewals += 1;
        Ok(())
    }

    /// The person stopped the session.
    pub fn stop(&self) -> bool {
        self.live.close()
    }

    /// Available once the session has fully closed.
    pub fn receipt(&self) -> Option<CloudVoiceReceipt> {
        self.shared.lock().receipt.clone()
    }
}

/// When a renewal of a session begun at `started` ends.
fn renewed(
    started: Instant,
    gesture: Instant,
    lifetime: Duration,
    now: Instant,
) -> Result<Instant, Denial> {
    let until = deadline(gesture, lifetime, MAX_CAP, now)?.min(started + MAX_SESSION);
    (until > now).then_some(until).ok_or(Denial::Expired)
}

/// A key operation on a server's stored credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudVoiceKeyError {
    Settings(CloudVoiceSettingsError),
    Storage(CredentialError),
}

impl CloudVoiceKeyError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Settings(error) => error.message(),
            Self::Storage(error) => error.message(),
        }
    }
}

fn credential_key(url: &str) -> Result<CredentialKey, CloudVoiceKeyError> {
    CloudVoiceDestination::parse(url)
        .map(|destination| destination.key())
        .map_err(CloudVoiceKeyError::Settings)
}

impl Engine {
    /// Validate settings and describe what allowing them would do. Nothing is
    /// read, registered or contacted.
    pub fn propose_cloud_voice(
        &self,
        settings: CloudVoiceSettings,
    ) -> Result<CloudVoiceProposal, CloudVoiceSettingsError> {
        use CloudVoiceSettingsError as E;
        let destination = CloudVoiceDestination::parse(&settings.url)?;
        let model = settings.model;
        if model.is_empty()
            || model.len() > MAX_MODEL
            || !model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        {
            return Err(E::Model);
        }
        let cap = Duration::from_secs(settings.cap_seconds);
        if cap.is_zero() || cap > MAX_CAP {
            return Err(E::Cap);
        }
        if settings.retention == ProviderRetention::Unknown {
            return Err(E::UnknownRetention);
        }
        let host = destination.host();
        let disclosure = CloudVoiceDisclosure {
            destination: destination.url(),
            retention_notice: retention_notice(&host, settings.retention),
            host,
            model,
            data: DATA_SENT,
            cap_seconds: cap.as_secs(),
            max_total_seconds: MAX_SESSION.as_secs(),
            idle_seconds: IDLE_TIMEOUT.as_secs(),
        };
        Ok(CloudVoiceProposal {
            destination,
            retention: settings.retention.retention(),
            mode: settings.mode,
            cap,
            disclosure,
        })
    }

    /// Open the one session a grant allows. The key is read and the server is
    /// contacted on the session's own thread; failures end the session with a
    /// receipt. `host_is_awake` is as for [`Engine::open_session`].
    pub fn open_cloud_voice(
        &self,
        grant: CloudVoiceGrant,
        host_is_awake: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<CloudVoiceSession, LiveOpenError> {
        let link = BoundaryLink(Arc::clone(&self.boundary));
        self.open_cloud_voice_over(grant, host_is_awake, link, Timings::default())
    }

    fn open_cloud_voice_over(
        &self,
        grant: CloudVoiceGrant,
        host_is_awake: impl Fn() -> bool + Send + Sync + 'static,
        link: impl Link,
        timings: Timings,
    ) -> Result<CloudVoiceSession, LiveOpenError> {
        let CloudVoiceGrant { proposal, gesture } = grant;
        let mut subject = Subject {
            id: 0,
            host: proposal.disclosure.host.clone(),
            model: proposal.disclosure.model.clone(),
            retention: proposal.retention,
            notice: proposal.disclosure.retention_notice.clone(),
        };
        let shared = Arc::new(SessionShared {
            state: Mutex::new(State::new(proposal.mode, Instant::now())),
            outbound: Notify::new(),
            room: Notify::new(),
            events: Notify::new(),
        });
        let opened = self.start_cloud_voice(
            proposal,
            gesture,
            host_is_awake,
            link,
            timings,
            subject.clone(),
            Arc::clone(&shared),
        );
        if opened.is_err() {
            subject.id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.cloud_voice_receipts.push(subject.receipt(
                &shared.lock(),
                CloudVoiceStop::NotOpened,
                Duration::ZERO,
            ));
        }
        opened.map(|live| CloudVoiceSession { live, shared })
    }

    #[allow(clippy::too_many_arguments)]
    fn start_cloud_voice(
        &self,
        proposal: CloudVoiceProposal,
        gesture: UserGesture,
        host_is_awake: impl Fn() -> bool + Send + Sync + 'static,
        link: impl Link,
        timings: Timings,
        mut subject: Subject,
        shared: Arc<SessionShared>,
    ) -> Result<LiveSession, LiveOpenError> {
        let claim = self.live_slots.claim_cloud_voice()?;
        let destination = proposal.destination.0;
        // Registered for this session only, while it holds the one slot.
        self.policy
            .register_destination(destination.clone())
            .map_err(LiveOpenError::Denied)?;
        let registration = Registration(Arc::clone(&self.policy));
        let target = Target {
            destination,
            model: subject.model.clone(),
            retention: proposal.retention,
        };
        let receipts = self.cloud_voice_receipts.clone();
        let closing = Arc::clone(&shared);
        let closed = Box::new(move |id, reason: TerminalReason, elapsed: Duration| {
            let stop = match reason {
                TerminalReason::UserStopped => CloudVoiceStop::UserStopped,
                TerminalReason::LeaseExpired => CloudVoiceStop::LeaseCap,
                TerminalReason::IdleTimeout => CloudVoiceStop::IdleTimeout,
                TerminalReason::Revoked => CloudVoiceStop::Revoked,
                TerminalReason::SourceEnded => CloudVoiceStop::SourceEnded,
                TerminalReason::Completed => CloudVoiceStop::ProviderClosed,
                TerminalReason::ProviderError => CloudVoiceStop::Error,
                TerminalReason::Cancelled
                | TerminalReason::ResourcePreempted
                | TerminalReason::ResourceBusy => CloudVoiceStop::Cancelled,
            };
            let mut state = closing.lock();
            state.close();
            subject.id = id;
            let receipt = subject.receipt(&state, stop, elapsed);
            receipts.push(receipt.clone());
            // Freed before the receipt can be seen, so that seeing it means a
            // new session can start.
            drop(registration);
            drop(claim);
            state.receipt = Some(receipt);
            state.receipt_pending = true;
            drop(state);
            closing.events.notify_one();
        });
        let provider = Arc::clone(&shared);
        let live = self.launch(
            LiveRequest {
                offer: LiveSessionOffer {
                    kind: LiveSessionKind::Audio,
                    bounds: ChannelBounds::LOOPBACK,
                },
                source: LiveSource::Microphone,
                lifetime: proposal.cap,
            },
            gesture,
            host_is_awake,
            Launch {
                maximum: Some(MAX_CAP),
                io: true,
                closed: Some(closed),
            },
            move |io| drive(io, link, provider, target, timings),
        )?;
        Ok(live)
    }

    /// The latest session receipts, oldest first.
    pub fn cloud_voice_receipts(&self) -> Vec<CloudVoiceReceipt> {
        self.cloud_voice_receipts.all()
    }

    /// Whether a key is stored for the server at `url`.
    pub async fn cloud_voice_key_status(
        &self,
        url: &str,
    ) -> Result<CredentialStatus, CloudVoiceKeyError> {
        let key = credential_key(url)?;
        self.credentials
            .status(&key)
            .await
            .map_err(CloudVoiceKeyError::Storage)
    }

    /// Save the person's key in secure storage, bound to this server.
    pub async fn store_cloud_voice_key(
        &self,
        url: &str,
        secret: Secret,
    ) -> Result<(), CloudVoiceKeyError> {
        let key = credential_key(url)?;
        self.credentials
            .store(&key, KEY_NAME, secret)
            .await
            .map_err(CloudVoiceKeyError::Storage)
    }

    pub async fn delete_cloud_voice_key(&self, url: &str) -> Result<(), CloudVoiceKeyError> {
        let key = credential_key(url)?;
        self.credentials
            .delete(&key)
            .await
            .map_err(CloudVoiceKeyError::Storage)
    }
}

/// Removes the session's destination when the session is gone.
struct Registration(Arc<crate::policy::Policy>);

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = self.0.unregister_destination(CLOUD_VOICE_DESTINATION);
    }
}

#[cfg(test)]
mod tests;
