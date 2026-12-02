//! The policy rule for the one socket that may carry audio, and one real TLS
//! exchange with a loopback server. Synthetic data and credentials only.

use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use agent_core::{
    audio::microphone_labels,
    capability::{
        CLOUD_VOICE, CapabilityId, GENERATE, Locality, Retention, SCREEN_VISION, TRANSCRIBE,
    },
    classification::{
        AUDIO_MIC, AUDIO_OTHERS, CAMERA_IMAGE, CAMERA_TEXT, Classified, DataClass, Labels,
        SCREEN_IMAGE, SCREEN_TEXT, TRANSCRIPT, USER_INPUT,
    },
    inference::Cancellation,
    intelligence::Transmission,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use zeroize::Zeroizing;

use super::{
    socket::{CLOUD_VOICE_DESTINATION, Incoming, SocketFailure, SocketRequest},
    *,
};
use crate::{
    credentials::{CredentialFuture, CredentialStatus, Secret},
    fixture::Authority,
    policy::Permission,
};

fn future() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

fn server(id: &str) -> Destination {
    Destination::new(
        id,
        Endpoint::parse("https://voice.example/v1/realtime").unwrap(),
        Locality::ThirdParty,
    )
    .unwrap()
    .with_credential("cloud-voice")
}

fn cloud() -> Destination {
    server(CLOUD_VOICE_DESTINATION)
}

fn labels(classes: &[DataClass]) -> Labels {
    let mut labels = Labels::from_source(classes[0]);
    for class in &classes[1..] {
        labels.insert(*class);
    }
    labels
}

struct Case {
    capability: CapabilityId,
    purpose: &'static str,
    labels: Labels,
    destination: Destination,
    retention: Retention,
}

impl Default for Case {
    fn default() -> Self {
        Self {
            capability: CLOUD_VOICE,
            purpose: "cloud-voice",
            labels: microphone_labels(),
            destination: cloud(),
            retention: Retention::ProviderDeclared,
        }
    }
}

impl Case {
    /// Whether both grants a session needs can be made.
    fn grants(self, policy: &Policy) -> Result<(), Denial> {
        let request = SocketRequest::new(
            &Session::new(Cancellation::default()),
            self.capability,
            self.purpose,
            self.labels,
            self.destination,
            self.retention,
            "?model=fixture".to_owned(),
        );
        let process = policy.grant(Permission::Process, request.operation(), future())?;
        let share = policy.grant(Permission::Share, request.operation(), future())?;
        policy.admit(request.operation(), process, share)
    }
}

fn registered(destinations: &[Destination]) -> Policy {
    let policy = Policy::default();
    for destination in destinations {
        policy.register_destination(destination.clone()).unwrap();
    }
    policy
}

#[test]
fn only_microphone_audio_may_go_to_the_registered_cloud_voice_server() {
    let policy = registered(&[cloud()]);
    for retention in [Retention::None, Retention::ProviderDeclared] {
        let case = Case {
            retention,
            ..Case::default()
        };
        assert_eq!(case.grants(&policy), Ok(()), "{retention:?}");
    }
}

#[test]
fn screen_camera_and_every_other_data_class_are_refused() {
    let policy = registered(&[cloud()]);
    for extra in [
        SCREEN_IMAGE,
        SCREEN_TEXT,
        CAMERA_IMAGE,
        CAMERA_TEXT,
        TRANSCRIPT,
        USER_INPUT,
    ] {
        for labels in [labels(&[AUDIO_MIC, AUDIO_OTHERS, extra]), labels(&[extra])] {
            let case = Case {
                labels,
                ..Case::default()
            };
            assert_eq!(case.grants(&policy), Err(Denial::Scope), "{}", extra.id);
        }
    }
    // Part of the microphone's labels is not the microphone's labels.
    for part in [AUDIO_MIC, AUDIO_OTHERS] {
        let case = Case {
            labels: labels(&[part]),
            ..Case::default()
        };
        assert_eq!(case.grants(&policy), Err(Denial::Scope));
    }
}

#[test]
fn a_cloud_voice_session_cannot_be_given_a_spoken_screen_question() {
    let policy = registered(&[cloud()]);
    let spoken = agent_core::vision::screen_input_labels(&agent_core::audio::transcript_labels(
        &microphone_labels(),
    ));
    for (capability, purpose) in [
        (CLOUD_VOICE, "cloud-voice"),
        (SCREEN_VISION, "screen-question"),
    ] {
        let case = Case {
            capability,
            purpose,
            labels: spoken.clone(),
            ..Case::default()
        };
        assert!(
            matches!(case.grants(&policy), Err(Denial::Scope | Denial::Locality)),
            "{capability:?}"
        );
    }
}

#[test]
fn the_cloud_voice_rule_fixes_purpose_retention_and_destination() {
    let plain = Destination::new(
        CLOUD_VOICE_DESTINATION,
        Endpoint::parse("http://127.0.0.1:9/v1").unwrap(),
        Locality::SelfHosted,
    )
    .unwrap()
    .with_credential("cloud-voice");
    let private = Destination::new(
        CLOUD_VOICE_DESTINATION,
        Endpoint::parse("https://192.168.1.9/v1").unwrap(),
        Locality::SelfHosted,
    )
    .unwrap()
    .with_credential("cloud-voice");
    let keyless = Destination::new(
        CLOUD_VOICE_DESTINATION,
        Endpoint::parse("https://voice.example/v1").unwrap(),
        Locality::ThirdParty,
    )
    .unwrap();
    let other = server("provider/other");
    for destination in [plain, private, keyless, other] {
        let policy = registered(std::slice::from_ref(&destination));
        let case = Case {
            destination: destination.clone(),
            ..Case::default()
        };
        assert_eq!(case.grants(&policy), Err(Denial::Scope), "{destination:?}");
    }
    let policy = registered(&[cloud()]);
    for case in [
        Case {
            purpose: "live-voice",
            ..Case::default()
        },
        Case {
            retention: Retention::Unknown,
            ..Case::default()
        },
        Case {
            retention: Retention::Session,
            ..Case::default()
        },
        Case {
            retention: Retention::SavedLocally,
            ..Case::default()
        },
    ] {
        assert_eq!(case.grants(&policy), Err(Denial::Scope));
    }
    assert_eq!(
        Case::default().grants(&Policy::default()),
        Err(Denial::UnknownDestination)
    );
}

#[test]
fn no_other_capability_can_share_audio_open_a_socket_or_use_the_destination() {
    let policy = registered(&[cloud(), server("provider/other")]);
    for capability in [GENERATE, TRANSCRIBE] {
        for destination in [cloud(), server("provider/other")] {
            for labels in [microphone_labels(), labels(&[USER_INPUT])] {
                let case = Case {
                    capability,
                    labels,
                    destination: destination.clone(),
                    ..Case::default()
                };
                assert_eq!(case.grants(&policy), Err(Denial::Scope), "{capability:?}");
            }
        }
    }
    // An ordinary request is no way around the rule either.
    let mic = || Classified::derived(vec![1u8], [&microphone_labels()], AUDIO_MIC);
    let typed = || Classified::from_source(vec![1u8], USER_INPUT);
    for (capability, destination, body) in [
        (CLOUD_VOICE, cloud(), mic()),
        (GENERATE, cloud(), typed()),
        (GENERATE, server("provider/other"), mic()),
    ] {
        let request = Outbound::new(
            &Session::new(Cancellation::default()),
            capability,
            "cloud-voice",
            Locality::ThirdParty,
            destination,
            Method::Post,
            Route::new("/audio"),
            body,
            Retention::None,
        );
        assert_eq!(
            policy.grant(Permission::Share, request.operation(), future()),
            Err(Denial::Scope),
            "{capability:?}"
        );
    }
}

#[test]
fn only_live_grants_of_the_same_handoff_can_be_extended() {
    let policy = registered(&[cloud()]);
    let session = Session::new(Cancellation::default());
    let request = || {
        SocketRequest::new(
            &session,
            CLOUD_VOICE,
            "cloud-voice",
            microphone_labels(),
            cloud(),
            Retention::None,
            "?model=fixture".to_owned(),
        )
    };
    let first = request();
    let soon = Instant::now() + Duration::from_millis(80);
    let process = policy
        .grant(Permission::Process, first.operation(), soon)
        .unwrap();
    let share = policy
        .grant(Permission::Share, first.operation(), soon)
        .unwrap();
    policy.commit(first.operation(), process, share).unwrap();
    let later = Instant::now() + Duration::from_secs(30);
    let other = request();
    assert_eq!(
        policy.extend(other.operation(), process, share, later),
        Err(Denial::Scope)
    );
    assert_eq!(
        policy.extend(first.operation(), share, process, later),
        Err(Denial::Scope)
    );
    assert_eq!(
        policy.extend(first.operation(), process, share, Instant::now()),
        Err(Denial::Expired)
    );
    assert_eq!(
        policy.extend(first.operation(), process, share, later),
        Ok(())
    );
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        policy.accept_response(first.operation(), process, share),
        Ok(())
    );

    // A revoked grant stays revoked, and its partner is not moved.
    let second = request();
    let soon = Instant::now() + Duration::from_millis(80);
    let process = policy
        .grant(Permission::Process, second.operation(), soon)
        .unwrap();
    let share = policy
        .grant(Permission::Share, second.operation(), soon)
        .unwrap();
    policy.revoke(share).unwrap();
    assert_eq!(
        policy.extend(second.operation(), process, share, later),
        Err(Denial::Revoked)
    );
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        policy.authorize(Permission::Process, second.operation(), process),
        Err(Denial::Expired)
    );
    // An expired grant cannot be brought back.
    assert_eq!(
        policy.extend(second.operation(), process, share, later),
        Err(Denial::Expired)
    );
}

#[derive(Default)]
struct Vault {
    key: Option<&'static str>,
    reads: Mutex<Vec<CredentialKey>>,
}

impl CredentialSource for Vault {
    fn read(&self, key: &CredentialKey) -> CredentialFuture<Secret> {
        self.reads.lock().unwrap().push(key.clone());
        let value = self.key.map(str::to_owned);
        Box::pin(async move {
            value
                .and_then(|value| Secret::new(Zeroizing::new(value)))
                .ok_or(CredentialError::Missing)
        })
    }

    fn status(&self, _key: &CredentialKey) -> CredentialFuture<CredentialStatus> {
        Box::pin(async { Ok(CredentialStatus::Missing) })
    }

    fn delete(&self, _key: &CredentialKey) -> CredentialFuture<()> {
        Box::pin(async { Ok(()) })
    }
}

struct Opening {
    boundary: NetworkBoundary,
    request: SocketRequest,
    process: GrantId,
    share: GrantId,
    vault: Arc<Vault>,
}

/// A boundary and one granted socket to a loopback server on `port`.
fn opening(port: u16, root: Vec<u8>, key: Option<&'static str>) -> Opening {
    opening_with(port, root, key, Limits::default())
}

fn opening_with(port: u16, root: Vec<u8>, key: Option<&'static str>, limits: Limits) -> Opening {
    let destination = Destination::new(
        CLOUD_VOICE_DESTINATION,
        Endpoint::parse(&format!("https://127.0.0.1:{port}/v1/realtime")).unwrap(),
        Locality::SelfHosted,
    )
    .unwrap()
    .with_credential("cloud-voice");
    let policy = Arc::new(registered(std::slice::from_ref(&destination)));
    let vault = Arc::new(Vault {
        key,
        ..Vault::default()
    });
    let boundary = NetworkBoundary::new(
        Arc::clone(&policy),
        Arc::clone(&vault) as Arc<dyn CredentialSource>,
        BoundaryConfig {
            resolver: Arc::new(SystemResolver),
            anchors: TrustAnchors::from_der([root]),
            limits,
        },
    );
    let request = SocketRequest::new(
        &Session::new(Cancellation::default()),
        CLOUD_VOICE,
        "cloud-voice",
        microphone_labels(),
        destination,
        Retention::None,
        "?model=fixture".to_owned(),
    );
    let process = policy
        .grant(Permission::Process, request.operation(), future())
        .unwrap();
    let share = policy
        .grant(Permission::Share, request.operation(), future())
        .unwrap();
    Opening {
        boundary,
        request,
        process,
        share,
        vault,
    }
}

fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .unwrap()
        .block_on(future)
}

#[test]
fn nothing_is_connected_without_a_key_or_a_live_grant() {
    for revoke in [false, true] {
        let key = revoke.then_some("sk-synthetic");
        let opening = opening(9, Authority::new().root_der(), key);
        if revoke {
            opening.boundary.authority().revoke(opening.share).unwrap();
        }
        let record = Arc::new(Mutex::new(opening.request.record()));
        let outcome = run(opening.boundary.open_socket(
            opening.request,
            opening.process,
            opening.share,
            Arc::clone(&record),
        ));
        let expected = if revoke {
            Failure::Denied(Denial::Revoked)
        } else {
            Failure::Credential(CredentialError::Missing)
        };
        assert_eq!(outcome.err(), Some(SocketFailure::Network(expected)));
        assert_eq!(opening.boundary.connections(), 0);
        assert_eq!(
            opening.vault.reads.lock().unwrap().len(),
            usize::from(!revoke)
        );
        assert_eq!(record.lock().unwrap().transmission, Transmission::Unsent);
    }
}

/// The only test with a listening server.
#[test]
fn a_real_tls_upgrade_sends_the_key_once_and_streams_both_ways() {
    let authority = Authority::new();
    let tls = authority.server(&["127.0.0.1"], false);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let connection = rustls::ServerConnection::new(tls).unwrap();
        let mut stream = rustls::StreamOwned::new(connection, stream);
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap();
        let key = head
            .lines()
            .find_map(|line| line.strip_prefix("Sec-WebSocket-Key: "))
            .unwrap();
        let accept = STANDARD.encode(ring::digest::digest(
            &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
            format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
        ));
        // The first message arrives in the same bytes as the reply.
        let mut reply = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").into_bytes();
        reply.extend_from_slice(&[0x81, 5]);
        reply.extend_from_slice(b"hello");
        stream.write_all(&reply).unwrap();
        stream.flush().unwrap();
        let mut frames = Vec::new();
        for _ in 0..2 {
            let mut head = [0; 6];
            stream.read_exact(&mut head).unwrap();
            let mut payload = vec![0; usize::from(head[1] & 0x7f)];
            stream.read_exact(&mut payload).unwrap();
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= head[2 + index % 4];
            }
            frames.push((head[0], payload));
        }
        (head, frames)
    });

    let opening = opening(port, authority.root_der(), Some("sk-synthetic"));
    let (process, share) = (opening.process, opening.share);
    let record = Arc::new(Mutex::new(opening.request.record()));
    run(async {
        let (mut sender, mut receiver) = opening
            .boundary
            .open_socket(opening.request, process, share, Arc::clone(&record))
            .await
            .expect("the upgrade succeeds");
        assert!(matches!(
            receiver.receive().await,
            Ok(Incoming::Message(text)) if text.as_str() == "hello"
        ));
        sender.text("question").await.unwrap();
        sender.close_now();
        let (head, frames) = server.join().unwrap();
        assert!(head.starts_with("GET /v1/realtime?model=fixture HTTP/1.1\r\n"));
        assert_eq!(head.matches("sk-synthetic").count(), 1);
        assert!(head.contains("\r\nAuthorization: Bearer sk-synthetic\r\n"));
        assert_eq!(
            frames,
            [(0x81, b"question".to_vec()), (0x88, vec![0x03, 0xe8])]
        );
    });
    assert_eq!(opening.boundary.connections(), 1);
    assert_eq!(opening.vault.reads.lock().unwrap().len(), 1);
    assert_eq!(
        opening.vault.reads.lock().unwrap()[0].origin,
        format!("https://127.0.0.1:{port}")
    );
    let record = record.lock().unwrap();
    assert_eq!(record.transmission, Transmission::Sent);
    assert_eq!(record.authorization, [process, share]);
    assert_eq!(record.route, "/v1/realtime");
    assert!(record.credential);
    assert!(!format!("{record:?}").contains("sk-synthetic"));
}

// ----- The upgrade exchange against hostile servers (Stage H2a) -------------
//
// Each case below is a real TLS exchange with a one-shot loopback server that
// answers the upgrade request however the case says. Synthetic data only.

type ServerStream = rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream>;

struct Peer {
    port: u16,
    root: Vec<u8>,
    server: std::thread::JoinHandle<(String, usize)>,
}

fn accept_of(key: &str) -> String {
    STANDARD.encode(ring::digest::digest(
        &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
    ))
}

/// A one-shot server. After it has read the request head it runs `script`
/// with the client's key, then counts any further bytes the client sends until
/// the connection ends. The thread returns the head and that count.
fn peer(script: impl FnOnce(&mut ServerStream, &str) + Send + 'static) -> Peer {
    let authority = Authority::new();
    let tls = authority.server(&["127.0.0.1"], false);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut stream =
            rustls::StreamOwned::new(rustls::ServerConnection::new(tls).unwrap(), stream);
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            if stream.read_exact(&mut byte).is_err() {
                break;
            }
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let key = head
            .lines()
            .find_map(|line| line.strip_prefix("Sec-WebSocket-Key: "))
            .unwrap_or_default()
            .to_owned();
        script(&mut stream, &key);
        // Anything the client writes after its request is counted.
        stream
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(600)))
            .unwrap();
        let mut extra = 0;
        let mut buffer = [0; 256];
        while let Ok(read) = stream.read(&mut buffer) {
            if read == 0 {
                break;
            }
            extra += read;
        }
        (head, extra)
    });
    Peer {
        port,
        root: authority.root_der(),
        server,
    }
}

fn upgrade_reply(key: &str, status: &str, lines: &[&str]) -> Vec<u8> {
    let mut reply = format!("{status}\r\n");
    for line in lines {
        reply.push_str(&line.replace("{accept}", &accept_of(key)));
        reply.push_str("\r\n");
    }
    reply.push_str("\r\n");
    reply.into_bytes()
}

const GOOD: [&str; 3] = [
    "Upgrade: websocket",
    "Connection: Upgrade",
    "Sec-WebSocket-Accept: {accept}",
];

type Opened = Result<(socket::SocketSender, socket::SocketReceiver), SocketFailure>;

/// Run the client against `peer` with `limits`; the elapsed time comes too.
fn client(peer: &Peer, limits: Limits) -> (Opened, Duration, Arc<Mutex<EgressRecord>>, u64) {
    let opening = opening_with(peer.port, peer.root.clone(), Some("sk-synthetic"), limits);
    let record = Arc::new(Mutex::new(opening.request.record()));
    let started = Instant::now();
    let outcome = run(opening.boundary.open_socket(
        opening.request,
        opening.process,
        opening.share,
        Arc::clone(&record),
    ));
    (
        outcome,
        started.elapsed(),
        record,
        opening.boundary.connections(),
    )
}

fn network(failure: Failure) -> Option<SocketFailure> {
    Some(SocketFailure::Network(failure))
}

#[test]
fn a_wrong_missing_or_repeated_accept_value_is_refused_and_a_right_one_opens() {
    let cases: [(&str, Vec<&str>, bool); 6] = [
        ("right", GOOD.to_vec(), true),
        ("missing", GOOD[..2].to_vec(), false),
        (
            "wrong",
            vec![
                GOOD[0],
                GOOD[1],
                "Sec-WebSocket-Accept: AAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            ],
            false,
        ),
        ("twice", vec![GOOD[0], GOOD[1], GOOD[2], GOOD[2]], false),
        (
            "right then wrong",
            vec![GOOD[0], GOOD[1], GOOD[2], "Sec-WebSocket-Accept: x"],
            false,
        ),
        (
            "wrong then right",
            vec![GOOD[0], GOOD[1], "Sec-WebSocket-Accept: x", GOOD[2]],
            false,
        ),
    ];
    for (name, lines, opens) in cases {
        let lines: Vec<String> = lines.iter().map(|line| (*line).to_owned()).collect();
        let peer = peer(move |stream, key| {
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            stream
                .write_all(&upgrade_reply(
                    key,
                    "HTTP/1.1 101 Switching Protocols",
                    &lines,
                ))
                .unwrap();
            stream.flush().unwrap();
        });
        let (outcome, _, record, _) = client(&peer, Limits::default());
        let (head, extra) = peer.server.join().unwrap();
        assert_eq!(outcome.is_ok(), opens, "{name}");
        if !opens {
            assert_eq!(outcome.err(), network(Failure::Protocol), "{name}");
        }
        // One request, whatever the answer; nothing more was written.
        assert_eq!(head.matches("GET ").count(), 1, "{name}");
        assert_eq!(extra, 0, "{name}");
        assert_eq!(record.lock().unwrap().transmission, Transmission::Sent);
    }
}

#[test]
fn every_status_but_101_is_refused_and_a_redirect_is_never_followed() {
    let elsewhere = TcpListener::bind("127.0.0.1:0").unwrap();
    elsewhere.set_nonblocking(true).unwrap();
    let location = format!(
        "Location: https://127.0.0.1:{}/v1/realtime",
        elsewhere.local_addr().unwrap().port()
    );
    for code in [
        100u16, 200, 204, 301, 302, 303, 307, 308, 400, 401, 403, 404, 426, 429, 500, 503,
    ] {
        let location = location.clone();
        let peer = peer(move |stream, key| {
            let status = format!("HTTP/1.1 {code} Reason");
            let lines = [location.as_str(), GOOD[0], GOOD[1], GOOD[2]];
            let _ = stream.write_all(&upgrade_reply(key, &status, &lines));
            let _ = stream.flush();
        });
        let (outcome, _, _, connections) = client(&peer, Limits::default());
        let (_, extra) = peer.server.join().unwrap();
        assert_eq!(outcome.err(), Some(SocketFailure::Status(code)), "{code}");
        assert_eq!((connections, extra), (1, 0), "{code}");
    }
    assert!(
        matches!(elsewhere.accept(), Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "a redirect target was connected to"
    );
}

#[test]
fn oversized_malformed_or_truncated_reply_heads_are_refused() {
    let small = Limits {
        max_head: 1024,
        ..Limits::default()
    };
    // (name, bytes, whether to keep writing junk, accepted refusals). A server
    // that closes without a TLS close_notify reads as an I/O failure.
    let many: String = (0..70).map(|index| format!("X-{index}: v\r\n")).collect();
    const TOO_LARGE: &[Failure] = &[Failure::TooLarge];
    const PROTOCOL: &[Failure] = &[Failure::Protocol];
    const ABRUPT: &[Failure] = &[Failure::Protocol, Failure::Io];
    let cases: Vec<(&str, Vec<u8>, bool, &[Failure])> = vec![
        (
            "endless header",
            b"HTTP/1.1 101 X\r\nX-Long: ".to_vec(),
            true,
            TOO_LARGE,
        ),
        (
            "one huge line",
            format!("HTTP/1.1 101 X\r\nX: {}\r\n\r\n", "a".repeat(4000)).into_bytes(),
            false,
            TOO_LARGE,
        ),
        (
            "too many headers",
            format!("HTTP/1.1 101 X\r\n{many}\r\n").into_bytes(),
            false,
            TOO_LARGE,
        ),
        (
            "not http",
            b"SSH-2.0-OpenSSH_9\r\n\r\n".to_vec(),
            false,
            PROTOCOL,
        ),
        ("nul bytes", vec![0; 300], false, PROTOCOL),
        ("no reply at all", Vec::new(), false, ABRUPT),
        (
            "cut mid head",
            b"HTTP/1.1 101 Switching Pro".to_vec(),
            false,
            ABRUPT,
        ),
        (
            "http 1.0",
            b"HTTP/1.0 101 X\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n".to_vec(),
            false,
            PROTOCOL,
        ),
        (
            "bad header name",
            b"HTTP/1.1 101 X\r\nUp grade: websocket\r\n\r\n".to_vec(),
            false,
            PROTOCOL,
        ),
    ];
    for (name, bytes, endless, expected) in cases {
        let peer = peer(move |stream, _| {
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
            if endless {
                // Never ends the line; stops when the client gives up.
                for _ in 0..2000 {
                    if stream.write_all(&[b'a'; 512]).is_err() {
                        break;
                    }
                    let _ = stream.flush();
                }
            }
        });
        let (outcome, elapsed, _, _) = client(&peer, small);
        let _ = peer.server.join();
        let failure = outcome.err();
        assert!(
            expected
                .iter()
                .any(|allowed| failure == network(allowed.clone())),
            "{name}: {failure:?}"
        );
        assert!(elapsed < Duration::from_secs(3), "{name}: {elapsed:?}");
    }
}

#[test]
fn a_slow_dripped_or_silent_reply_is_cut_off_at_the_handshake_limit() {
    let limits = Limits {
        connect: Duration::from_millis(700),
        ..Limits::default()
    };
    for drip in [true, false] {
        let peer = peer(move |stream, key| {
            if drip {
                // A valid reply, but a byte every 60 ms: far over the limit.
                let reply = upgrade_reply(key, "HTTP/1.1 101 Switching Protocols", &GOOD);
                for byte in reply {
                    if stream.write_all(&[byte]).is_err() || stream.flush().is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(60));
                }
            } else {
                std::thread::sleep(Duration::from_millis(2500));
            }
        });
        let (outcome, elapsed, _, _) = client(&peer, limits);
        let _ = peer.server.join();
        assert_eq!(outcome.err(), network(Failure::TimedOut), "drip {drip}");
        assert!(
            elapsed >= Duration::from_millis(600) && elapsed < Duration::from_millis(1800),
            "drip {drip}: {elapsed:?}"
        );
    }
}

#[test]
fn a_frame_bomb_sent_with_the_reply_is_refused_at_the_first_receive() {
    for tail in [
        // 2^63, u64::MAX and one over the bound; then a header cut short.
        vec![0x81, 127, 0x80, 0, 0, 0, 0, 0, 0, 0],
        vec![0x81, 127, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
        vec![0x81, 127, 0, 0, 0, 0, 0, 0x10, 0, 1],
    ] {
        let peer = peer(move |stream, key| {
            let mut bytes = upgrade_reply(key, "HTTP/1.1 101 Switching Protocols", &GOOD);
            bytes.extend_from_slice(&tail);
            let _ = stream.write_all(&bytes);
            let _ = stream.flush();
            std::thread::sleep(Duration::from_millis(300));
        });
        let (outcome, _, _, _) = client(&peer, Limits::default());
        let (_, mut receiver) = {
            let (sender, receiver) = outcome.expect("the upgrade itself is valid");
            (sender, receiver)
        };
        let received =
            run(async { tokio::time::timeout(Duration::from_secs(2), receiver.receive()).await });
        assert_eq!(
            received.expect("no wait for a body").err(),
            Some(Failure::TooLarge)
        );
        let _ = peer.server.join();
    }
}

#[test]
fn revoking_during_the_handshake_ends_it_at_once_and_writes_nothing_more() {
    let peer = peer(|_, _| std::thread::sleep(Duration::from_millis(1500)));
    let opening = opening(peer.port, peer.root.clone(), Some("sk-synthetic"));
    let record = Arc::new(Mutex::new(opening.request.record()));
    let started = Instant::now();
    let outcome = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(250));
            opening.boundary.authority().revoke(opening.share).unwrap();
        });
        run(opening.boundary.open_socket(
            opening.request,
            opening.process,
            opening.share,
            Arc::clone(&record),
        ))
    });
    assert_eq!(outcome.err(), network(Failure::Denied(Denial::Revoked)));
    assert!(
        started.elapsed() < Duration::from_millis(1200),
        "{:?}",
        started.elapsed()
    );
    let (head, extra) = peer.server.join().unwrap();
    assert_eq!(head.matches("GET ").count(), 1);
    assert_eq!(extra, 0);
}

#[test]
fn hostile_targets_and_urls_open_no_connection_and_read_no_credential() {
    for target in [
        "",
        "x",
        "/a b",
        "/a\r\nHost: evil.example",
        "/a\nb",
        "/\0",
        "/é",
        "?a=b\r\n\r\nGET /admin HTTP/1.1",
    ] {
        // Nothing listens on the port: any connection attempt would be counted.
        let opening = opening(9, Authority::new().root_der(), Some("sk-synthetic"));
        let destination = Destination::new(
            CLOUD_VOICE_DESTINATION,
            Endpoint::parse("https://127.0.0.1:9/v1/realtime").unwrap(),
            Locality::SelfHosted,
        )
        .unwrap()
        .with_credential("cloud-voice");
        let request = SocketRequest::new(
            &Session::new(Cancellation::default()),
            CLOUD_VOICE,
            "cloud-voice",
            microphone_labels(),
            destination,
            Retention::None,
            target.to_owned(),
        );
        let process = opening
            .boundary
            .authority()
            .grant(Permission::Process, request.operation(), future())
            .unwrap();
        let share = opening
            .boundary
            .authority()
            .grant(Permission::Share, request.operation(), future())
            .unwrap();
        let record = Arc::new(Mutex::new(request.record()));
        let outcome = run(opening
            .boundary
            .open_socket(request, process, share, record));
        assert_eq!(outcome.err(), network(Failure::Protocol), "{target:?}");
        assert_eq!(opening.boundary.connections(), 0, "{target:?}");
        assert!(opening.vault.reads.lock().unwrap().is_empty(), "{target:?}");
    }
}

#[test]
fn a_destination_url_cannot_carry_a_line_break_a_space_or_a_second_authority() {
    for url in [
        "https://voice.example\r\nX-Evil: 1/",
        "https://voice.example/v1\r\nHost: evil.example",
        "https://voice.example/v1%0d%0aHost:%20evil.example",
        "https://voice.example/a b",
        "https://voice.example/a%20b",
        "https://voice.example/%0a",
        "https://voice.example/..%2f",
        "https://voice.example/v1//x",
        "https://voice.example:80\r\n/",
        "https://voice example/",
        "https://voice.example%0d%0a/",
        "https://user:pw@voice.example/",
        "https://voice.example@evil.example/",
        "https://voice.example/#frag",
        "https://voice.example/?q=1",
        "https://[::1%0d]/",
        "https://voice.example/\u{7f}",
    ] {
        assert!(Endpoint::parse(url).is_err(), "{url:?} was accepted");
    }
    // Dot segments are resolved by the URL parser, never sent as written.
    let resolved = Endpoint::parse("https://voice.example/v1/../x").unwrap();
    assert_eq!(resolved.base_path(), "/x");
}
