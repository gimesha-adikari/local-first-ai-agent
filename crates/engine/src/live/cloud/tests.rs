//! Cloud voice sessions against a scripted server inside the process. No
//! socket is opened; synthetic audio, text and keys only.

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use agent_core::intelligence::Transmission;
use serde_json::{Value, json};
use storage::SqliteStore;
use tokio::sync::mpsc as queue;
use zeroize::Zeroizing;

use super::{
    provider::{LinkReceiver, LinkSender, Ticket},
    *,
};
use crate::{
    InferenceWorker,
    credentials::{CredentialFuture, CredentialSource},
    network::{
        BoundaryConfig, Failure,
        socket::{Incoming, SocketFailure},
    },
    policy::{Denial, Policy},
    tests::{Script, Scripted, Threads},
};

const KEY: &str = "sk-synthetic-cloud-voice";
const URL: &str = "wss://voice.example/v1/realtime";
const SPOKEN: &str = "synthetic reply words";
const PATIENCE: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Vault(Mutex<HashMap<CredentialKey, String>>);

impl CredentialSource for Vault {
    fn read(&self, key: &CredentialKey) -> CredentialFuture<Secret> {
        let value = self.0.lock().unwrap().get(key).cloned();
        Box::pin(async move {
            value
                .and_then(|value| Secret::new(Zeroizing::new(value)))
                .ok_or(CredentialError::Missing)
        })
    }

    fn status(&self, key: &CredentialKey) -> CredentialFuture<CredentialStatus> {
        let stored = self.0.lock().unwrap().contains_key(key);
        Box::pin(async move {
            Ok(if stored {
                CredentialStatus::Stored
            } else {
                CredentialStatus::Missing
            })
        })
    }

    fn delete(&self, key: &CredentialKey) -> CredentialFuture<()> {
        self.0.lock().unwrap().remove(key);
        Box::pin(async { Ok(()) })
    }

    fn store(&self, key: &CredentialKey, _name: &str, secret: Secret) -> CredentialFuture<()> {
        self.0
            .lock()
            .unwrap()
            .insert(key.clone(), secret.expose().to_owned());
        Box::pin(async { Ok(()) })
    }
}

fn engine_with(vault: Arc<Vault>) -> Engine {
    let worker = InferenceWorker::spawn(|| Scripted(Script::default())).unwrap();
    Engine::with_network(
        Arc::new(Threads),
        Arc::new(worker),
        SqliteStore::open_test_fixture(Path::new(":memory:")).unwrap(),
        ":memory:".into(),
        vault,
        BoundaryConfig::default(),
    )
    .unwrap()
}

fn engine() -> Engine {
    engine_with(Arc::default())
}

fn settings() -> CloudVoiceSettings {
    CloudVoiceSettings {
        url: URL.to_owned(),
        model: "synthetic-realtime-1".to_owned(),
        retention: ProviderRetention::ProviderPolicy,
        mode: VoiceMode::Speakers,
        cap_seconds: 600,
    }
}

fn grant(engine: &Engine, settings: CloudVoiceSettings) -> CloudVoiceGrant {
    engine
        .propose_cloud_voice(settings)
        .unwrap()
        .approve(UserGesture::confirmed())
}

#[derive(Debug, PartialEq)]
enum Sent {
    Text(Value),
    Ping,
    Pong(Vec<u8>),
    Close,
    Dropped,
}

enum Connect {
    Accept,
    Fail(SocketFailure),
    Hang,
}

struct MockLink {
    connect: Connect,
    policy: Arc<Policy>,
    incoming: queue::UnboundedReceiver<Result<Incoming, Failure>>,
    sent: mpsc::Sender<Sent>,
    blocked: Arc<AtomicBool>,
    grants: mpsc::Sender<(GrantId, GrantId)>,
}

struct MockSender {
    sent: mpsc::Sender<Sent>,
    blocked: Arc<AtomicBool>,
}

impl MockSender {
    async fn held(&self) {
        while self.blocked.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

impl LinkSender for MockSender {
    async fn text(&mut self, message: &str) -> Result<(), Failure> {
        self.held().await;
        let _ = self
            .sent
            .send(Sent::Text(serde_json::from_str(message).unwrap()));
        Ok(())
    }

    async fn ping(&mut self) -> Result<(), Failure> {
        let _ = self.sent.send(Sent::Ping);
        Ok(())
    }

    async fn pong(&mut self, payload: &[u8]) -> Result<(), Failure> {
        let _ = self.sent.send(Sent::Pong(payload.to_vec()));
        Ok(())
    }

    fn close_now(&mut self) {
        let _ = self.sent.send(Sent::Close);
    }
}

impl Drop for MockSender {
    fn drop(&mut self) {
        let _ = self.sent.send(Sent::Dropped);
    }
}

struct MockReceiver(queue::UnboundedReceiver<Result<Incoming, Failure>>);

impl LinkReceiver for MockReceiver {
    async fn receive(&mut self) -> Result<Incoming, Failure> {
        self.0.recv().await.unwrap_or(Err(Failure::Io))
    }
}

impl Link for MockLink {
    type Sender = MockSender;
    type Receiver = MockReceiver;

    async fn connect(self, ticket: Ticket) -> Result<(MockSender, MockReceiver), SocketFailure> {
        match self.connect {
            Connect::Accept => {}
            Connect::Fail(failure) => return Err(failure),
            Connect::Hang => {
                let _ = self.grants.send((ticket.process, ticket.share));
                std::future::pending().await
            }
        }
        // As the boundary does before the upgrade request.
        self.policy
            .commit(ticket.request.operation(), ticket.process, ticket.share)
            .map_err(Failure::from_denial)?;
        ticket.record.lock().unwrap().transmission = Transmission::Sent;
        let _ = self.grants.send((ticket.process, ticket.share));
        Ok((
            MockSender {
                sent: self.sent,
                blocked: self.blocked,
            },
            MockReceiver(self.incoming),
        ))
    }
}

/// The scripted server's side.
struct Server {
    to: Option<queue::UnboundedSender<Result<Incoming, Failure>>>,
    from: mpsc::Receiver<Sent>,
    blocked: Arc<AtomicBool>,
    grants: mpsc::Receiver<(GrantId, GrantId)>,
}

impl Server {
    fn new(engine: &Engine, connect: Connect) -> (MockLink, Self) {
        let (to, incoming) = queue::unbounded_channel();
        let (sent, from) = mpsc::channel();
        let (grants, granted) = mpsc::channel();
        let blocked = Arc::new(AtomicBool::new(false));
        (
            MockLink {
                connect,
                policy: Arc::clone(&engine.policy),
                incoming,
                sent,
                blocked: Arc::clone(&blocked),
                grants,
            },
            Self {
                to: Some(to),
                from,
                blocked,
                grants: granted,
            },
        )
    }

    fn item(&self, item: Result<Incoming, Failure>) {
        // A session that ended no longer listens.
        let _ = self.to.as_ref().unwrap().send(item);
    }

    fn raw(&self, message: &str) {
        self.item(Ok(Incoming::Message(Zeroizing::new(message.to_owned()))));
    }

    fn say(&self, message: Value) {
        self.raw(&message.to_string());
    }

    fn created(&self) {
        self.say(json!({"type": "session.created"}));
    }

    fn committed(&self) {
        self.say(json!({"type": "input_audio_buffer.committed"}));
    }

    fn started(&self, id: &str) {
        self.say(json!({"type": "response.created", "response": {"id": id}}));
    }

    /// `samples` samples of reply audio, all of value 1.
    fn audio(&self, id: &str, samples: usize) {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let bytes: Vec<u8> = std::iter::repeat_n(1i16.to_le_bytes(), samples)
            .flatten()
            .collect();
        self.say(json!({"type": "response.audio.delta", "response_id": id, "delta": STANDARD.encode(bytes)}));
    }

    fn words(&self, id: &str) {
        self.say(
            json!({"type": "response.audio_transcript.delta", "response_id": id, "delta": SPOKEN}),
        );
    }

    fn done(&self, id: &str) {
        self.say(json!({"type": "response.done", "response": {"id": id}}));
    }

    fn next(&self) -> Sent {
        loop {
            match self.from.recv_timeout(PATIENCE).expect("the client sends") {
                Sent::Ping => {}
                other => return other,
            }
        }
    }

    /// The type of the next message the client sends.
    fn expect(&self, kind: &str) -> Value {
        match self.next() {
            Sent::Text(message) => {
                assert_eq!(message["type"], kind, "{message}");
                message
            }
            other => panic!("expected {kind}, got {other:?}"),
        }
    }

    /// Everything still sent until the socket is dropped.
    fn rest(&self) -> Vec<Sent> {
        let mut rest = Vec::new();
        loop {
            match self.next() {
                Sent::Dropped => return rest,
                other => rest.push(other),
            }
        }
    }

    fn quiet(&self) -> bool {
        std::thread::sleep(Duration::from_millis(60));
        self.from.try_iter().all(|sent| sent == Sent::Ping)
    }
}

fn open_over(
    engine: &Engine,
    settings: CloudVoiceSettings,
    connect: Connect,
    timings: Timings,
) -> (CloudVoiceSession, Server) {
    let (link, server) = Server::new(engine, connect);
    let session = engine
        .open_cloud_voice_over(grant(engine, settings), || true, link, timings)
        .unwrap();
    (session, server)
}

/// A session the server accepted, with the indicator shown.
fn connected_with(
    engine: &Engine,
    settings: CloudVoiceSettings,
    timings: Timings,
) -> (CloudVoiceSession, Server) {
    let (session, server) = open_over(engine, settings, Connect::Accept, timings);
    server.created();
    server.expect("session.update");
    assert!(matches!(event(&session), CloudVoiceEvent::Connected));
    session.confirm_indicator();
    (session, server)
}

fn connected(engine: &Engine, mode: VoiceMode) -> (CloudVoiceSession, Server) {
    connected_with(
        engine,
        CloudVoiceSettings { mode, ..settings() },
        Timings::default(),
    )
}

fn event(session: &CloudVoiceSession) -> CloudVoiceEvent {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(PATIENCE, session.next_event())
                .await
                .expect("an event arrives")
                .expect("the session is open")
        })
}

/// Skip to the end of the session.
fn closed(session: &CloudVoiceSession) -> CloudVoiceReceipt {
    loop {
        if let CloudVoiceEvent::Closed(receipt) = event(session) {
            return *receipt;
        }
    }
}

fn until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !condition() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn phase(session: &CloudVoiceSession, expected: CloudVoicePhase) {
    until("the phase changes", || session.status().phase == expected);
}

fn switched_on(settings: CloudVoiceSettings) -> CloudVoiceConfig {
    CloudVoiceConfig {
        enabled: true,
        settings: Some(settings),
    }
}

#[test]
fn cloud_voice_is_off_until_the_person_saves_it_on() {
    let engine = engine();
    let initial = engine.cloud_voice_config().unwrap();
    assert!(!initial.enabled);
    assert!(initial.settings.is_none());
    let chosen = switched_on(settings());
    engine.save_cloud_voice_config(&chosen).unwrap();
    assert_eq!(engine.cloud_voice_config().unwrap(), chosen);
    // Saving settings grants nothing and opens nothing.
    assert!(engine.cloud_voice_receipts().is_empty());
    assert!(!engine.voice_turn_active());
}

#[test]
fn only_settings_the_engine_accepts_are_saved() {
    let engine = engine();
    let kept = switched_on(settings());
    engine.save_cloud_voice_config(&kept).unwrap();
    let plaintext = CloudVoiceSettings {
        url: "ws://voice.example.test/v1/realtime".into(),
        ..settings()
    };
    for enabled in [true, false] {
        assert_eq!(
            engine.save_cloud_voice_config(&CloudVoiceConfig {
                enabled,
                settings: Some(plaintext.clone()),
            }),
            Err(CloudVoiceConfigError::Settings(
                CloudVoiceSettingsError::NotSecure
            ))
        );
    }
    assert_eq!(
        engine.save_cloud_voice_config(&CloudVoiceConfig {
            enabled: true,
            settings: None,
        }),
        Err(CloudVoiceConfigError::Missing)
    );
    assert_eq!(engine.cloud_voice_config().unwrap(), kept);
    engine
        .save_cloud_voice_config(&CloudVoiceConfig::default())
        .unwrap();
    assert_eq!(
        engine.cloud_voice_config().unwrap(),
        CloudVoiceConfig::default()
    );
}

#[test]
fn the_saved_settings_have_no_place_for_a_key() {
    let saved = serde_json::to_value(switched_on(settings())).unwrap();
    assert_eq!(
        saved,
        json!({"enabled": true, "settings": {
            "url": URL, "model": "synthetic-realtime-1", "retention": "provider_policy",
            "mode": "speakers", "capSeconds": 600,
        }})
    );
    let mut extra = saved.clone();
    extra["settings"]["apiKey"] = json!("synthetic");
    assert!(serde_json::from_value::<CloudVoiceConfig>(extra).is_err());
    let mut extra = saved;
    extra["apiKey"] = json!("synthetic");
    assert!(serde_json::from_value::<CloudVoiceConfig>(extra).is_err());
}

#[test]
fn an_open_session_counts_as_voice_for_screen_work() {
    let engine = engine();
    assert!(!engine.voice_turn_active());
    let (session, _server) = connected(&engine, VoiceMode::Speakers);
    assert!(engine.voice_turn_active());
    session.stop();
    closed(&session);
    assert!(!engine.voice_turn_active());
}

/// `count` chunks of 20 ms of loud synthetic sound.
fn speak(session: &CloudVoiceSession, count: usize) -> bool {
    let mut interrupted = false;
    for _ in 0..count {
        interrupted |= session.send_audio(&[3000; 960]).unwrap().interrupted;
    }
    interrupted
}

/// One turn up to the first piece of the reply.
fn into_reply(session: &CloudVoiceSession, server: &Server, id: &str) -> u64 {
    speak(session, 5);
    for _ in 0..5 {
        server.expect("input_audio_buffer.append");
    }
    server.committed();
    phase(session, CloudVoicePhase::Thinking);
    server.started(id);
    server.audio(id, 2400);
    match event(session) {
        CloudVoiceEvent::Audio {
            generation,
            samples,
        } => {
            assert_eq!(samples.len(), 2400);
            generation
        }
        _ => panic!("expected reply audio"),
    }
}

#[test]
fn consent_discloses_the_destination_data_retention_and_limits() {
    let engine = engine();
    let proposal = engine
        .propose_cloud_voice(CloudVoiceSettings {
            cap_seconds: DEFAULT_CAP.as_secs(),
            ..settings()
        })
        .unwrap();
    let disclosure = proposal.disclosure();
    assert_eq!(disclosure.destination, URL);
    assert_eq!(disclosure.host, "voice.example");
    assert_eq!(disclosure.model, "synthetic-realtime-1");
    assert_eq!(disclosure.data, DATA_SENT);
    assert_eq!(disclosure.cap_seconds, 600);
    assert_eq!(disclosure.max_total_seconds, 3600);
    assert_eq!(disclosure.idle_seconds, 120);
    assert!(
        disclosure
            .retention_notice
            .contains("cannot check or delete")
    );
    assert!(disclosure.retention_notice.contains("may charge"));
    assert!(!disclosure.retention_notice.contains("30 days"));
    let openai = engine
        .propose_cloud_voice(CloudVoiceSettings {
            url: "wss://api.openai.com/v1/realtime".to_owned(),
            retention: ProviderRetention::None,
            ..settings()
        })
        .unwrap();
    let notice = &openai.disclosure().retention_notice;
    assert!(notice.contains("You declared") && notice.contains("up to 30 days"));
    // Proposing contacts nothing and registers nothing.
    assert_eq!(engine.network().connections(), 0);
    assert!(
        engine
            .policy
            .registered_destination(CLOUD_VOICE_DESTINATION)
            .is_none()
    );
}

#[test]
fn unsafe_or_incomplete_settings_are_refused() {
    use CloudVoiceSettingsError as E;
    let engine = engine();
    let refused = |change: &dyn Fn(&mut CloudVoiceSettings)| {
        let mut changed = settings();
        change(&mut changed);
        engine.propose_cloud_voice(changed).err()
    };
    for (url, expected) in [
        ("ws://voice.example/v1", E::NotSecure),
        ("https://voice.example/v1", E::Url),
        ("voice.example", E::Url),
        ("wss://user:key@voice.example/v1", E::Url),
        ("wss://voice.example/v1?model=x", E::Url),
        ("wss://192.168.1.4/v1", E::LocalAddress),
        ("wss://nas.local/v1", E::LocalAddress),
        ("wss://169.254.169.254/v1", E::Url),
    ] {
        assert_eq!(
            refused(&|s| s.url = url.to_owned()),
            Some(expected),
            "{url}"
        );
    }
    for model in ["", "a b", "m&x=1", "m#", &"m".repeat(129)] {
        assert_eq!(refused(&|s| s.model = model.to_owned()), Some(E::Model));
    }
    for cap in [0, 1801, u64::MAX] {
        assert_eq!(refused(&|s| s.cap_seconds = cap), Some(E::Cap));
    }
    assert_eq!(refused(&|s| s.cap_seconds = 1800), None);
    assert_eq!(
        refused(&|s| s.retention = ProviderRetention::Unknown),
        Some(E::UnknownRetention)
    );
}

#[test]
fn a_conversation_flows_and_ends_with_a_metadata_receipt() {
    let engine = engine();
    let (session, server) = connected(&engine, VoiceMode::Speakers);
    let status = session.status();
    assert_eq!(status.processing, "cloud");
    assert_eq!(status.phase, CloudVoicePhase::Listening);
    assert!(status.sending && status.remaining_ms > 590_000);

    speak(&session, 5);
    for _ in 0..5 {
        let sent = server.expect("input_audio_buffer.append");
        // 20 ms at 24 kHz PCM16 is 960 bytes.
        assert_eq!(sent["audio"].as_str().unwrap().len(), 1280);
    }
    server.committed();
    phase(&session, CloudVoicePhase::Thinking);
    // Speakers: nothing is sent while a reply is pending or playing.
    assert!(!session.wants_audio());
    assert!(!session.send_audio(&[3000; 960]).unwrap().sent);
    server.started("r1");
    server.words("r1");
    server.audio("r1", 20_000);
    server.done("r1");
    let generation = match event(&session) {
        CloudVoiceEvent::Text { generation, text } => {
            assert_eq!(text.as_str(), SPOKEN);
            generation
        }
        _ => panic!("expected text"),
    };
    // A long delta arrives in bounded pieces.
    for expected in [16_384, 3616] {
        assert!(matches!(
            event(&session),
            CloudVoiceEvent::Audio { generation: g, samples }
                if g == generation && samples.len() == expected
        ));
    }
    assert!(matches!(
        event(&session),
        CloudVoiceEvent::ResponseFinished { generation: g } if g == generation
    ));
    assert_eq!(session.status().phase, CloudVoicePhase::Speaking);
    assert!(session.is_current(generation));
    assert!(server.quiet());
    session.playback_drained(generation);
    phase(&session, CloudVoicePhase::Listening);
    server.expect("input_audio_buffer.clear");
    assert!(session.wants_audio());

    assert!(session.stop());
    let receipt = closed(&session);
    assert_eq!(server.rest(), [Sent::Close]);
    assert_eq!(receipt.stop_reason, CloudVoiceStop::UserStopped);
    assert_eq!(receipt.error, None);
    assert_eq!(receipt.destination_host, "voice.example");
    assert_eq!(receipt.model, "synthetic-realtime-1");
    assert_eq!(receipt.start_reason, "user_gesture");
    assert!(receipt.connected);
    assert_eq!(receipt.transmission, Transmission::Sent);
    assert_eq!(receipt.authorization.len(), 2);
    assert_eq!(receipt.turns, 1);
    assert_eq!(receipt.audio_sent_ms, 100);
    assert_eq!(receipt.audio_received_ms, 20_000 * 1000 / 24_000);
    assert_eq!(receipt.audio_unplayed_ms, 0);
    // The configuration, five pieces of audio and the clear.
    assert_eq!(receipt.messages_sent, 7);
    assert_eq!(receipt.messages_received, 6);
    assert!(receipt.bytes_sent > 6400 && receipt.bytes_received > 50_000);
    assert_eq!(receipt.labels, microphone_labels());
    assert_eq!(receipt.provider_retention, Retention::ProviderDeclared);
    assert!(receipt.duration_ms < 60_000);
    let recorded = serde_json::to_string(&receipt).unwrap();
    for private in [SPOKEN, KEY, "AQAB", "realtime?"] {
        assert!(!recorded.contains(private), "{private}");
    }
    assert_eq!(engine.cloud_voice_receipts().len(), 1);
    assert_eq!(engine.cloud_voice_receipts()[0].id, session.id());
    assert_eq!(session.receipt().unwrap().id, session.id());
    // Everything is released and refused afterwards.
    assert_eq!(
        session.send_audio(&[0; 960]).err(),
        Some(InputError::Closed)
    );
    assert!(!session.stop() && !session.interrupt());
    assert!(session.try_event().is_none());
    assert_eq!(session.status().phase, CloudVoicePhase::Stopped);
    assert!(
        engine
            .policy
            .registered_destination(CLOUD_VOICE_DESTINATION)
            .is_none()
    );
    let (again, _server) = connected(&engine, VoiceMode::Speakers);
    assert!(again.status().sending);
}

#[test]
fn nothing_is_heard_before_the_indicator_is_confirmed() {
    let engine = engine();
    let (session, server) = open_over(&engine, settings(), Connect::Accept, Timings::default());
    assert_eq!(session.status().phase, CloudVoicePhase::Connecting);
    assert!(!session.wants_audio());
    server.created();
    server.expect("session.update");
    phase(&session, CloudVoicePhase::Listening);
    assert!(!session.wants_audio() && !session.status().sending);
    assert_eq!(session.send_audio(&[3000; 960]), Ok(CloudAudio::default()));
    assert!(server.quiet());
    session.confirm_indicator();
    assert!(session.send_audio(&[3000; 960]).unwrap().sent);
    server.expect("input_audio_buffer.append");
    for size in [0, MAX_INPUT + 1] {
        assert_eq!(
            session.send_audio(&vec![0; size]),
            Err(InputError::InvalidSize)
        );
    }
}

#[test]
fn the_button_cancels_drops_queued_audio_and_ignores_the_rest() {
    let engine = engine();
    let (session, server) = connected(&engine, VoiceMode::Speakers);
    let generation = into_reply(&session, &server, "r1");
    server.audio("r1", 4800);
    server.words("r1");
    until("the reply is queued", || {
        session.shared.lock().counts.audio_received == 7200
    });
    assert!(session.interrupt());
    assert!(!session.is_current(generation));
    assert!(matches!(
        event(&session),
        CloudVoiceEvent::Interrupted { generation: g } if g == generation
    ));
    server.expect("response.cancel");
    server.expect("input_audio_buffer.clear");
    session.playback_discarded(1200);
    // Late pieces of the cancelled reply never reach the host.
    server.audio("r1", 2400);
    server.words("r1");
    server.done("r1");
    server.say(json!({"type": "error", "error": {"code": "response_cancel_not_active"}}));
    assert_eq!(session.status().phase, CloudVoicePhase::Listening);
    let next = into_reply(&session, &server, "r2");
    assert!(next > generation);
    assert!(session.interrupt());
    assert!(!session.is_current(next));
    session.stop();
    let receipt = closed(&session);
    assert_eq!(receipt.interruptions, 2);
    // 200 ms still queued, 50 ms the host held back and 100 ms that was late.
    assert_eq!(receipt.audio_unplayed_ms, 350);
}

#[test]
fn speaking_over_a_reply_interrupts_only_with_headphones() {
    let engine = engine();
    let (session, server) = connected(&engine, VoiceMode::Speakers);
    into_reply(&session, &server, "r1");
    assert!(!speak(&session, 10));
    assert!(server.quiet());
    session.stop();
    closed(&session);

    let (session, server) = connected(&engine, VoiceMode::Headphones);
    // The server ends the turn while the person's own detector still hears it.
    let generation = into_reply(&session, &server, "r1");
    assert!(session.status().sending);
    for _ in 0..10 {
        session.send_audio(&[0; 960]).unwrap();
        server.expect("input_audio_buffer.append");
    }
    assert!(speak(&session, 5), "speech over the reply interrupts it");
    assert!(!session.is_current(generation));
    assert!(matches!(
        event(&session),
        CloudVoiceEvent::Interrupted { .. }
    ));
    let mut kinds = Vec::new();
    while let Ok(Sent::Text(message)) = server.from.recv_timeout(Duration::from_millis(100)) {
        kinds.push(message["type"].as_str().unwrap().to_owned());
    }
    assert!(kinds.contains(&"response.cancel".to_owned()));
    // The interrupting words are the next turn: nothing clears them.
    assert!(!kinds.contains(&"input_audio_buffer.clear".to_owned()));
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| *kind == "input_audio_buffer.append")
            .count(),
        5
    );
    session.stop();
    assert_eq!(closed(&session).interruptions, 1);
}

#[test]
fn a_reply_interrupted_before_it_starts_is_cancelled_when_it_does() {
    let engine = engine();
    let (session, server) = connected(&engine, VoiceMode::Speakers);
    speak(&session, 5);
    for _ in 0..5 {
        server.expect("input_audio_buffer.append");
    }
    server.committed();
    phase(&session, CloudVoicePhase::Thinking);
    assert!(session.interrupt());
    server.expect("response.cancel");
    server.expect("input_audio_buffer.clear");
    server.started("late");
    server.expect("response.cancel");
    server.audio("late", 2400);
    server.done("late");
    assert!(matches!(
        event(&session),
        CloudVoiceEvent::Interrupted { .. }
    ));
    // The next turn is unaffected.
    into_reply(&session, &server, "r2");
}

#[test]
fn an_empty_or_text_only_reply_returns_to_listening() {
    let engine = engine();
    let (session, server) = connected(&engine, VoiceMode::Speakers);
    for (id, words) in [("empty", false), ("text", true)] {
        speak(&session, 1);
        server.expect("input_audio_buffer.append");
        server.committed();
        phase(&session, CloudVoicePhase::Thinking);
        server.started(id);
        if words {
            server.words(id);
        }
        server.done(id);
        phase(&session, CloudVoicePhase::Listening);
        server.expect("input_audio_buffer.clear");
    }
}

#[test]
fn every_failure_to_connect_ends_with_its_own_error_and_receipt() {
    use CloudVoiceError as E;
    let engine = engine();
    let network = SocketFailure::Network;
    let cases = [
        (
            network(Failure::Credential(CredentialError::Missing)),
            E::MissingKey,
        ),
        (
            network(Failure::Credential(CredentialError::Locked)),
            E::KeyringLocked,
        ),
        (
            network(Failure::Credential(CredentialError::Unavailable)),
            E::KeyringUnavailable,
        ),
        (SocketFailure::Status(401), E::Authentication),
        (SocketFailure::Status(403), E::Authentication),
        (SocketFailure::Status(429), E::RateLimited),
        (SocketFailure::Status(302), E::Refused),
        (SocketFailure::Status(500), E::Refused),
        (network(Failure::Resolve), E::Unreachable),
        (network(Failure::Connect), E::Unreachable),
        (network(Failure::Address), E::AddressRefused),
        (network(Failure::Tls), E::Tls),
        (network(Failure::TimedOut), E::TimedOut),
        (network(Failure::Protocol), E::Protocol),
    ];
    let count = cases.len();
    for (failure, expected) in cases {
        let (session, _server) = open_over(
            &engine,
            settings(),
            Connect::Fail(failure),
            Timings::default(),
        );
        let receipt = closed(&session);
        assert_eq!(receipt.error, Some(expected));
        assert_eq!(receipt.stop_reason, CloudVoiceStop::Error);
        assert!(!receipt.connected);
        assert_eq!(receipt.transmission, Transmission::Unsent);
    }
    assert_eq!(engine.cloud_voice_receipts().len(), count);
}

#[test]
fn a_revocation_noticed_by_the_transport_is_recorded_as_one() {
    let engine = engine();
    let revoked = || Failure::Denied(Denial::Revoked);
    let (session, _server) = open_over(
        &engine,
        settings(),
        Connect::Fail(SocketFailure::Network(revoked())),
        Timings::default(),
    );
    let receipt = closed(&session);
    assert_eq!(receipt.stop_reason, CloudVoiceStop::Revoked);
    assert_eq!(receipt.error, None);

    let (session, server) = open_over(&engine, settings(), Connect::Accept, Timings::default());
    server.item(Err(revoked()));
    assert_eq!(closed(&session).stop_reason, CloudVoiceStop::Revoked);
    assert_eq!(server.rest(), []);
}

#[test]
fn server_errors_bad_messages_and_lost_connections_end_the_session() {
    use CloudVoiceError as E;
    let engine = engine();
    let error = |code: &str| {
        Ok(Incoming::Message(Zeroizing::new(
            json!({"type": "error", "error": {"code": code, "message": SPOKEN}}).to_string(),
        )))
    };
    let message = |text: &str| Ok(Incoming::Message(Zeroizing::new(text.to_owned())));
    let long = json!({"type": "response.text.delta", "delta": "a".repeat(70_000)}).to_string();
    for (item, expected) in [
        (error("rate_limit_exceeded"), E::RateLimited),
        (error("invalid_api_key"), E::Authentication),
        (error("anything_else"), E::Provider),
        (message("{"), E::Protocol),
        (
            message(r#"{"type":"response.audio.delta","delta":"!"}"#),
            E::Protocol,
        ),
        (message(&long), E::Oversized),
        (Err(Failure::TooLarge), E::Oversized),
        (Err(Failure::Protocol), E::Protocol),
        (Err(Failure::Io), E::Disconnected),
        (Err(Failure::TimedOut), E::TimedOut),
    ] {
        // Before the session exists, and in the middle of a reply.
        for midway in [false, true] {
            let (session, server) = if midway {
                let (session, server) = connected(&engine, VoiceMode::Speakers);
                into_reply(&session, &server, "r1");
                (session, server)
            } else {
                open_over(&engine, settings(), Connect::Accept, Timings::default())
            };
            server.item(match &item {
                Ok(Incoming::Message(text)) => Ok(Incoming::Message(text.clone())),
                Err(failure) => Err(failure.clone()),
                Ok(_) => unreachable!(),
            });
            let receipt = closed(&session);
            assert_eq!(receipt.error, Some(expected), "midway {midway}");
            assert_eq!(receipt.stop_reason, CloudVoiceStop::Error);
            assert_eq!(receipt.connected, midway);
            assert!(!serde_json::to_string(&receipt).unwrap().contains(SPOKEN));
            assert_eq!(server.rest().last(), Some(&Sent::Close));
            assert!(!session.wants_audio());
        }
    }
}

#[test]
fn a_server_that_closes_ends_the_session_without_an_error() {
    let engine = engine();
    for midway in [false, true] {
        let (session, server) = if midway {
            connected(&engine, VoiceMode::Speakers)
        } else {
            open_over(&engine, settings(), Connect::Accept, Timings::default())
        };
        server.item(Ok(Incoming::Close));
        let receipt = closed(&session);
        assert_eq!(receipt.stop_reason, CloudVoiceStop::ProviderClosed);
        assert_eq!(receipt.error, None);
        assert_eq!(server.rest().last(), Some(&Sent::Close));
        // A second close from either side changes nothing.
        server.item(Ok(Incoming::Close));
        assert!(!session.stop());
        assert!(session.try_event().is_none());
    }
    assert_eq!(engine.cloud_voice_receipts().len(), 2);
}

#[test]
fn unknown_events_are_counted_and_pings_are_answered() {
    let engine = engine();
    let (session, server) = open_over(&engine, settings(), Connect::Accept, Timings::default());
    server.say(json!({"type": "something.new", "payload": {"cap_seconds": 99999}}));
    server.created();
    server.expect("session.update");
    server.say(json!({"type": "session.updated"}));
    server.item(Ok(Incoming::Ping(b"are you there".to_vec())));
    assert_eq!(server.next(), Sent::Pong(b"are you there".to_vec()));
    server.item(Ok(Incoming::Pong));
    assert!(matches!(event(&session), CloudVoiceEvent::Connected));
    assert!(session.status().remaining_ms <= 600_000);
    session.stop();
    assert_eq!(closed(&session).unknown_events, 2);
}

#[test]
fn a_reply_before_the_session_exists_is_a_protocol_error() {
    let engine = engine();
    let (session, server) = open_over(&engine, settings(), Connect::Accept, Timings::default());
    server.audio("r1", 10);
    assert_eq!(closed(&session).error, Some(CloudVoiceError::Protocol));
}

#[test]
fn a_slow_server_is_tolerated_within_bounds_only() {
    let engine = engine();
    let patient = Timings {
        created: Duration::from_millis(600),
        silence: Duration::from_millis(900),
        ping: Duration::from_millis(30),
        ..Timings::default()
    };
    let (session, server) = open_over(&engine, settings(), Connect::Accept, patient);
    std::thread::sleep(Duration::from_millis(150));
    server.created();
    assert!(matches!(event(&session), CloudVoiceEvent::Connected));
    // A quiet connection is pinged, and silence ends it.
    until("a ping is sent", || {
        server.from.try_iter().any(|sent| sent == Sent::Ping)
    });
    let receipt = closed(&session);
    assert_eq!(receipt.error, Some(CloudVoiceError::TimedOut));
    assert!(receipt.duration_ms >= 900);

    let hurried = Timings {
        created: Duration::from_millis(80),
        ..Timings::default()
    };
    let (session, server) = open_over(&engine, settings(), Connect::Accept, hurried);
    let receipt = closed(&session);
    assert_eq!(receipt.error, Some(CloudVoiceError::TimedOut));
    assert!(!receipt.connected);
    drop(server);
}

#[test]
fn a_host_that_stops_taking_events_holds_the_reader_and_then_ends_it() {
    let engine = engine();
    let (session, server) = connected(&engine, VoiceMode::Speakers);
    server.committed();
    server.started("r1");
    for _ in 0..80 {
        server.words("r1");
    }
    server.done("r1");
    std::thread::sleep(Duration::from_millis(200));
    // The queue is full and no further message has been read.
    assert!(session.shared.lock().counts.messages_received <= 36);
    for _ in 0..80 {
        assert!(matches!(event(&session), CloudVoiceEvent::Text { .. }));
    }
    assert!(matches!(
        event(&session),
        CloudVoiceEvent::ResponseFinished { .. }
    ));
    session.stop();
    closed(&session);

    let impatient = Timings {
        stall: Duration::from_millis(100),
        ..Timings::default()
    };
    let (session, server) = connected_with(&engine, settings(), impatient);
    server.started("r1");
    for _ in 0..40 {
        server.words("r1");
    }
    until("the session ends", || !session.control().is_active());
    assert_eq!(
        closed(&session).error,
        Some(CloudVoiceError::ConsumerStalled)
    );
}

#[test]
fn a_connection_that_cannot_keep_up_loses_new_audio_and_counts_it() {
    let engine = engine();
    let (session, server) = connected(&engine, VoiceMode::Speakers);
    server.blocked.store(true, Ordering::Release);
    session.send_audio(&[0; 960]).unwrap();
    // Wait until the writer holds the first piece.
    until("the writer is busy", || {
        session.shared.lock().nothing_queued()
    });
    let sent = (0..80)
        .filter(|_| session.send_audio(&[0; 960]).unwrap().sent)
        .count();
    assert_eq!(sent, 50);
    server.blocked.store(false, Ordering::Release);
    for _ in 0..51 {
        server.expect("input_audio_buffer.append");
    }
    session.stop();
    let receipt = closed(&session);
    assert_eq!(receipt.input_gaps, 30);
    assert_eq!(receipt.audio_sent_ms, 51 * 20);
}

#[derive(Debug, Clone, Copy)]
enum Stage {
    Connecting,
    Waiting,
    Listening,
    Thinking,
    Speaking,
}

#[derive(Debug, Clone, Copy)]
enum Ending {
    Stop,
    Cancel,
    Revoke,
    RevokeGrant,
    SourceLost,
    Sleep,
}

#[test]
fn every_phase_can_be_ended_in_every_way() {
    let engine = engine();
    for stage in [
        Stage::Connecting,
        Stage::Waiting,
        Stage::Listening,
        Stage::Thinking,
        Stage::Speaking,
    ] {
        for ending in [
            Ending::Stop,
            Ending::Cancel,
            Ending::Revoke,
            Ending::RevokeGrant,
            Ending::SourceLost,
            Ending::Sleep,
        ] {
            // Until the session exists, only the real transport watches the
            // grants. The scripted one does not.
            if matches!(
                (stage, ending),
                (Stage::Connecting | Stage::Waiting, Ending::RevokeGrant)
            ) {
                continue;
            }
            let connect = match stage {
                Stage::Connecting => Connect::Hang,
                _ => Connect::Accept,
            };
            let awake = Arc::new(AtomicBool::new(true));
            let health = Arc::clone(&awake);
            let (link, server) = Server::new(&engine, connect);
            let session = engine
                .open_cloud_voice_over(
                    grant(&engine, settings()),
                    move || health.load(Ordering::Acquire),
                    link,
                    Timings::default(),
                )
                .unwrap();
            let (process, share) = server.grants.recv_timeout(PATIENCE).unwrap();
            if !matches!(stage, Stage::Connecting | Stage::Waiting) {
                server.created();
                server.expect("session.update");
                assert!(matches!(event(&session), CloudVoiceEvent::Connected));
                session.confirm_indicator();
                match stage {
                    Stage::Thinking => {
                        server.committed();
                        phase(&session, CloudVoicePhase::Thinking);
                    }
                    Stage::Speaking => {
                        into_reply(&session, &server, "r1");
                        server.audio("r1", 2400);
                    }
                    _ => {}
                }
            }
            let expected = match ending {
                Ending::Stop => {
                    assert!(session.stop());
                    CloudVoiceStop::UserStopped
                }
                Ending::Cancel => {
                    assert!(session.control().cancel());
                    CloudVoiceStop::Cancelled
                }
                Ending::Revoke => {
                    assert!(session.control().revoke());
                    CloudVoiceStop::Revoked
                }
                Ending::RevokeGrant => {
                    // Whichever grant is withdrawn, the session ends.
                    let id = if matches!(stage, Stage::Thinking) {
                        process
                    } else {
                        share
                    };
                    engine.policy.revoke(id).unwrap();
                    CloudVoiceStop::Revoked
                }
                Ending::SourceLost => {
                    assert!(session.control().source_ended());
                    CloudVoiceStop::SourceEnded
                }
                Ending::Sleep => {
                    awake.store(false, Ordering::Release);
                    CloudVoiceStop::Cancelled
                }
            };
            until("the session ends", || !session.control().is_active());
            // Nothing is accepted from the moment it ends.
            assert!(!session.wants_audio());
            assert_eq!(
                session.send_audio(&[0; 960]).err(),
                Some(InputError::Closed)
            );
            assert!(matches!(
                session.try_event(),
                None | Some(CloudVoiceEvent::Closed(_))
            ));
            until("the receipt exists", || session.receipt().is_some());
            let receipt = session.receipt().unwrap();
            assert_eq!(receipt.stop_reason, expected, "{stage:?} {ending:?}");
            assert_eq!(receipt.error, None, "{stage:?} {ending:?}");
            if !matches!(stage, Stage::Connecting) {
                let rest = server.rest();
                let goodbye = rest.contains(&Sent::Close);
                assert_eq!(
                    goodbye,
                    matches!(ending, Ending::Stop),
                    "{stage:?} {ending:?} {rest:?}"
                );
            }
        }
    }
    assert_eq!(engine.cloud_voice_receipts().len(), 28);
}

#[test]
fn dropping_the_handle_ends_the_session_and_still_records_it() {
    let engine = engine();
    let (session, server) = connected(&engine, VoiceMode::Speakers);
    drop(session);
    assert_eq!(server.rest(), []);
    until("the receipt exists", || {
        !engine.cloud_voice_receipts().is_empty()
    });
    assert_eq!(
        engine.cloud_voice_receipts()[0].stop_reason,
        CloudVoiceStop::Cancelled
    );
}

#[test]
fn the_session_ends_at_its_cap_unless_a_new_gesture_renews_it() {
    let engine = engine();
    let short = || CloudVoiceSettings {
        cap_seconds: 1,
        ..settings()
    };
    let (session, server) = connected_with(&engine, short(), Timings::default());
    let started = Instant::now();
    let receipt = closed(&session);
    assert_eq!(receipt.stop_reason, CloudVoiceStop::LeaseCap);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!((800..2000).contains(&receipt.duration_ms));
    server.rest();
    assert_eq!(
        session.renew(UserGesture::confirmed(), DEFAULT_CAP),
        Err(Denial::Expired)
    );

    let stale = UserGesture::confirmed();
    let (session, server) = open_over(&engine, short(), Connect::Accept, Timings::default());
    assert_eq!(
        session.renew(UserGesture::confirmed(), DEFAULT_CAP),
        Err(Denial::Unavailable),
        "only a connected session renews"
    );
    server.created();
    assert!(matches!(event(&session), CloudVoiceEvent::Connected));
    assert_eq!(session.renew(stale, DEFAULT_CAP), Err(Denial::Scope));
    assert_eq!(
        session.renew(UserGesture::confirmed(), Duration::ZERO),
        Err(Denial::Scope)
    );
    session
        .renew(UserGesture::confirmed(), Duration::from_secs(7200))
        .unwrap();
    let remaining = session.status().remaining_ms;
    assert!((1_790_000..=1_800_000).contains(&remaining), "{remaining}");
    // Past the first cap, the session and its grants are still live.
    std::thread::sleep(Duration::from_millis(1300));
    assert!(session.control().is_active());
    server.committed();
    phase(&session, CloudVoicePhase::Thinking);
    session.stop();
    assert_eq!(closed(&session).renewals, 1);
}

#[test]
fn no_renewal_passes_an_hour_from_the_start() {
    let started = Instant::now();
    let minutes = |count: u64| Duration::from_secs(count * 60);
    let at = |elapsed: u64, asked: u64| {
        let now = started + minutes(elapsed);
        renewed(started, now, minutes(asked), now).map(|until| (until - started).as_secs() / 60)
    };
    assert_eq!(at(5, 10), Ok(15));
    assert_eq!(at(5, 90), Ok(35));
    assert_eq!(at(45, 30), Ok(60));
    assert_eq!(at(59, 1), Ok(60));
    assert_eq!(at(60, 10), Err(Denial::Expired));
    assert_eq!(at(70, 10), Err(Denial::Expired));
}

#[test]
fn nobody_speaking_ends_the_session() {
    let engine = engine();
    let (session, server) = connected_with(
        &engine,
        settings(),
        Timings::idle_after(Duration::from_millis(200)),
    );
    // Silence is not speech.
    for _ in 0..5 {
        session.send_audio(&[0; 960]).unwrap();
    }
    let receipt = closed(&session);
    assert_eq!(receipt.stop_reason, CloudVoiceStop::IdleTimeout);
    assert!(receipt.duration_ms < 5000);
    assert_eq!(server.rest().last(), Some(&Sent::Close));
}

#[test]
fn one_grant_opens_one_session_and_refusals_are_recorded() {
    let engine = engine();
    let (first, _server) = connected(&engine, VoiceMode::Speakers);
    let (link, _unused) = Server::new(&engine, Connect::Accept);
    assert_eq!(
        engine
            .open_cloud_voice_over(
                grant(&engine, settings()),
                || true,
                link,
                Timings::default()
            )
            .err(),
        Some(LiveOpenError::Busy)
    );
    assert!(first.status().sending, "the running session is unaffected");
    assert!(
        engine
            .policy
            .registered_destination(CLOUD_VOICE_DESTINATION)
            .is_some()
    );
    first.stop();
    closed(&first);

    let old = grant(
        &engine,
        CloudVoiceSettings {
            cap_seconds: 1,
            ..settings()
        },
    );
    std::thread::sleep(Duration::from_millis(1100));
    let (link, server) = Server::new(&engine, Connect::Accept);
    assert_eq!(
        engine
            .open_cloud_voice_over(old, || true, link, Timings::default())
            .err(),
        Some(LiveOpenError::Denied(Denial::Expired))
    );
    assert!(server.grants.try_recv().is_err(), "nothing was attempted");
    let receipts = engine.cloud_voice_receipts();
    let refused: Vec<_> = receipts
        .iter()
        .filter(|receipt| receipt.stop_reason == CloudVoiceStop::NotOpened)
        .collect();
    assert_eq!(refused.len(), 2);
    assert!(refused.iter().all(|r| {
        r.transmission == Transmission::Unsent && !r.connected && r.authorization.is_empty()
    }));
    // The failed attempts hold nothing.
    connected(&engine, VoiceMode::Speakers);
}

#[test]
fn only_the_latest_receipts_are_kept() {
    let engine = engine();
    for _ in 0..35 {
        let (session, _server) = open_over(
            &engine,
            settings(),
            Connect::Fail(SocketFailure::Status(500)),
            Timings::default(),
        );
        closed(&session);
    }
    let receipts = engine.cloud_voice_receipts();
    assert_eq!(receipts.len(), 32);
    assert!(receipts.windows(2).all(|pair| pair[0].id < pair[1].id));
}

/// Through the application's own transport, which stops before resolving.
#[test]
fn without_a_key_nothing_is_contacted_and_local_voice_is_not_started() {
    let engine = engine();
    let session = engine
        .open_cloud_voice(grant(&engine, settings()), || true)
        .unwrap();
    let receipt = closed(&session);
    assert_eq!(receipt.error, Some(CloudVoiceError::MissingKey));
    assert_eq!(receipt.transmission, Transmission::Unsent);
    assert_eq!(engine.network().connections(), 0);
    assert!(!engine.live_slots.voice_held());
    assert!(CloudVoiceError::MissingKey.message().contains("No key"));
}

#[test]
fn the_key_is_stored_for_one_exact_server() {
    let vault = Arc::new(Vault::default());
    let engine = engine_with(Arc::clone(&vault));
    let status = |url: &str| futures_executor::block_on(engine.cloud_voice_key_status(url));
    assert_eq!(status(URL), Ok(CredentialStatus::Missing));
    let secret = Secret::new(Zeroizing::new(KEY.to_owned())).unwrap();
    futures_executor::block_on(engine.store_cloud_voice_key(URL, secret)).unwrap();
    assert_eq!(status(URL), Ok(CredentialStatus::Stored));
    assert_eq!(
        status("wss://voice.example:8443/v1/realtime"),
        Ok(CredentialStatus::Missing)
    );
    let keys: Vec<_> = vault.0.lock().unwrap().keys().cloned().collect();
    assert_eq!(keys[0].provider, "cloud-voice");
    assert_eq!(keys[0].origin, "https://voice.example:443");
    assert_eq!(
        status("ws://voice.example"),
        Err(CloudVoiceKeyError::Settings(
            CloudVoiceSettingsError::NotSecure
        ))
    );
    futures_executor::block_on(engine.delete_cloud_voice_key(URL)).unwrap();
    assert_eq!(status(URL), Ok(CredentialStatus::Missing));
}
