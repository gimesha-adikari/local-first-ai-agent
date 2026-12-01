//! Sessions here are real engine sessions that never reach a server: their key
//! read fails, or never answers. No audio device is opened.

use std::{path::Path, thread};

use agent_core::provider::ProviderRetention;
use engine::{
    BackgroundTask, BlockingTask, Platform,
    credentials::{CredentialFuture, CredentialKey, CredentialSource, Secret},
    live::{cloud::CloudVoiceSettings, voice::VoiceMode},
    network::BoundaryConfig,
};

use super::*;

const URL: &str = "wss://voice.example.test/v1/realtime";
const PATIENCE: Duration = Duration::from_secs(10);

struct Host;

impl Platform for Host {
    fn spawn_blocking(&self, task: BlockingTask) {
        drop(thread::spawn(task));
    }

    fn spawn(&self, task: BackgroundTask) {
        drop(tauri::async_runtime::spawn(task));
    }

    fn available_memory(&self) -> Option<u64> {
        None
    }
}

/// A key store that never answers, so a session stays connecting.
struct Silent;

impl CredentialSource for Silent {
    fn read(&self, _: &CredentialKey) -> CredentialFuture<Secret> {
        Box::pin(std::future::pending())
    }

    fn status(&self, _: &CredentialKey) -> CredentialFuture<CredentialStatus> {
        Box::pin(std::future::pending())
    }

    fn delete(&self, _: &CredentialKey) -> CredentialFuture<()> {
        Box::pin(std::future::pending())
    }
}

fn worker() -> Arc<inference::InferenceWorker> {
    Arc::new(inference::InferenceWorker::spawn(inference::LlamaProvider::default).unwrap())
}

fn store() -> storage::SqliteStore {
    storage::SqliteStore::open_test_fixture(Path::new(":memory:")).unwrap()
}

/// An engine without secure storage: every session fails to get its key.
fn without_storage() -> Engine {
    Engine::new(Arc::new(Host), worker(), store(), ":memory:".into()).unwrap()
}

fn waiting() -> Engine {
    Engine::with_network(
        Arc::new(Host),
        worker(),
        store(),
        ":memory:".into(),
        Arc::new(Silent),
        BoundaryConfig::default(),
    )
    .unwrap()
}

fn settings() -> CloudVoiceSettings {
    CloudVoiceSettings {
        url: URL.into(),
        model: "synthetic-realtime-1".into(),
        retention: ProviderRetention::ProviderPolicy,
        mode: VoiceMode::Speakers,
        cap_seconds: 600,
    }
}

fn proposal(engine: &Engine) -> CloudVoiceProposal {
    engine.propose_cloud_voice(settings()).unwrap()
}

fn run_on(engine: &Engine) -> Arc<Run> {
    let proposal = proposal(engine);
    let terms = Terms::of(proposal.disclosure());
    let session = super::super::open(engine, proposal.approve(UserGesture::confirmed())).unwrap();
    Arc::new(Run::new(session, terms))
}

fn desk_with(run: &Arc<Run>) -> CloudDesk {
    let desk = CloudDesk::default();
    desk.set(run.clone());
    desk
}

fn snapshot(run: &Run) -> serde_json::Value {
    serde_json::to_value(run.snapshot()).unwrap()
}

fn microphone() -> Microphone {
    // No such source exists; a session that never listens never opens it.
    Microphone {
        graph: 0,
        serial: u64::MAX,
    }
}

const COMMANDS: [&str; 13] = [
    "cloud_voice_settings",
    "cloud_voice_settings_save",
    "cloud_voice_key_status",
    "cloud_voice_key_enter",
    "cloud_voice_key_delete",
    "cloud_voice_propose",
    "cloud_voice_discard",
    "cloud_voice_approve",
    "cloud_voice_start",
    "cloud_voice_update",
    "cloud_voice_control",
    "cloud_voice_renew",
    "cloud_voice_receipts",
];

#[test]
fn every_command_is_registered_and_granted_to_the_main_window_alone() {
    let build = include_str!("../../../build.rs");
    let main = include_str!("../../main.rs");
    let source = include_str!("../commands.rs");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("capabilities");
    let capabilities: Vec<(String, serde_json::Value)> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, serde_json::from_str(&text).unwrap())
        })
        .collect();
    assert!(capabilities.len() >= 4);
    for command in COMMANDS {
        assert!(build.contains(&format!("\"{command}\",")), "{command}");
        assert!(
            main.contains(&format!("cloud_voice::commands::{command},")),
            "{command}"
        );
        let permission = format!("allow-{}", command.replace('_', "-"));
        for (name, capability) in &capabilities {
            let granted = capability["permissions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value.as_str() == Some(permission.as_str()));
            assert_eq!(granted, name == "main.json", "{command} in {name}");
            if name == "main.json" {
                assert_eq!(capability["windows"], serde_json::json!(["main"]));
            }
        }
    }
    // Nothing is a command without being listed above.
    assert_eq!(source.matches("#[tauri::command]").count(), COMMANDS.len());
    assert_eq!(build.matches("\"cloud_voice_").count(), COMMANDS.len());
    // Each one also checks the window itself.
    assert_eq!(
        source.matches("main_window(window.label())?;").count(),
        COMMANDS.len()
    );
}

#[test]
fn other_microphone_features_refuse_before_they_take_the_focus() {
    // A native question or a new window would revoke the running session, so
    // each of these has to refuse first.
    let after = |source: &'static str, start: &str| &source[source.find(start).unwrap()..];
    let local = after(
        include_str!("../../live_voice.rs"),
        "async fn voice_conversation_start(",
    );
    assert!(local.find("speech.cloud_free()?;").unwrap() < local.find("confirm(").unwrap());
    for command in ["fn captions_open(", "fn interpreter_open("] {
        let body = after(include_str!("../../captions.rs"), command);
        assert!(
            body.find("cloud_free()?;").unwrap() < body.find("open_audio_window(").unwrap(),
            "{command}"
        );
        assert!(body.find("cloud_free()?;").unwrap() < body.find("#[cfg(not(").unwrap());
    }
}

#[test]
fn a_cloud_session_takes_the_microphone_as_cloud() {
    let source = include_str!("../commands.rs");
    assert!(source.contains("let capture = speech.capture_cloud()?;"));
}

#[test]
fn only_the_main_window_may_call() {
    assert!(main_window("main").is_ok());
    for label in ["panel", "captions", "interpreter", ""] {
        assert_eq!(
            main_window(label).unwrap_err().code,
            ErrorCode::PolicyDenied
        );
    }
}

#[test]
fn the_question_asked_before_a_session_carries_the_whole_disclosure() {
    let engine = without_storage();
    let proposal = proposal(&engine);
    let disclosure = proposal.disclosure();
    let text = consent_text(disclosure);
    for part in [
        disclosure.destination.as_str(),
        disclosure.model.as_str(),
        disclosure.data,
        disclosure.retention_notice.as_str(),
        "10 minutes",
        "2 minutes",
        "60 minutes",
    ] {
        assert!(text.contains(part), "{part} missing from {text}");
    }
}

#[test]
fn the_dialog_shows_percent_signs_instead_of_formatting_with_them() {
    assert_eq!(plain("100% of %s%n"), "100%% of %%s%%n");
}

#[test]
fn lengths_of_time_are_shown_in_whole_units() {
    assert_eq!(length(60), "1 minute");
    assert_eq!(length(600), "10 minutes");
    assert_eq!(length(90), "90 seconds");
    assert_eq!(length(1), "1 second");
}

#[test]
fn a_session_needs_a_proposal_that_was_asked_about_and_accepted() {
    let engine = without_storage();
    let now = Instant::now();
    let mut consent = Consent::default();
    assert!(consent.take(1, now).is_err());

    let id = consent.propose(proposal(&engine));
    // A proposal alone allows nothing.
    assert!(consent.take(id, now).is_err());
    assert!(consent.review(id + 1).is_err());
    let reviewed = consent.review(id).unwrap();
    // Being asked about is not being accepted, and is asked once.
    assert!(consent.take(id, now).is_err());
    assert!(consent.review(id).is_err());
    consent
        .approve(id, reviewed.approve(UserGesture::confirmed()), now)
        .unwrap();
    // Another number takes nothing and leaves the grant in place.
    assert!(consent.take(id + 1, now).is_err());
    let (_, terms) = consent.take(id, now).unwrap();
    assert_eq!(terms.host, "voice.example.test");
    assert_eq!(terms.cap, Duration::from_secs(600));
    // Used once.
    assert!(consent.take(id, now).is_err());
}

#[test]
fn an_approval_expires_and_changed_settings_withdraw_it() {
    let engine = without_storage();
    let now = Instant::now();
    let mut consent = Consent::default();
    let approved = |consent: &mut Consent| {
        let id = consent.propose(proposal(&engine));
        let reviewed = consent.review(id).unwrap();
        consent
            .approve(id, reviewed.approve(UserGesture::confirmed()), now)
            .unwrap();
        id
    };
    let id = approved(&mut consent);
    assert!(consent.take(id, now + GRANT_LIFE).is_err());
    assert!(consent.take(id, now).is_err(), "an expired grant is gone");

    let id = approved(&mut consent);
    consent.clear();
    assert!(consent.take(id, now).is_err());

    let id = approved(&mut consent);
    consent.discard(id + 1);
    consent.discard(id);
    assert!(consent.take(id, now).is_err());

    // Withdrawn while the question was open: the answer grants nothing.
    let id = consent.propose(proposal(&engine));
    let reviewed = consent.review(id).unwrap();
    consent.clear();
    assert!(
        consent
            .approve(id, reviewed.approve(UserGesture::confirmed()), now)
            .is_err()
    );
}

#[test]
fn a_key_is_reported_only_as_present_or_absent() {
    assert!(present(CredentialStatus::Stored).unwrap());
    assert!(!present(CredentialStatus::Missing).unwrap());
    for status in [CredentialStatus::Locked, CredentialStatus::Unavailable] {
        assert!(present(status).is_err());
    }
}

#[test]
fn requests_take_nothing_beyond_their_fields() {
    let start = serde_json::json!({"grant": 1, "graph": 2, "device": "3"});
    assert!(serde_json::from_value::<Start>(start.clone()).is_ok());
    let mut extra = start;
    extra["key"] = serde_json::json!("synthetic");
    assert!(serde_json::from_value::<Start>(extra).is_err());
    assert!(address("wss://voice.example.test").is_ok());
    assert!(address(&"a".repeat(MAX_URL + 1)).is_err());
}

#[test]
fn the_indicator_beat_renews_waits_or_revokes() {
    use RevocationSource::{IndicatorUnavailable, WindowUnfocused};
    // Shown and in front.
    assert_eq!(beat(false, None, true), Beat::Renew);
    assert_eq!(beat(true, None, true), Beat::Renew);
    // Before it first appears, the bridge's time limit decides.
    assert_eq!(beat(false, None, false), Beat::Wait);
    assert_eq!(beat(false, Some(WindowUnfocused), true), Beat::Wait);
    // Once shown, it has to stay.
    assert_eq!(beat(true, None, false), Beat::Lose(IndicatorUnavailable));
    assert_eq!(
        beat(true, Some(WindowUnfocused), true),
        Beat::Lose(WindowUnfocused)
    );
}

#[test]
fn a_reply_is_kept_in_memory_capped_and_replaced_by_the_next_one() {
    let mut view = View::default();
    let text = |generation, text: &str| CloudVoiceEvent::Text {
        generation,
        text: Zeroizing::new(text.to_owned()),
    };
    view.observe(CloudVoiceEvent::Connected);
    assert!(view.connected);
    view.observe(text(1, "synthetic "));
    view.observe(text(1, "reply"));
    assert_eq!(
        view.reply.as_ref().unwrap().text.as_str(),
        "synthetic reply"
    );
    // An interruption of another reply changes nothing.
    view.observe(CloudVoiceEvent::Interrupted { generation: 2 });
    assert!(!view.reply.as_ref().unwrap().interrupted);
    view.observe(CloudVoiceEvent::Interrupted { generation: 1 });
    assert!(view.reply.as_ref().unwrap().interrupted);
    view.observe(text(2, "next"));
    let reply = view.reply.as_ref().unwrap();
    assert_eq!((reply.text.as_str(), reply.interrupted), ("next", false));
    let long = "é".repeat(MAX_REPLY);
    view.observe(text(3, &long));
    view.observe(text(3, "more"));
    let kept = &view.reply.as_ref().unwrap().text;
    assert!(kept.len() <= MAX_REPLY && kept.len() >= MAX_REPLY - 1);
    assert!(long.starts_with(kept.as_str()));
    view.finish(None, None);
    assert!(view.finished);
    assert!(view.reply.is_none());
}

#[test]
fn each_ending_has_its_fixed_message() {
    use CloudVoiceStop as Stop;
    let local = "The selected microphone disconnected.";
    assert_eq!(ending(Stop::UserStopped, None, Some(local)), None);
    for (stop, expected) in [
        (
            Stop::LeaseCap,
            "The session's time ran out. Start again to continue.",
        ),
        (
            Stop::IdleTimeout,
            "No speech for two minutes, so the session ended.",
        ),
        (Stop::Revoked, "Microphone access was revoked."),
        (Stop::SourceEnded, local),
        (Stop::ProviderClosed, "The server ended the session."),
        (Stop::Cancelled, "Cloud voice ended."),
        (Stop::Error, "Cloud voice ended."),
        (Stop::NotOpened, "Cloud voice ended."),
    ] {
        assert_eq!(
            ending(stop, None, None).as_deref(),
            Some(expected),
            "{stop:?}"
        );
    }
    // The engine's message wins, then the local device's.
    let error = CloudVoiceError::MissingKey;
    assert_eq!(
        ending(Stop::Error, Some(error), Some(local)).as_deref(),
        Some(error.message())
    );
    assert_eq!(
        ending(
            Stop::Error,
            None,
            Some("The audio output was disconnected.")
        )
        .as_deref(),
        Some("The audio output was disconnected.")
    );
}

#[test]
fn a_session_without_its_key_ends_with_the_engines_message_and_a_receipt() {
    let engine = without_storage();
    let run = run_on(&engine);
    let speech = SpeechDesk::default();
    run_session(&run, microphone(), speech.capture().unwrap());
    let view = snapshot(&run);
    assert_eq!(view["phase"], "stopped");
    assert_eq!(view["sending"], false);
    assert_eq!(view["reply"], serde_json::Value::Null);
    assert_eq!(
        view["notice"],
        CloudVoiceError::KeyringUnavailable.message()
    );
    assert_eq!(view["receipt"]["stopReason"], "error");
    assert_eq!(view["receipt"]["transmission"], "unsent");
    // The microphone is free again.
    assert!(speech.capture().is_ok());
    assert_eq!(engine.cloud_voice_receipts().len(), 1);
}

#[test]
fn a_running_session_is_described_without_its_address_or_key() {
    let engine = waiting();
    let run = run_on(&engine);
    let view = snapshot(&run);
    assert_eq!(view["processing"], "cloud");
    assert_eq!(view["phase"], "connecting");
    assert_eq!(view["connected"], false);
    assert_eq!(view["paused"], false);
    assert_eq!(view["host"], "voice.example.test");
    assert_eq!(view["model"], "synthetic-realtime-1");
    assert_eq!(view["receipt"], serde_json::Value::Null);
    assert!(view["remainingMs"].as_u64().unwrap() > 0);
    assert!(!view.to_string().contains("/v1/realtime"));
    run.session.stop();
}

#[test]
fn stopping_leaves_no_message_and_the_desk_free() {
    let engine = waiting();
    let run = run_on(&engine);
    let desk = desk_with(&run);
    assert!(desk.is_active());
    let speech = SpeechDesk::default();
    let capture = speech.capture().unwrap();
    let running = {
        let run = run.clone();
        thread::spawn(move || run_session(&run, microphone(), capture))
    };
    desk.control(run.session.id(), Control::Stop);
    let deadline = Instant::now() + PATIENCE;
    while !running.is_finished() {
        assert!(Instant::now() < deadline, "the session did not end");
        thread::sleep(Duration::from_millis(5));
    }
    running.join().unwrap();
    assert!(!desk.is_active());
    let view = snapshot(&run);
    assert_eq!(view["notice"], serde_json::Value::Null);
    assert_eq!(view["receipt"]["stopReason"], "user_stopped");
}

#[test]
fn losing_the_window_revokes_with_the_indicator_message() {
    let engine = waiting();
    for lose in [
        (|desk: &CloudDesk| desk.window_lost(RevocationSource::WindowUnfocused)) as fn(&CloudDesk),
        |desk| desk.window_lost(RevocationSource::WindowHidden),
        |desk| desk.window_lost(RevocationSource::WindowClosed),
        |desk| desk.covered(),
    ] {
        let run = run_on(&engine);
        let desk = desk_with(&run);
        lose(&desk);
        assert!(!run.session.control().is_active());
        assert_eq!(snapshot(&run)["notice"], INDICATOR_LOST);
        run_session(&run, microphone(), SpeechDesk::default().capture().unwrap());
        assert_eq!(snapshot(&run)["notice"], INDICATOR_LOST);
        assert_eq!(snapshot(&run)["receipt"]["stopReason"], "revoked");
    }
}

#[test]
fn a_renewal_question_pauses_and_excuses_only_its_own_focus_and_cover() {
    let engine = waiting();
    for end in [
        RevocationSource::WindowHidden,
        RevocationSource::WindowClosed,
        RevocationSource::IndicatorUnavailable,
    ] {
        let run = run_on(&engine);
        let desk = desk_with(&run);
        let question = Renewal::begin(&run);
        assert!(run.paused());
        assert_eq!(snapshot(&run)["paused"], true);
        desk.window_lost(RevocationSource::WindowUnfocused);
        desk.covered();
        assert!(run.session.control().is_active());
        desk.window_lost(end);
        assert!(!run.session.control().is_active(), "{end:?}");
        drop(question);
        assert!(!run.paused());
        run_session(&run, microphone(), SpeechDesk::default().capture().unwrap());
    }
}
