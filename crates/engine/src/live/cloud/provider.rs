//! The provider future of a cloud voice session: it owns the socket, and is
//! dropped by the live runtime the moment the lease ends.

use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use agent_core::{
    audio::microphone_labels,
    capability::{CLOUD_VOICE, Retention},
    intelligence::EgressRecord,
    live::{LiveErrorKind, TerminalReason},
};

use super::{
    CloudVoiceError, SessionShared,
    protocol::{ClientEvent, ServerError, ServerEvent, WireError},
    state::{Held, MAX_PIECE, Outbound},
    wire,
};
use crate::{
    credentials::CredentialError,
    live::{LiveControl, ProviderIo, Shared},
    network::{
        Destination, Failure, NetworkBoundary,
        socket::{Incoming, SocketFailure, SocketReceiver, SocketRequest, SocketSender},
    },
    policy::{CLOUD_VOICE_PURPOSE, Denial, GrantId, Permission},
};

/// One granted socket, ready to be opened.
pub(super) struct Ticket {
    pub request: SocketRequest,
    pub process: GrantId,
    pub share: GrantId,
    pub record: Arc<Mutex<EgressRecord>>,
}

pub(super) trait LinkSender {
    async fn text(&mut self, message: &str) -> Result<(), Failure>;
    async fn ping(&mut self) -> Result<(), Failure>;
    async fn pong(&mut self, payload: &[u8]) -> Result<(), Failure>;
    /// Try once to say goodbye, without waiting.
    fn close_now(&mut self);
}

pub(super) trait LinkReceiver {
    async fn receive(&mut self) -> Result<Incoming, Failure>;
}

/// The transport of a session. The application has one: the network boundary.
/// Tests substitute a scripted server.
pub(super) trait Link: Send + 'static {
    type Sender: LinkSender;
    type Receiver: LinkReceiver;

    fn connect(
        self,
        ticket: Ticket,
    ) -> impl Future<Output = Result<(Self::Sender, Self::Receiver), SocketFailure>>;
}

pub(super) struct BoundaryLink(pub Arc<NetworkBoundary>);

impl Link for BoundaryLink {
    type Sender = SocketSender;
    type Receiver = SocketReceiver;

    async fn connect(
        self,
        ticket: Ticket,
    ) -> Result<(SocketSender, SocketReceiver), SocketFailure> {
        self.0
            .open_socket(ticket.request, ticket.process, ticket.share, ticket.record)
            .await
    }
}

impl LinkSender for SocketSender {
    async fn text(&mut self, message: &str) -> Result<(), Failure> {
        SocketSender::text(self, message).await
    }

    async fn ping(&mut self) -> Result<(), Failure> {
        SocketSender::ping(self).await
    }

    async fn pong(&mut self, payload: &[u8]) -> Result<(), Failure> {
        SocketSender::pong(self, payload).await
    }

    fn close_now(&mut self) {
        SocketSender::close_now(self);
    }
}

impl LinkReceiver for SocketReceiver {
    async fn receive(&mut self) -> Result<Incoming, Failure> {
        SocketReceiver::receive(self).await
    }
}

/// Time bounds, apart from those of the socket itself.
#[derive(Clone, Copy)]
pub(super) struct Timings {
    /// From the upgrade to the server saying the session exists.
    pub created: Duration,
    pub ping: Duration,
    /// Silence from the server.
    pub silence: Duration,
    /// A full event queue.
    pub stall: Duration,
    /// How often grants and idleness are checked.
    pub tick: Duration,
    /// Added to the clock for the idle check, so that tests need not wait.
    pub idle_skew: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            created: Duration::from_secs(10),
            ping: Duration::from_secs(15),
            silence: Duration::from_secs(45),
            stall: Duration::from_secs(30),
            tick: Duration::from_millis(25),
            idle_skew: Duration::ZERO,
        }
    }
}

impl Timings {
    #[cfg(test)]
    pub(super) fn idle_after(idle: Duration) -> Self {
        Self {
            idle_skew: crate::live::voice::IDLE_TIMEOUT - idle,
            ..Self::default()
        }
    }
}

/// Where a session connects and what it asks for.
pub(super) struct Target {
    pub destination: Destination,
    pub model: String,
    pub retention: Retention,
}

/// Why the provider future gave up. A revocation has already ended the lease
/// by the time this is returned.
struct Fault(CloudVoiceError);

struct Context {
    live: Arc<Shared>,
    session: Arc<SessionShared>,
    timings: Timings,
}

impl Context {
    fn control(&self) -> LiveControl {
        LiveControl(Arc::clone(&self.live))
    }

    fn denied(&self, denial: Denial) -> Fault {
        if denial == Denial::Revoked {
            self.control().revoke();
        }
        Fault(CloudVoiceError::Denied)
    }

    fn failure(&self, failure: Failure) -> Fault {
        use CloudVoiceError as E;
        Fault(match failure {
            Failure::Denied(denial) => return self.denied(denial),
            Failure::Cancelled => E::Denied,
            Failure::Credential(CredentialError::Missing) => E::MissingKey,
            Failure::Credential(CredentialError::Locked) => E::KeyringLocked,
            Failure::Credential(CredentialError::Invalid) => E::MissingKey,
            Failure::Credential(_) => E::KeyringUnavailable,
            Failure::Resolve | Failure::Connect => E::Unreachable,
            Failure::Address => E::AddressRefused,
            Failure::Tls => E::Tls,
            Failure::TimedOut => E::TimedOut,
            Failure::TooLarge => E::Oversized,
            Failure::Protocol => E::Protocol,
            Failure::Redirect { .. } => E::Refused,
            Failure::Io | Failure::Stopped => E::Disconnected,
        })
    }

    fn socket(&self, failure: SocketFailure) -> Fault {
        match failure {
            SocketFailure::Network(failure) => self.failure(failure),
            SocketFailure::Status(401 | 403) => Fault(CloudVoiceError::Authentication),
            SocketFailure::Status(429) => Fault(CloudVoiceError::RateLimited),
            SocketFailure::Status(_) => Fault(CloudVoiceError::Refused),
        }
    }

    /// The next event from the server, answering pings. `None` once the
    /// server closed the socket.
    async fn next(&self, receiver: &mut impl LinkReceiver) -> Result<Option<ServerEvent>, Fault> {
        loop {
            // A server that never pauses must not keep the lease from being
            // checked.
            tokio::task::yield_now().await;
            let item = tokio::time::timeout(self.timings.silence, receiver.receive())
                .await
                .map_err(|_| Fault(CloudVoiceError::TimedOut))?
                .map_err(|failure| self.failure(failure))?;
            match item {
                Incoming::Pong => {}
                Incoming::Ping(payload) => {
                    self.session.lock().pong(payload);
                    self.session.outbound.notify_one();
                }
                Incoming::Close => return Ok(None),
                Incoming::Message(message) => {
                    {
                        let mut state = self.session.lock();
                        state.counts.messages_received += 1;
                        state.counts.bytes_received += message.len() as u64;
                    }
                    return match wire::decode(&message) {
                        Ok(ServerEvent::Error(error)) => match error {
                            ServerError::NothingToCancel => continue,
                            ServerError::RateLimited => Err(Fault(CloudVoiceError::RateLimited)),
                            ServerError::Authentication => {
                                Err(Fault(CloudVoiceError::Authentication))
                            }
                            ServerError::Other => Err(Fault(CloudVoiceError::Provider)),
                        },
                        Ok(event) => Ok(Some(event)),
                        Err(WireError::Malformed) => Err(Fault(CloudVoiceError::Protocol)),
                        Err(WireError::Oversized) => Err(Fault(CloudVoiceError::Oversized)),
                    };
                }
            }
        }
    }

    /// Wait until the host has taken enough events.
    async fn room(&self) -> Result<(), Fault> {
        let deadline = tokio::time::Instant::now() + self.timings.stall;
        loop {
            let taken = self.session.room.notified();
            if self.session.lock().has_room() {
                return Ok(());
            }
            tokio::time::timeout_at(deadline, taken)
                .await
                .map_err(|_| Fault(CloudVoiceError::ConsumerStalled))?;
        }
    }

    fn apply(&self, event: ServerEvent) {
        self.session.lock().server(event, Instant::now());
        self.session.events.notify_one();
        self.session.outbound.notify_one();
    }

    async fn read(&self, receiver: &mut impl LinkReceiver) -> Result<(), Fault> {
        while let Some(event) = self.next(receiver).await? {
            match event {
                ServerEvent::AudioDelta { id, samples } => {
                    for piece in samples.chunks(MAX_PIECE) {
                        self.room().await?;
                        self.apply(ServerEvent::AudioDelta {
                            id: id.clone(),
                            samples: zeroize::Zeroizing::new(piece.to_vec()),
                        });
                    }
                }
                event @ (ServerEvent::TextDelta { .. } | ServerEvent::ResponseDone { .. }) => {
                    self.room().await?;
                    self.apply(event);
                }
                event => self.apply(event),
            }
        }
        Ok(())
    }

    /// Every write after the upgrade. A frame is never abandoned except when
    /// the whole session is torn down.
    async fn write(&self, sender: &mut impl LinkSender) -> Result<(), Fault> {
        let first = tokio::time::Instant::now() + self.timings.ping;
        let mut ping = tokio::time::interval_at(first, self.timings.ping);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let next = self.session.lock().take_outbound();
            let Some(item) = next else {
                tokio::select! {
                    _ = self.session.outbound.notified() => {}
                    _ = ping.tick() => {
                        sender.ping().await.map_err(|failure| self.failure(failure))?;
                    }
                }
                continue;
            };
            let (message, samples) = match &item {
                Outbound::Pong(payload) => {
                    sender
                        .pong(payload)
                        .await
                        .map_err(|failure| self.failure(failure))?;
                    continue;
                }
                Outbound::Audio(audio) => (
                    wire::encode(&ClientEvent::AppendAudio(audio)),
                    audio.len() as u64,
                ),
                Outbound::ClearAudio => (wire::encode(&ClientEvent::ClearAudio), 0),
                Outbound::Cancel => (wire::encode(&ClientEvent::CancelResponse), 0),
            };
            self.send(sender, &message, samples).await?;
        }
    }

    async fn send(
        &self,
        sender: &mut impl LinkSender,
        message: &str,
        samples: u64,
    ) -> Result<(), Fault> {
        sender
            .text(message)
            .await
            .map_err(|failure| self.failure(failure))?;
        let mut state = self.session.lock();
        state.counts.messages_sent += 1;
        state.counts.bytes_sent += message.len() as u64;
        state.counts.audio_sent += samples;
        Ok(())
    }

    /// End the session when nobody speaks, or a grant ends under it.
    async fn watch(&self) -> Result<(), Fault> {
        loop {
            tokio::time::sleep(self.timings.tick).await;
            let (idle, denial) = {
                let state = self.session.lock();
                let denial = state.held.as_ref().and_then(|held| {
                    self.live
                        .policy
                        .accept_response(&held.operation, held.process, held.share)
                        .err()
                });
                (state.idle(Instant::now() + self.timings.idle_skew), denial)
            };
            if let Some(denial) = denial {
                return Err(self.denied(denial));
            }
            if idle {
                self.control().idle_timeout();
                // The runtime drops this future.
                return std::future::pending().await;
            }
        }
    }

    /// Mint the socket's grants, for as long as the lease runs.
    fn ticket(&self, target: &Target) -> Result<Ticket, Fault> {
        let deadline = self.live.lock().lease.deadline();
        let request = SocketRequest::new(
            &self.live.session,
            CLOUD_VOICE,
            CLOUD_VOICE_PURPOSE,
            microphone_labels(),
            target.destination.clone(),
            target.retention,
            wire::target(&target.model),
        );
        let grant = |permission| {
            self.live
                .policy
                .grant(permission, request.operation(), deadline)
                .map_err(|denial| self.denied(denial))
        };
        let (process, share) = (grant(Permission::Process)?, grant(Permission::Share)?);
        let record = Arc::new(Mutex::new(request.record()));
        self.session.lock().held = Some(Held {
            operation: Arc::clone(request.operation()),
            process,
            share,
            record: Arc::clone(&record),
        });
        Ok(Ticket {
            request,
            process,
            share,
            record,
        })
    }

    async fn run(&self, link: impl Link, target: &Target) -> Result<(), Fault> {
        let ticket = self.ticket(target)?;
        let (sender, mut receiver) = link
            .connect(ticket)
            .await
            .map_err(|failure| self.socket(failure))?;
        let mut sender = Closing {
            sender,
            live: &self.live,
        };
        let created = async {
            loop {
                match self.next(&mut receiver).await? {
                    Some(ServerEvent::SessionCreated) => return Ok(true),
                    Some(event @ ServerEvent::Unknown) => self.apply(event),
                    Some(_) => return Err(Fault(CloudVoiceError::Protocol)),
                    None => return Ok(false),
                }
            }
        };
        if !tokio::time::timeout(self.timings.created, created)
            .await
            .map_err(|_| Fault(CloudVoiceError::TimedOut))??
        {
            return Ok(());
        }
        self.send(
            &mut sender.sender,
            &wire::encode(&ClientEvent::Configure),
            0,
        )
        .await?;
        self.session.lock().connect(Instant::now());
        self.session.events.notify_one();
        tokio::select! {
            result = self.read(&mut receiver) => result,
            result = self.write(&mut sender.sender) => result,
            result = self.watch() => result,
        }
    }
}

/// Says goodbye when the socket is dropped for any end that is not a
/// withdrawal of permission.
struct Closing<'a, S: LinkSender> {
    sender: S,
    live: &'a Shared,
}

impl<S: LinkSender> Drop for Closing<'_, S> {
    fn drop(&mut self) {
        // A read lock only: the state is not refreshed here.
        let reason = self.live.lock().end.map(|end| end.reason);
        if !matches!(
            reason,
            Some(
                TerminalReason::Revoked
                    | TerminalReason::Cancelled
                    | TerminalReason::SourceEnded
                    | TerminalReason::ResourcePreempted
            )
        ) {
            self.sender.close_now();
        }
    }
}

pub(super) async fn drive(
    io: ProviderIo,
    link: impl Link,
    session: Arc<SessionShared>,
    target: Target,
    timings: Timings,
) -> Result<(), LiveErrorKind> {
    let context = Context {
        live: io.0,
        session,
        timings,
    };
    context.run(link, &target).await.map_err(|Fault(error)| {
        context.session.lock().error = Some(error);
        if error == CloudVoiceError::Disconnected {
            LiveErrorKind::ProviderDisconnected
        } else {
            LiveErrorKind::ProviderFailed
        }
    })
}
