//! The boundary's WebSocket, for live sessions. It is TLS only: no build has a
//! plaintext path. It connects like an HTTP request (policy admission,
//! credential, checked addresses, fresh handshake, no proxy, redirect or
//! retry). The sharing grant is consumed before the upgrade request's first
//! byte, and every later frame is written under the same lock as revocation.
//! The caller owns both halves on its own runtime; dropping them closes the
//! connection. Nothing is spawned.

use std::{
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Waker},
};

use agent_core::{
    capability::{CapabilityId, Retention},
    classification::Labels,
    intelligence::{EgressRecord, Transmission},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use zeroize::Zeroizing;

pub(crate) use super::frame::Incoming;
use super::{
    Destination, Failure, Limits, NetworkBoundary, RequestBinding, Scheme,
    frame::{self, Decoder},
    http::USER_AGENT,
    transport::{self, Counted, Io},
};
use crate::{
    credentials::{CredentialError, Secret},
    policy::{Connectivity, GrantId, Operation, Policy, Session},
};

/// The one destination a cloud voice session may use. The trusted session
/// code registers the person's server under it for the session.
pub(crate) const CLOUD_VOICE_DESTINATION: &str = "live/cloud-voice";
/// Largest message accepted from the server, or sent to it.
pub(crate) const MAX_MESSAGE: usize = 1 << 20;
/// Longest request path with its query.
const MAX_TARGET: usize = 512;
const NORMAL_CLOSURE: [u8; 2] = 1000u16.to_be_bytes();
const ACCEPT_SUFFIX: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// An immutable labelled socket. The policy operation binds its target.
pub(crate) struct SocketRequest {
    operation: Arc<Operation>,
    target: String,
}

impl SocketRequest {
    /// `target` is what the adapter appends to the person's URL: a path, a
    /// query or both.
    pub fn new(
        session: &Session,
        capability: CapabilityId,
        purpose: &'static str,
        labels: Labels,
        destination: Destination,
        retention: Retention,
        target: String,
    ) -> Self {
        let binding = RequestBinding::socket(&target);
        Self {
            operation: Arc::new(Operation::new(
                session,
                capability,
                purpose,
                labels,
                destination.locality(),
                Connectivity::ThroughBoundary,
                Some(destination),
                Some(binding),
                retention,
            )),
            target,
        }
    }

    pub fn operation(&self) -> &Arc<Operation> {
        &self.operation
    }

    fn destination(&self) -> &Destination {
        self.operation
            .destination()
            .expect("a socket request always has a destination")
    }

    /// The transport record, before anything is sent. The query is left out.
    pub fn record(&self) -> EgressRecord {
        let destination = self.destination();
        let path = request_path(destination, &self.target);
        let route = path.split_once('?').map_or(path.as_str(), |(path, _)| path);
        EgressRecord {
            destination: destination.id().to_owned(),
            origin: destination.endpoint().origin(),
            method: "GET".to_owned(),
            route: route.to_owned(),
            body_sha256: String::new(),
            body_bytes: 0,
            credential: false,
            locality: destination.locality(),
            provider_retention: self.operation.retention(),
            transmission: Transmission::Unsent,
            labels: self.operation.labels().clone(),
            authorization: Vec::new(),
        }
    }
}

/// What an adapter may append to the person's URL: a path or query of visible
/// ASCII, so that no byte of it can end the request line or start a header.
fn valid_target(target: &str) -> bool {
    target.len() <= MAX_TARGET
        && target.starts_with(['/', '?'])
        && target.bytes().all(|b| b.is_ascii_graphic())
}

fn request_path(destination: &Destination, target: &str) -> String {
    let base = destination.endpoint().base_path();
    let slash = if base.is_empty() && !target.starts_with('/') {
        "/"
    } else {
        ""
    };
    format!("{base}{slash}{target}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SocketFailure {
    Network(Failure),
    /// The server answered the upgrade request with another status.
    Status(u16),
}

impl From<Failure> for SocketFailure {
    fn from(failure: Failure) -> Self {
        Self::Network(failure)
    }
}

/// What both halves check before and during every operation.
struct Gate {
    policy: Arc<Policy>,
    operation: Arc<Operation>,
    process: GrantId,
    share: GrantId,
    limits: Limits,
    record: Arc<Mutex<EgressRecord>>,
}

impl Gate {
    fn live(&self) -> Result<(), Failure> {
        self.policy
            .accept_response(&self.operation, self.process, self.share)
            .map_err(Failure::from_denial)
    }

    fn set_transmission(&self, transmission: Transmission) {
        if let Ok(mut record) = self.record.lock() {
            record.transmission = transmission;
        }
    }

    /// Write and flush, each poll ordered with grant revocation.
    async fn write(
        &self,
        stream: &mut (impl AsyncWrite + Unpin),
        bytes: &[u8],
    ) -> Result<(), Failure> {
        // Stays unknown if the write is cut short.
        let before = self.record.lock().map(|record| record.transmission).ok();
        self.live()?;
        if before == Some(Transmission::Sent) {
            self.set_transmission(Transmission::Unknown);
        }
        transport::ordered_write(
            &self.limits,
            &self.policy,
            &self.operation,
            self.process,
            self.share,
            async {
                stream.write_all(bytes).await?;
                stream.flush().await
            },
        )
        .await?;
        self.set_transmission(Transmission::Sent);
        Ok(())
    }
}

fn mask() -> Result<[u8; 4], Failure> {
    let mut mask = [0; 4];
    getrandom::fill(&mut mask).map_err(|_| Failure::Io)?;
    Ok(mask)
}

pub(crate) struct SocketSender {
    stream: WriteHalf<Box<dyn Io>>,
    gate: Arc<Gate>,
    /// A frame was started and not finished: the stream is unusable.
    cut: bool,
}

impl SocketSender {
    async fn frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), Failure> {
        if self.cut {
            return Err(Failure::Io);
        }
        // A control frame carries at most 125 bytes (RFC 6455, 5.5).
        let longest = if opcode & 0x8 != 0 {
            frame::MAX_CONTROL
        } else {
            MAX_MESSAGE
        };
        if payload.len() > longest {
            return Err(Failure::TooLarge);
        }
        let frame = frame::encode(opcode, payload, mask()?);
        self.cut = true;
        self.gate.write(&mut self.stream, &frame).await?;
        self.cut = false;
        Ok(())
    }

    pub async fn text(&mut self, text: &str) -> Result<(), Failure> {
        self.frame(frame::TEXT, text.as_bytes()).await
    }

    pub async fn ping(&mut self) -> Result<(), Failure> {
        self.frame(frame::PING, &[]).await
    }

    pub async fn pong(&mut self, payload: &[u8]) -> Result<(), Failure> {
        self.frame(frame::PONG, payload).await
    }

    /// Try once, without waiting, to say goodbye. This one frame is not tied
    /// to the grants, which have usually just ended, and carries only the
    /// normal status code. The caller uses it for a session ending normally; a
    /// revoked one is dropped without it.
    pub fn close_now(&mut self) {
        if std::mem::replace(&mut self.cut, true) {
            return;
        }
        let Ok(mask) = mask() else { return };
        let frame = frame::encode(frame::CLOSE, &NORMAL_CLOSURE, mask);
        let context = &mut Context::from_waker(Waker::noop());
        if Pin::new(&mut self.stream)
            .poll_write(context, &frame)
            .is_ready()
        {
            let _ = Pin::new(&mut self.stream).poll_flush(context);
        }
    }
}

pub(crate) struct SocketReceiver {
    stream: ReadHalf<Box<dyn Io>>,
    gate: Arc<Gate>,
    buffer: Zeroizing<Vec<u8>>,
    decoder: Decoder,
    /// A close frame, a malformed or oversized frame or the end of the stream
    /// was seen: nothing more is read or delivered.
    ended: bool,
}

impl SocketReceiver {
    /// The next item. It waits without a limit of its own: the session bounds
    /// silence. Nothing is delivered once the operation or a grant ends.
    pub async fn receive(&mut self) -> Result<Incoming, Failure> {
        if self.ended {
            return Err(Failure::Io);
        }
        let mut scratch = Zeroizing::new(vec![0; self.gate.limits.chunk.max(1024)]);
        loop {
            self.gate.live()?;
            match self.decoder.next(&mut self.buffer) {
                Ok(Some(item)) => {
                    if matches!(item, Incoming::Close) {
                        // Whatever follows a close frame is discarded.
                        self.finish();
                    }
                    return Ok(item);
                }
                Ok(None) => {}
                Err(failure) => {
                    self.finish();
                    return Err(failure);
                }
            }
            let read = transport::guarded(
                &self.gate.limits,
                None,
                || self.gate.live(),
                self.stream.read(&mut scratch),
            )
            .await?
            .map_err(|_| Failure::Io);
            match read {
                Ok(read) if read > 0 => self.buffer.extend_from_slice(&scratch[..read]),
                _ => {
                    self.finish();
                    return Err(Failure::Io);
                }
            }
        }
    }

    fn finish(&mut self) {
        self.ended = true;
        zeroize::Zeroize::zeroize(&mut *self.buffer);
    }
}

fn halves(stream: Box<dyn Io>, gate: Gate, leftover: Vec<u8>) -> (SocketSender, SocketReceiver) {
    let gate = Arc::new(gate);
    let (read, write) = tokio::io::split(stream);
    (
        SocketSender {
            stream: write,
            gate: Arc::clone(&gate),
            cut: false,
        },
        SocketReceiver {
            stream: read,
            gate,
            buffer: Zeroizing::new(leftover),
            decoder: Decoder::new(MAX_MESSAGE),
            ended: false,
        },
    )
}

fn accept_value(key: &str) -> String {
    let digest = ring::digest::digest(
        &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        format!("{key}{ACCEPT_SUFFIX}").as_bytes(),
    );
    STANDARD.encode(digest.as_ref())
}

fn encode_upgrade(authority: &str, path: &str, key: &str, secret: &Secret) -> Zeroizing<Vec<u8>> {
    // Reserved in full so the credential is never copied by a reallocation.
    let mut head = Zeroizing::new(Vec::with_capacity(
        256 + authority.len() + path.len() + secret.expose().len(),
    ));
    for part in [
        "GET ",
        path,
        " HTTP/1.1\r\nHost: ",
        authority,
        "\r\nUser-Agent: ",
        USER_AGENT,
        "\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: ",
        key,
        "\r\nAuthorization: Bearer ",
        secret.expose(),
        "\r\n\r\n",
    ] {
        head.extend_from_slice(part.as_bytes());
    }
    head
}

/// Check the server's reply to the upgrade request. `Ok(None)` means more
/// bytes are needed; otherwise the length of the reply's head.
fn parse_upgrade(
    buffer: &[u8],
    max_head: usize,
    key: &str,
) -> Result<Option<usize>, SocketFailure> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut headers);
    let consumed = match response.parse(buffer) {
        Ok(httparse::Status::Complete(consumed)) if consumed <= max_head => consumed,
        Ok(httparse::Status::Partial) if buffer.len() <= max_head => return Ok(None),
        Ok(_) | Err(httparse::Error::TooManyHeaders) => return Err(Failure::TooLarge.into()),
        Err(_) => return Err(Failure::Protocol.into()),
    };
    match response.code {
        Some(101) => {}
        Some(status) => return Err(SocketFailure::Status(status)),
        None => return Err(Failure::Protocol.into()),
    }
    // An upgrade is an HTTP/1.1 feature.
    if response.version != Some(1) {
        return Err(Failure::Protocol.into());
    }
    // Header lines of one name are one list, so the verdict must not depend
    // on their order: every Upgrade line must say `websocket`, and Upgrade
    // must be among the Connection tokens of all its lines together.
    let (mut upgrades, mut upgrade_ok, mut connection, mut accept) = (0, true, false, 0);
    for header in response.headers.iter() {
        let value = std::str::from_utf8(header.value)
            .map_err(|_| Failure::Protocol)?
            .trim();
        match header.name.to_ascii_lowercase().as_str() {
            "upgrade" => {
                upgrades += 1;
                upgrade_ok &= value.eq_ignore_ascii_case("websocket");
            }
            "connection" => {
                connection |= value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
            }
            "sec-websocket-accept" if value == accept_value(key) => accept += 1,
            // Nothing was offered, so nothing may be selected.
            "sec-websocket-accept" | "sec-websocket-extensions" | "sec-websocket-protocol" => {
                return Err(Failure::Protocol.into());
            }
            _ => {}
        }
    }
    if upgrades > 0 && upgrade_ok && connection && accept == 1 {
        Ok(Some(consumed))
    } else {
        Err(Failure::Protocol.into())
    }
}

impl NetworkBoundary {
    /// Open one WebSocket. Nothing is resolved or connected unless the policy
    /// admits the operation with both grants. `record` follows what left the
    /// process, also when the returned future is dropped.
    pub(crate) async fn open_socket(
        &self,
        request: SocketRequest,
        process: GrantId,
        share: GrantId,
        record: Arc<Mutex<EgressRecord>>,
    ) -> Result<(SocketSender, SocketReceiver), SocketFailure> {
        let limits = self.config.limits();
        let operation = Arc::clone(&request.operation);
        let admitted = || {
            self.policy
                .admit(&operation, process, share)
                .map_err(Failure::from_denial)
        };
        admitted()?;
        let destination = request.destination();
        let endpoint = destination.endpoint();
        if endpoint.scheme() != Scheme::Https || !valid_target(&request.target) {
            return Err(Failure::Protocol.into());
        }
        let binding = destination
            .credential()
            .filter(|binding| binding.key().origin == endpoint.origin())
            .ok_or(Failure::Denied(crate::policy::Denial::Scope))?;
        if let Ok(mut record) = record.lock() {
            record.credential = true;
        }
        let secret = transport::guarded(
            &limits,
            transport::after(limits.credential),
            admitted,
            self.credentials.read(binding.key()),
        )
        .await
        .map_err(|failure| match failure {
            Failure::TimedOut => Failure::Credential(CredentialError::TimedOut),
            other => other,
        })?
        .map_err(Failure::Credential)?;

        let addresses = transport::resolve(&self.config, &limits, destination, admitted).await?;
        admitted()?;
        let tcp =
            transport::connect(&self.config, &limits, destination, &addresses, admitted).await?;
        let uploading = Arc::new(AtomicBool::new(false));
        let counted = Counted::new(tcp, Arc::clone(&uploading), Arc::clone(&record));
        let mut stream =
            transport::tls(&self.config, &limits, endpoint.host(), counted, admitted).await?;

        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|_| Failure::Io)?;
        let key = STANDARD.encode(nonce);
        let path = request_path(destination, &request.target);
        let head = encode_upgrade(&endpoint.authority(), &path, &key, &secret);
        drop(secret);

        // The sharing grant is consumed here, serialized with revocation. No
        // request byte is written before this.
        self.policy
            .commit(&operation, process, share)
            .map_err(Failure::from_denial)?;
        if let Ok(mut record) = record.lock() {
            record.authorization = vec![process, share];
        }
        let gate = Gate {
            policy: Arc::clone(&self.policy),
            operation,
            process,
            share,
            limits: Limits {
                idle: limits.connect,
                ..limits
            },
            record,
        };
        uploading.store(true, Ordering::Release);
        gate.write(&mut stream, &head).await?;
        uploading.store(false, Ordering::Release);
        drop(head);

        let mut buffer = Vec::with_capacity(4096);
        let mut scratch = [0; 2048];
        let deadline = transport::after(limits.connect);
        let consumed = loop {
            if let Some(consumed) = parse_upgrade(&buffer, limits.max_head, &key)? {
                break consumed;
            }
            let read =
                transport::guarded(&limits, deadline, || gate.live(), stream.read(&mut scratch))
                    .await?
                    .map_err(|_| Failure::Io)?;
            if read == 0 {
                return Err(Failure::Protocol.into());
            }
            buffer.extend_from_slice(&scratch[..read]);
        };
        gate.live()?;
        let leftover = buffer.split_off(consumed);
        Ok(halves(stream, gate, leftover))
    }
}

#[cfg(test)]
mod hardening;

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::{Duration, Instant};

    use agent_core::{
        audio::microphone_labels, capability::CLOUD_VOICE, capability::Locality,
        inference::Cancellation,
    };
    use tokio::io::{DuplexStream, duplex};

    use crate::policy::{Denial, Permission};

    pub(super) struct Pair {
        pub(super) sender: SocketSender,
        pub(super) receiver: SocketReceiver,
        pub(super) far: DuplexStream,
        pub(super) policy: Arc<Policy>,
        pub(super) share: GrantId,
        pub(super) record: Arc<Mutex<EgressRecord>>,
    }

    /// The two halves as they are after the upgrade.
    pub(super) fn pair(capacity: usize) -> Pair {
        pair_over(capacity, |near| Box::new(near))
    }

    /// The same, over a stream made from the near end of the pipe.
    pub(super) fn pair_over(
        capacity: usize,
        wrap: impl FnOnce(DuplexStream) -> Box<dyn Io>,
    ) -> Pair {
        let destination = Destination::new(
            CLOUD_VOICE_DESTINATION,
            crate::network::Endpoint::parse("https://voice.example/v1").unwrap(),
            Locality::ThirdParty,
        )
        .unwrap()
        .with_credential("cloud-voice");
        let policy = Arc::new(Policy::default());
        policy.register_destination(destination.clone()).unwrap();
        let session = Session::new(Cancellation::default());
        let request = SocketRequest::new(
            &session,
            CLOUD_VOICE,
            "cloud-voice",
            microphone_labels(),
            destination,
            Retention::None,
            "?model=m".to_owned(),
        );
        let until = Instant::now() + Duration::from_secs(30);
        let operation = Arc::clone(request.operation());
        let process = policy
            .grant(Permission::Process, &operation, until)
            .unwrap();
        let share = policy.grant(Permission::Share, &operation, until).unwrap();
        policy.commit(&operation, process, share).unwrap();
        let mut record = request.record();
        record.transmission = Transmission::Sent;
        let record = Arc::new(Mutex::new(record));
        let (near, far) = duplex(capacity);
        let gate = Gate {
            policy: Arc::clone(&policy),
            operation,
            process,
            share,
            limits: Limits {
                idle: Duration::from_millis(100),
                ..Limits::default()
            },
            record: Arc::clone(&record),
        };
        let (sender, receiver) = halves(wrap(near), gate, Vec::new());
        Pair {
            sender,
            receiver,
            far,
            policy,
            share,
            record,
        }
    }

    pub(super) fn run<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// One short client frame, unmasked.
    pub(super) async fn client_frame(far: &mut DuplexStream) -> (u8, Vec<u8>) {
        let mut head = [0; 6];
        far.read_exact(&mut head).await.unwrap();
        assert_eq!(head[1] & 0x80, 0x80, "client frames are masked");
        let mut payload = vec![0; usize::from(head[1] & 0x7f)];
        far.read_exact(&mut payload).await.unwrap();
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= head[2 + index % 4];
        }
        (head[0], payload)
    }

    pub(super) async fn nothing_arrives(far: &mut DuplexStream) -> bool {
        tokio::time::timeout(Duration::from_millis(30), far.read_u8())
            .await
            .is_err()
    }

    #[test]
    fn frames_flow_both_ways_while_the_grants_live() {
        run(async {
            let mut pair = pair(4096);
            pair.sender.text("hi").await.unwrap();
            assert_eq!(client_frame(&mut pair.far).await, (0x81, b"hi".to_vec()));
            pair.sender.ping().await.unwrap();
            assert_eq!(client_frame(&mut pair.far).await, (0x89, Vec::new()));
            pair.sender.pong(b"p").await.unwrap();
            assert_eq!(client_frame(&mut pair.far).await, (0x8a, b"p".to_vec()));
            let large = "x".repeat(MAX_MESSAGE + 1);
            assert_eq!(pair.sender.text(&large).await, Err(Failure::TooLarge));
            assert_eq!(pair.record.lock().unwrap().transmission, Transmission::Sent);

            pair.far.write_all(&[0x81, 2, b'y', b'o']).await.unwrap();
            assert!(matches!(
                pair.receiver.receive().await,
                Ok(Incoming::Message(text)) if text.as_str() == "yo"
            ));
            pair.sender.close_now();
            assert_eq!(client_frame(&mut pair.far).await, (0x88, vec![0x03, 0xe8]));
            // Nothing follows a close.
            pair.sender.close_now();
            assert_eq!(pair.sender.ping().await, Err(Failure::Io));
            drop(pair.far);
            assert!(matches!(pair.receiver.receive().await, Err(Failure::Io)));
        });
    }

    #[test]
    fn revocation_stops_writing_and_delivery_at_once() {
        run(async {
            let mut pair = pair(4096);
            pair.far
                .write_all(&[0x81, 1, b'a', 0x81, 1, b'b'])
                .await
                .unwrap();
            assert!(matches!(
                pair.receiver.receive().await,
                Ok(Incoming::Message(_))
            ));
            pair.policy.revoke(pair.share).unwrap();
            let revoked = Failure::Denied(Denial::Revoked);
            // The second message is already buffered and is not delivered.
            assert!(matches!(pair.receiver.receive().await, Err(f) if f == revoked));
            assert_eq!(pair.sender.text("late").await, Err(revoked));
            assert!(nothing_arrives(&mut pair.far).await);
        });
    }

    #[test]
    fn a_write_cut_short_leaves_an_unknown_record_and_an_unusable_sender() {
        run(async {
            let mut pair = pair(16);
            // Nothing reads the far side.
            let long = "x".repeat(1000);
            assert_eq!(pair.sender.text(&long).await, Err(Failure::TimedOut));
            assert_eq!(
                pair.record.lock().unwrap().transmission,
                Transmission::Unknown
            );
            let mut taken = [0; 16];
            pair.far.read_exact(&mut taken).await.unwrap();
            assert_eq!(pair.sender.text("next").await, Err(Failure::Io));
            pair.sender.close_now();
            assert!(nothing_arrives(&mut pair.far).await);
        });
    }

    const KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
    const ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

    fn reply(lines: &[&str]) -> Vec<u8> {
        format!("{}\r\n\r\n", lines.join("\r\n")).into_bytes()
    }

    #[test]
    fn the_upgrade_reply_must_prove_a_plain_websocket() {
        // The example key and answer of RFC 6455.
        assert_eq!(accept_value(KEY), ACCEPT);
        let accept = format!("Sec-WebSocket-Accept: {ACCEPT}");
        let good = reply(&[
            "HTTP/1.1 101 Switching Protocols",
            "Upgrade: WebSocket",
            "Connection: keep-alive, Upgrade",
            &accept,
        ]);
        let mut with_data = good.clone();
        with_data.extend_from_slice(&[0x81, 0]);
        assert_eq!(parse_upgrade(&with_data, 4096, KEY), Ok(Some(good.len())));
        assert_eq!(parse_upgrade(&good[..good.len() - 1], 4096, KEY), Ok(None));

        let status = |code: &str| parse_upgrade(&reply(&[code]), 4096, KEY);
        assert_eq!(
            status("HTTP/1.1 401 Unauthorized"),
            Err(SocketFailure::Status(401))
        );
        assert_eq!(
            status("HTTP/1.1 302 Found"),
            Err(SocketFailure::Status(302))
        );
        assert_eq!(status("HTTP/1.1 200 OK"), Err(SocketFailure::Status(200)));

        let protocol = Err(SocketFailure::Network(Failure::Protocol));
        for lines in [
            vec!["Connection: Upgrade", &accept],
            vec!["Upgrade: websocket", &accept],
            vec!["Upgrade: websocket", "Connection: Upgrade"],
            vec![
                "Upgrade: websocket",
                "Connection: Upgrade",
                "Sec-WebSocket-Accept: AAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            ],
            vec![
                "Upgrade: websocket",
                "Connection: Upgrade",
                &accept,
                "Sec-WebSocket-Extensions: permessage-deflate",
            ],
            vec![
                "Upgrade: websocket",
                "Connection: Upgrade",
                &accept,
                "Sec-WebSocket-Protocol: other",
            ],
        ] {
            let mut full = vec!["HTTP/1.1 101 Switching Protocols"];
            full.extend(lines);
            assert_eq!(
                parse_upgrade(&reply(&full), 4096, KEY),
                protocol,
                "{full:?}"
            );
        }
        assert_eq!(
            parse_upgrade(&[b'a'; 600], 512, KEY),
            Err(SocketFailure::Network(Failure::Protocol))
        );
        let long = format!("HTTP/1.1 101 X\r\nX: {}", "a".repeat(600));
        assert_eq!(
            parse_upgrade(long.as_bytes(), 512, KEY),
            Err(SocketFailure::Network(Failure::TooLarge))
        );
    }

    #[test]
    fn the_upgrade_request_carries_the_credential_and_nothing_personal() {
        let secret = Secret::new(Zeroizing::new("sk-synthetic".to_owned())).unwrap();
        let head = encode_upgrade("voice.example", "/v1/realtime?model=m", KEY, &secret);
        assert_eq!(
            std::str::from_utf8(&head).unwrap(),
            "GET /v1/realtime?model=m HTTP/1.1\r\nHost: voice.example\r\nUser-Agent: local-first-ai-agent\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nAuthorization: Bearer sk-synthetic\r\n\r\n"
        );
    }
}
