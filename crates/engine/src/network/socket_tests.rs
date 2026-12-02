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
            limits: Limits::default(),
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
