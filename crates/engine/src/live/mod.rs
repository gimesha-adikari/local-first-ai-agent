//! Live leases own only native queues, a local loopback future and a resource
//! slot. They perform no inference, storage mutation or egress, so holding a
//! lease never reserves the engine's exclusive operation gate. Work that uses
//! those services, such as a voice turn or a screen question, enters through
//! its own gated and policy-checked entry point. Continuity remains in the
//! local store.
//!
//! One mutex orders lease changes and queue crossings. A dedicated executor
//! races the deadline and cancellation against the provider future. Provider
//! futures must be drop-cancellable and own their I/O, with no detached work.
//! Only the runtime emits lifecycle events and constructs receipts.

use std::{
    collections::VecDeque,
    future::Future,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use agent_core::{
    agent::{Lease, ScopeState},
    audio::microphone_labels,
    capability::{AUDIO_CAPTURE, LIVE_SCREEN_OBSERVE},
    classification::{Labels, SCREEN_IMAGE},
    inference::{Cancellation, ErrorCode, InferenceError},
    live::{
        ChannelBounds, LiveBytes, LiveErrorKind, LiveEvent, LiveInputChunk, LiveNegotiation,
        LivePhase, LiveProvenance, LiveReceipt, LiveRetention, LiveSessionId, LiveSessionKind,
        LiveSessionOffer, LiveSource, LiveStatus, LiveUsage, TerminalReason,
    },
};
use tokio::sync::Notify;

use crate::{
    Engine, OperationGuard,
    policy::{Denial, Policy, Session},
    visual::Observation,
};

const MAX_VOICE_LEASE: Duration = Duration::from_secs(600);
pub const MAX_SCREEN_LEASE: Duration = Duration::from_secs(600);
const HEALTH_INTERVAL: Duration = Duration::from_millis(25);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// One native approval, minted by the trusted host after an affirmative
/// interaction. The timestamp anchors the lease even if setup takes time.
/// No IPC value, provider event, Agent tool or standing permit can mint it.
///
/// ```compile_fail
/// use engine::live::UserGesture;
/// let gesture: UserGesture = serde_json::from_str(r#"{"confirmed":true}"#).unwrap();
/// ```
pub struct UserGesture(Instant);

impl UserGesture {
    pub fn confirmed() -> Self {
        Self(Instant::now())
    }
}

#[derive(Clone, Copy)]
pub struct LiveRequest {
    pub offer: LiveSessionOffer,
    pub source: LiveSource,
    pub lifetime: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveOpenError {
    InvalidOffer,
    Busy,
    Denied(Denial),
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputError {
    Closed,
    DisallowedSource,
    InvalidSize,
    Full,
}

/// The default governor holds one slot per workload. A trusted governor can
/// keep a control handle and request preemption before admitting other work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceSlot {
    VoiceInference,
    VisionInference,
}

#[derive(Default)]
pub(crate) struct Slots {
    voice: Arc<AtomicBool>,
    vision: Arc<AtomicBool>,
    /// At most one session talks to a cloud voice server.
    cloud_voice: Arc<AtomicBool>,
    /// Work that gives way to voice.
    yielding: Mutex<Vec<Weak<Yield>>>,
}

/// Work that is cancelled when the voice slot is claimed, for as long as this
/// is held.
pub(crate) struct Yield {
    work: Cancellation,
    to_voice: AtomicBool,
    /// The operation gate, while the work holds it on loan.
    gate: Mutex<Option<OperationGuard>>,
}

impl Yield {
    /// Whether voice is what cancelled it.
    pub(crate) fn to_voice(&self) -> bool {
        self.to_voice.load(Ordering::Acquire)
    }

    fn gate(&self) -> MutexGuard<'_, Option<OperationGuard>> {
        self.gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The operation gate held by work that gives way to voice. Dropping it frees
/// the gate, unless a voice turn has taken it over.
pub(crate) struct LentGate(Arc<Yield>);

impl Drop for LentGate {
    fn drop(&mut self) {
        self.0.gate().take();
    }
}

impl Slots {
    /// Whether voice is going on: a local voice turn, or a cloud voice
    /// session for as long as it is open.
    pub(crate) fn voice_held(&self) -> bool {
        self.voice.load(Ordering::Acquire) || self.cloud_voice_held()
    }

    pub(crate) fn cloud_voice_held(&self) -> bool {
        self.cloud_voice.load(Ordering::Acquire)
    }

    /// Whether a local voice turn is going on.
    pub(crate) fn local_voice_held(&self) -> bool {
        self.voice.load(Ordering::Acquire)
    }

    fn yielding(&self) -> MutexGuard<'_, Vec<Weak<Yield>>> {
        // Nothing under this lock can leave the list half written.
        self.yielding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Have `work` cancelled the moment voice starts. `None` while it is
    /// already going on.
    pub(crate) fn yield_to_voice(&self, work: Cancellation) -> Option<Arc<Yield>> {
        let mut yielding = self.yielding();
        if self.voice_held() {
            return None;
        }
        Some(Self::register(&mut yielding, work))
    }

    /// [`Slots::yield_to_voice`] for work that the local voice turn in hand is
    /// waiting for: that turn going on does not keep it from starting, and the
    /// next voice to start still cancels it. `None` during a cloud voice
    /// session.
    pub(crate) fn yield_during_turn(&self, work: Cancellation) -> Option<Arc<Yield>> {
        let mut yielding = self.yielding();
        if self.cloud_voice_held() {
            return None;
        }
        Some(Self::register(&mut yielding, work))
    }

    fn register(yielding: &mut Vec<Weak<Yield>>, work: Cancellation) -> Arc<Yield> {
        yielding.retain(|entry| entry.strong_count() > 0);
        let entry = Arc::new(Yield {
            work,
            to_voice: AtomicBool::new(false),
            gate: Mutex::new(None),
        });
        yielding.push(Arc::downgrade(&entry));
        entry
    }

    /// Cancel what gives way to voice. Only sets flags: voice never waits for
    /// the work to stop.
    fn give_way(yielding: &[Weak<Yield>]) {
        for entry in yielding.iter().filter_map(Weak::upgrade) {
            // Work already stopped for another reason keeps that reason.
            if !entry.work.is_cancelled() {
                entry.to_voice.store(true, Ordering::Release);
                entry.work.cancel();
            }
        }
    }

    /// Take the operation gate for work that gives way to voice. Refused once
    /// voice has stopped that work.
    pub(crate) fn lend_gate(
        &self,
        work: Arc<Yield>,
        reserve: impl FnOnce() -> Result<OperationGuard, InferenceError>,
    ) -> Result<LentGate, InferenceError> {
        // Held so that a voice turn cannot start between the two steps.
        let _yielding = self.yielding();
        if work.to_voice() {
            return Err(InferenceError::new(
                ErrorCode::Cancelled,
                "A voice turn started.",
            ));
        }
        *work.gate() = Some(reserve()?);
        Ok(LentGate(work))
    }

    /// The operation gate for a voice turn that is starting. Work that gives
    /// way to voice is cancelled, and hands the gate over if it holds it: the
    /// turn does not wait for that work to return, which may still be winding
    /// down beside it.
    pub(crate) fn gate_for_voice(
        &self,
        reserve: impl FnOnce() -> Result<OperationGuard, InferenceError>,
    ) -> Result<OperationGuard, InferenceError> {
        let yielding = self.yielding();
        let gate = reserve().or_else(|busy| {
            yielding
                .iter()
                .filter_map(Weak::upgrade)
                .find_map(|work| work.gate().take())
                .ok_or(busy)
        })?;
        Self::give_way(&yielding);
        Ok(gate)
    }

    fn claim_cloud_voice(&self) -> Result<Claim, LiveOpenError> {
        let claim = Claim::take(&self.cloud_voice)?;
        Self::give_way(&self.yielding());
        Ok(claim)
    }

    fn claim(&self, slot: ResourceSlot) -> Result<Claim, LiveOpenError> {
        let held = match slot {
            ResourceSlot::VoiceInference => &self.voice,
            ResourceSlot::VisionInference => &self.vision,
        };
        let claim = Claim::take(held)?;
        if matches!(slot, ResourceSlot::VoiceInference) {
            Self::give_way(&self.yielding());
        }
        Ok(claim)
    }
}

struct Claim(Arc<AtomicBool>);

impl Claim {
    fn take(held: &Arc<AtomicBool>) -> Result<Self, LiveOpenError> {
        held.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| LiveOpenError::Busy)?;
        Ok(Self(Arc::clone(held)))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// A stop-only handle for trusted source adapters and the resource governor.
///
/// ```compile_fail
/// use engine::live::{LiveControl, UserGesture};
/// fn renew_from_a_source(handle: LiveControl, gesture: UserGesture) {
///     handle.renew_screen(gesture, std::time::Duration::from_secs(1));
/// }
/// ```
#[derive(Clone)]
pub struct LiveControl(Arc<Shared>);

impl LiveControl {
    pub fn is_active(&self) -> bool {
        let mut state = self.0.lock();
        self.0.refresh(&mut state, Instant::now())
    }

    pub fn revoke(&self) -> bool {
        self.0.stop(TerminalReason::Revoked, None)
    }

    pub fn source_ended(&self) -> bool {
        self.0.stop(TerminalReason::SourceEnded, None)
    }

    pub fn idle_timeout(&self) -> bool {
        self.0.stop(TerminalReason::IdleTimeout, None)
    }

    pub fn resource_busy(&self) -> bool {
        self.0.stop(TerminalReason::ResourceBusy, None)
    }

    pub fn fail(&self) -> bool {
        self.0.stop(
            TerminalReason::ProviderError,
            Some(LiveErrorKind::ProviderFailed),
        )
    }

    pub fn cancel(&self) -> bool {
        self.0.stop(TerminalReason::Cancelled, None)
    }

    pub fn preempt(&self) -> bool {
        self.0.stop(TerminalReason::ResourcePreempted, None)
    }
}

/// Owner held by the trusted native host. Provider I/O has no reference to
/// this API or to a lease/gesture mint.
pub struct LiveSession(Arc<Shared>);

impl LiveSession {
    pub fn control(&self) -> LiveControl {
        LiveControl(Arc::clone(&self.0))
    }

    pub fn status(&self) -> LiveStatus {
        let mut state = self.0.lock();
        let now = Instant::now();
        self.0.refresh(&mut state, now);
        self.0.status(&state, now)
    }

    pub fn close(&self) -> bool {
        self.0.stop(TerminalReason::UserStopped, None)
    }

    pub fn renew_screen(&self, gesture: UserGesture, lifetime: Duration) -> Result<(), Denial> {
        let screen = self.0.negotiation.kind == LiveSessionKind::Screen;
        self.0.renew(
            screen,
            gesture,
            |gesture, now| deadline(gesture, lifetime, MAX_SCREEN_LEASE, now),
            |_| Ok(()),
        )
    }

    /// Stage 06-A admits synthetic inputs only. The portal grant is for
    /// observation, with no processing grant or frame consumer.
    pub fn try_send(&self, bytes: LiveBytes) -> Result<(), InputError> {
        let shared = &self.0;
        let mut state = shared.lock();
        let now = Instant::now();
        if !shared.refresh(&mut state, now) {
            return Err(InputError::Closed);
        }
        if shared.source != LiveSource::Synthetic {
            return Err(InputError::DisallowedSource);
        }
        let sequence = state.sequence;
        state.sequence += 1;
        let bounds = shared.negotiation.bounds;
        if bytes.as_slice().is_empty() || bytes.as_slice().len() > bounds.payload_bytes as usize {
            state.usage.input_gaps += 1;
            return Err(InputError::InvalidSize);
        }
        if state.input.len() >= bounds.input_groups as usize {
            state.usage.input_gaps += 1;
            return Err(InputError::Full);
        }
        state.input.push_back(LiveInputChunk {
            provenance: LiveProvenance {
                session_id: shared.id,
                kind: shared.negotiation.kind,
                source: shared.source,
                sequence,
                elapsed_ms: shared.elapsed(now),
            },
            bytes,
        });
        state.usage.accepted_input += 1;
        shared.input_ready.notify_one();
        Ok(())
    }

    /// Single consuming event stream. Closing purges both queues; the single
    /// terminal recorder bypasses output capacity and is consumed only once.
    pub async fn next_event(&self) -> Option<LiveEvent> {
        let shared = &self.0;
        loop {
            let changed = shared.output_ready.notified();
            {
                let mut state = shared.lock();
                let now = Instant::now();
                if shared.refresh(&mut state, now) {
                    if std::mem::take(&mut state.created_pending) {
                        return Some(LiveEvent::SessionCreated {
                            status: shared.status(&state, now),
                        });
                    }
                    if let Some(event) = state.output.pop_front() {
                        return Some(event);
                    }
                } else if let Some(receipt) = state.receipt {
                    return std::mem::take(&mut state.terminal_pending)
                        .then_some(LiveEvent::SessionClosed { receipt });
                }
            }
            changed.await;
        }
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.control().cancel();
    }
}

#[derive(Clone, Copy)]
struct End {
    reason: TerminalReason,
    provider_error: Option<LiveErrorKind>,
    at: Instant,
}

struct State {
    lease: Lease,
    gesture_at: Instant,
    observation: Option<Observation>,
    end: Option<End>,
    receipt: Option<LiveReceipt>,
    created_pending: bool,
    terminal_pending: bool,
    input: VecDeque<LiveInputChunk>,
    output: VecDeque<LiveEvent>,
    sequence: u64,
    usage: LiveUsage,
}

impl State {
    fn denial(&self) -> Denial {
        match self.end.map(|end| end.reason) {
            Some(TerminalReason::LeaseExpired) => Denial::Expired,
            Some(TerminalReason::Revoked) => Denial::Revoked,
            _ => Denial::Cancelled,
        }
    }
}

struct Shared {
    id: LiveSessionId,
    started: Instant,
    source: LiveSource,
    negotiation: LiveNegotiation,
    session: Session,
    policy: Arc<Policy>,
    /// The session's vision-inference slot, which a running job shares so
    /// that the slot outlives a session that ends under it.
    vision: Weak<Claim>,
    host_is_awake: Box<dyn Fn() -> bool + Send + Sync>,
    state: Mutex<State>,
    lease_changed: Notify,
    input_ready: Notify,
    output_ready: Notify,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Internal state and its trusted, nonblocking health check are
        // the only code under this lock. Providers never run under it.
        self.state.lock().expect("live session state")
    }

    fn elapsed(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.started).as_millis() as u64
    }

    fn observation_grant(&self, deadline: Instant) -> Result<Option<Observation>, Denial> {
        let (capability, purpose, labels) = match self.source {
            LiveSource::Synthetic => return Ok(None),
            LiveSource::PortalScreen => (
                LIVE_SCREEN_OBSERVE,
                "live-screen-observe",
                Labels::from_source(SCREEN_IMAGE),
            ),
            LiveSource::Microphone => (AUDIO_CAPTURE, "live-voice", microphone_labels()),
        };
        Observation::until(
            Arc::clone(&self.policy),
            self.session.clone(),
            capability,
            purpose,
            labels,
            deadline,
        )
        .map(Some)
    }

    /// Replace a running lease after a newer gesture. `until` bounds the new
    /// deadline and `extend` moves whatever else ends with the lease.
    fn renew(
        &self,
        renewable: bool,
        gesture: UserGesture,
        until: impl FnOnce(Instant, Instant) -> Result<Instant, Denial>,
        extend: impl FnOnce(Instant) -> Result<(), Denial>,
    ) -> Result<(), Denial> {
        let mut state = self.lock();
        let now = Instant::now();
        if !self.refresh(&mut state, now) {
            return Err(state.denial());
        }
        if !renewable || gesture.0 <= state.gesture_at {
            return Err(Denial::Scope);
        }
        let deadline = until(gesture.0, now)?;
        // Mint the replacement before touching the old lease. Refresh and
        // disconnect run under the same lock. Expired leases never renew.
        let observation = self.observation_grant(deadline)?;
        if !self.refresh(&mut state, Instant::now()) {
            return Err(state.denial());
        }
        extend(deadline)?;
        state.lease.revoke();
        state.lease = Lease::new(deadline);
        state.observation = observation;
        state.gesture_at = gesture.0;
        self.lease_changed.notify_one();
        Ok(())
    }

    /// Why the session ended and how long it ran.
    fn ended(&self) -> Option<(TerminalReason, Duration)> {
        self.lock()
            .end
            .map(|end| (end.reason, end.at.saturating_duration_since(self.started)))
    }

    fn status(&self, state: &State, now: Instant) -> LiveStatus {
        let phase = match (state.end, state.receipt) {
            (_, Some(receipt)) => LivePhase::Closed { receipt },
            (Some(end), _) => LivePhase::Closing { reason: end.reason },
            _ => LivePhase::Running,
        };
        LiveStatus {
            id: self.id,
            source: self.source,
            negotiation: self.negotiation,
            remaining_ms: if state.end.is_none() {
                state
                    .lease
                    .deadline()
                    .saturating_duration_since(now)
                    .as_millis() as u64
            } else {
                0
            },
            phase,
        }
    }

    fn refresh(&self, state: &mut State, now: Instant) -> bool {
        if state.end.is_some() {
            return false;
        }
        let reason = match state.lease.state(now) {
            ScopeState::Expired => TerminalReason::LeaseExpired,
            ScopeState::Revoked => TerminalReason::Revoked,
            ScopeState::Active if self.session.is_closed() || !(self.host_is_awake)() => {
                TerminalReason::Cancelled
            }
            ScopeState::Active
                if state
                    .observation
                    .as_ref()
                    .is_some_and(|grant| !grant.check()) =>
            {
                // The grant and the lease use the same deadline. A check
                // racing that deadline should preserve the expiry reason.
                if Instant::now() >= state.lease.deadline() {
                    TerminalReason::LeaseExpired
                } else {
                    TerminalReason::Revoked
                }
            }
            ScopeState::Active if Instant::now() >= state.lease.deadline() => {
                TerminalReason::LeaseExpired
            }
            ScopeState::Active => return true,
        };
        self.finish(state, reason, None, now);
        false
    }

    fn stop(&self, reason: TerminalReason, provider_error: Option<LiveErrorKind>) -> bool {
        let mut state = self.lock();
        let now = Instant::now();
        if !self.refresh(&mut state, now) {
            return false;
        }
        self.finish(&mut state, reason, provider_error, now);
        true
    }

    fn finish(
        &self,
        state: &mut State,
        reason: TerminalReason,
        provider_error: Option<LiveErrorKind>,
        at: Instant,
    ) {
        state.end = Some(End {
            reason,
            provider_error,
            at,
        });
        state.lease.revoke();
        self.session.close();
        self.session.cancellation().cancel();
        state.observation = None;
        state.usage.discarded_input += state.input.len() as u64;
        state.usage.discarded_output += state.output.len() as u64;
        state.input.clear();
        state.output.clear();
        state.created_pending = false;
        self.lease_changed.notify_one();
    }

    fn publish_closed(&self) {
        let mut state = self.lock();
        let end = state
            .end
            .expect("live session ended before provider teardown");
        state.receipt = Some(LiveReceipt {
            id: self.id,
            kind: self.negotiation.kind,
            source: self.source,
            reason: end.reason,
            elapsed_ms: self.elapsed(end.at),
            usage: state.usage,
            local_retention: LiveRetention::NativeMemoryForSession,
            provider_retention: LiveRetention::None,
            provider_error: end.provider_error,
        });
        state.terminal_pending = true;
        self.output_ready.notify_waiters();
    }

    async fn supervise(&self) {
        loop {
            let remaining = {
                let mut state = self.lock();
                let now = Instant::now();
                if !self.refresh(&mut state, now) {
                    return;
                }
                state.lease.deadline().saturating_duration_since(now)
            };
            tokio::select! {
                _ = self.lease_changed.notified() => {},
                _ = tokio::time::sleep(remaining.min(HEALTH_INTERVAL)) => {},
            }
        }
    }
}

fn deadline(
    gesture: Instant,
    requested: Duration,
    maximum: Duration,
    now: Instant,
) -> Result<Instant, Denial> {
    if requested.is_zero() || gesture > now {
        return Err(Denial::Scope);
    }
    gesture
        .checked_add(requested.min(maximum))
        .filter(|deadline| *deadline > now)
        .ok_or(Denial::Expired)
}

/// What a trusted adapter changes about how a session runs.
#[derive(Default)]
struct Launch {
    /// Replaces the longest lease of the session's kind.
    maximum: Option<Duration>,
    /// The provider future performs network I/O.
    io: bool,
    /// Runs after the provider future is dropped and before the session is
    /// published as closed.
    closed: Option<Closed>,
}

type Closed = Box<dyn FnOnce(LiveSessionId, TerminalReason, Duration) + Send>;

// I/O for the sealed, in-process provider. No grant, network or storage
// handle is available to the provider.
struct ProviderIo(Arc<Shared>);

impl ProviderIo {
    async fn input(&self) -> Option<LiveInputChunk> {
        loop {
            let ready = self.0.input_ready.notified();
            {
                let mut state = self.0.lock();
                if !self.0.refresh(&mut state, Instant::now()) {
                    return None;
                }
                if let Some(chunk) = state.input.pop_front() {
                    state.usage.delivered_to_loopback += 1;
                    return Some(chunk);
                }
            }
            ready.await;
        }
    }

    fn emit(&self, event: LiveEvent) {
        let mut state = self.0.lock();
        if !self.0.refresh(&mut state, Instant::now()) {
            return;
        }
        let (provenance, size) = match &event {
            LiveEvent::TranscriptPartial { provenance, text }
            | LiveEvent::TranscriptFinal { provenance, text }
            | LiveEvent::OutputText { provenance, text } => (Some(provenance), text.as_str().len()),
            LiveEvent::OutputAudio { provenance, bytes } => {
                (Some(provenance), bytes.as_slice().len())
            }
            LiveEvent::Interrupted | LiveEvent::Usage { .. } => (None, 0),
            _ => return,
        };
        if size > self.0.negotiation.bounds.payload_bytes as usize
            || provenance.is_some_and(|group| {
                self.0.source != LiveSource::Synthetic
                    || group.session_id != self.0.id
                    || group.kind != self.0.negotiation.kind
                    || group.source != self.0.source
                    || group.sequence >= state.sequence
            })
        {
            state.usage.discarded_output += 1;
            return;
        }
        // Provider-reported figures never enter the receipt or usage stream.
        let event = match event {
            LiveEvent::Usage { .. } => LiveEvent::Usage { usage: state.usage },
            other => other,
        };
        if state.output.len() >= self.0.negotiation.bounds.output_events as usize {
            state.usage.discarded_output += 1;
            return;
        }
        state.output.push_back(event);
        self.0.output_ready.notify_one();
    }
}

async fn loopback(io: ProviderIo) -> Result<(), LiveErrorKind> {
    while io.input().await.is_some() {
        io.emit(LiveEvent::Usage {
            usage: LiveUsage::default(),
        });
        tokio::task::yield_now().await;
    }
    Ok(())
}

impl Engine {
    /// Open the local foundation session. A PortalScreen source only holds
    /// an Observe grant. The native adapter owns portal consent and monitors.
    /// The trusted host liveness check must be nonblocking and must report
    /// failure if the source cannot safely continue after a system suspend.
    pub fn open_session(
        &self,
        request: LiveRequest,
        gesture: UserGesture,
        host_is_awake: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<LiveSession, LiveOpenError> {
        if request.source == LiveSource::Microphone {
            return Err(LiveOpenError::InvalidOffer);
        }
        self.start_live(request, gesture, host_is_awake, loopback)
    }

    /// Mint a microphone observation lease for the native voice host.
    /// Audio stays in the host. This lease owns supervision and policy only.
    pub fn open_voice_session(
        &self,
        gesture: UserGesture,
        lifetime: Duration,
        host_is_awake: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<LiveSession, LiveOpenError> {
        self.start_live(
            LiveRequest {
                offer: LiveSessionOffer {
                    kind: LiveSessionKind::Audio,
                    bounds: ChannelBounds::LOOPBACK,
                },
                source: LiveSource::Microphone,
                lifetime,
            },
            gesture,
            host_is_awake,
            |_| std::future::pending(),
        )
    }

    fn start_live<F>(
        &self,
        request: LiveRequest,
        gesture: UserGesture,
        host_is_awake: impl Fn() -> bool + Send + Sync + 'static,
        provider: impl FnOnce(ProviderIo) -> F + Send + 'static,
    ) -> Result<LiveSession, LiveOpenError>
    where
        F: Future<Output = Result<(), LiveErrorKind>>,
    {
        self.launch(request, gesture, host_is_awake, Launch::default(), provider)
    }

    fn launch<F>(
        &self,
        request: LiveRequest,
        gesture: UserGesture,
        host_is_awake: impl Fn() -> bool + Send + Sync + 'static,
        launch: Launch,
        provider: impl FnOnce(ProviderIo) -> F + Send + 'static,
    ) -> Result<LiveSession, LiveOpenError>
    where
        F: Future<Output = Result<(), LiveErrorKind>>,
    {
        let kind = request.offer.kind;
        if request.source == LiveSource::PortalScreen && kind != LiveSessionKind::Screen {
            return Err(LiveOpenError::InvalidOffer);
        }
        let negotiation = LiveNegotiation::negotiate(
            request.offer,
            LiveSessionOffer {
                kind,
                bounds: ChannelBounds::LOOPBACK,
            },
        )
        .map_err(|_| LiveOpenError::InvalidOffer)?;
        let (maximum, slot) = match kind {
            LiveSessionKind::Audio if request.source == LiveSource::Microphone => {
                (MAX_VOICE_LEASE, ResourceSlot::VoiceInference)
            }
            LiveSessionKind::Audio => {
                (crate::audio::MICROPHONE_LEASE, ResourceSlot::VoiceInference)
            }
            LiveSessionKind::Screen => (MAX_SCREEN_LEASE, ResourceSlot::VisionInference),
            LiveSessionKind::Camera => (
                crate::visual::CAMERA_AUTHORIZATION,
                ResourceSlot::VisionInference,
            ),
        };
        let started = Instant::now();
        let maximum = launch.maximum.unwrap_or(maximum);
        let deadline = deadline(gesture.0, request.lifetime, maximum, started)
            .map_err(LiveOpenError::Denied)?;
        let claim = if request.source == LiveSource::Microphone {
            None
        } else {
            Some(Arc::new(self.live_slots.claim(slot)?))
        };
        let vision = claim
            .as_ref()
            .filter(|_| slot == ResourceSlot::VisionInference)
            .map_or_else(Weak::new, Arc::downgrade);
        let shared = Arc::new(Shared {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            started,
            source: request.source,
            negotiation,
            session: Session::new(Cancellation::default()),
            policy: Arc::clone(&self.policy),
            vision,
            host_is_awake: Box::new(host_is_awake),
            state: Mutex::new(State {
                lease: Lease::new(deadline),
                gesture_at: gesture.0,
                observation: None,
                end: None,
                receipt: None,
                created_pending: true,
                terminal_pending: false,
                input: VecDeque::new(),
                output: VecDeque::new(),
                sequence: 0,
                usage: LiveUsage::default(),
            }),
            lease_changed: Notify::new(),
            input_ready: Notify::new(),
            output_ready: Notify::new(),
        });
        shared.lock().observation = shared
            .observation_grant(deadline)
            .map_err(LiveOpenError::Denied)?;
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        runtime.enable_time();
        if launch.io {
            // Name resolution is the only blocking work.
            runtime.enable_io().max_blocking_threads(2);
        }
        let runtime = runtime.build().map_err(|_| LiveOpenError::Unavailable)?;
        let closed = launch.closed;
        let worker = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("agent-live-session".into())
            .spawn(move || {
                runtime.block_on(async {
                    let mut run =
                        Box::pin(async { provider(ProviderIo(Arc::clone(&worker))).await });
                    let result = tokio::select! {
                        biased;
                        _ = worker.supervise() => None,
                        result = &mut run => Some(result),
                    };
                    match result {
                        Some(Ok(())) => {
                            worker.stop(TerminalReason::Completed, None);
                        }
                        Some(Err(error)) => {
                            worker.stop(TerminalReason::ProviderError, Some(error));
                        }
                        None => {}
                    }
                    drop(run);
                    if let (Some(closed), Some((reason, elapsed))) = (closed, worker.ended()) {
                        closed(worker.id, reason, elapsed);
                    }
                    drop(claim);
                    worker.publish_closed();
                });
            })
            .map_err(|_| LiveOpenError::Unavailable)?;
        Ok(LiveSession(shared))
    }
}

pub mod cloud;
mod screen_text;
pub mod vision;
pub mod voice;
pub mod watch;

#[cfg(test)]
mod tests;
