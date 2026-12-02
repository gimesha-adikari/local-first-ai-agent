use super::*;
use agent_core::audio::CAPTURE_RATE;

fn feed(detector: &mut TurnDetector, value: i16, ms: usize) -> Detection {
    let mut result = Detection::default();
    detector.push(&vec![value; CAPTURE_RATE * ms / 1000], |event| {
        result.started |= event.started;
        if event.turn.is_some() {
            assert!(result.turn.is_none());
            result.turn = event.turn;
        }
    });
    result
}

#[test]
fn speech_ends_after_silence_and_keeps_pre_roll() {
    let mut vad = TurnDetector::default();
    assert!(feed(&mut vad, 20, 400).turn.is_none());
    assert!(feed(&mut vad, 1200, 300).started);
    assert!(feed(&mut vad, 0, 580).turn.is_none());
    let turn = feed(&mut vad, 0, 20).turn.unwrap();
    assert_eq!(turn.samples[0], 20);
    assert_eq!(turn.samples.len(), CAPTURE_RATE * (240 + 300 + 600) / 1000);
    assert_eq!(turn.trailing_silence, Duration::from_millis(600));
}

#[test]
fn silence_and_short_noise_do_not_form_turns() {
    let mut vad = TurnDetector::default();
    assert!(!feed(&mut vad, 0, 2000).started);
    assert!(!feed(&mut vad, 2000, 40).started);
    assert!(feed(&mut vad, 0, 700).turn.is_none());
    assert!(feed(&mut vad, 1200, 100).started);
    assert!(feed(&mut vad, 0, 700).turn.is_none());
}

#[test]
fn long_turn_is_bounded_even_without_silence() {
    let mut vad = TurnDetector::default();
    let turn = feed(&mut vad, 1200, MAX_TURN_MS).turn.unwrap();
    assert_eq!(turn.samples.len(), CAPTURE_RATE * MAX_TURN_MS / 1000);
    assert_eq!(turn.trailing_silence, Duration::ZERO);
}

#[test]
fn listening_idle_and_interruption_follow_the_selected_mode() {
    let now = Instant::now();
    for mode in [VoiceMode::Speakers, VoiceMode::Headphones] {
        let mut state = VoiceActivity::new(mode, now);
        assert!(state.listens());
        assert!(!state.idle(now + IDLE_TIMEOUT - Duration::from_millis(1)));
        assert!(state.idle(now + IDLE_TIMEOUT));
        state.heard_speech(now + IDLE_TIMEOUT / 2);
        assert!(!state.idle(now + IDLE_TIMEOUT));
        state.phase = VoicePhase::Thinking;
        assert!(!state.listens());
        assert!(!state.idle(now + IDLE_TIMEOUT * 2));
        state.phase = VoicePhase::Speaking;
        assert_eq!(state.listens(), mode == VoiceMode::Headphones);
        assert_eq!(state.interrupt(true), mode == VoiceMode::Headphones);
        if mode == VoiceMode::Speakers {
            assert!(state.interrupt(false));
            assert!(!state.listens());
        } else {
            assert!(state.listens());
        }
        assert!(!state.interrupt(false));
        state.phase = VoicePhase::Stopped;
        assert!(!state.listens());
        assert!(!state.interrupt(false));
    }
}

#[test]
fn speech_in_headphones_interrupts_a_turn_that_is_looking_at_the_screen() {
    let now = Instant::now();
    for mode in [VoiceMode::Speakers, VoiceMode::Headphones] {
        let headphones = mode == VoiceMode::Headphones;
        let mut state = VoiceActivity::new(mode, now);
        // Nothing is looked at before there is a question.
        state.look();
        assert!(state.listens());
        state.phase = VoicePhase::Thinking;
        assert!(!state.listens(), "an ordinary turn is not listened to");
        assert!(!state.interrupt(true));
        state.look();
        assert_eq!(state.listens(), headphones);
        assert_eq!(state.interrupt(true), headphones);
        if !headphones {
            assert!(state.interrupt(false));
        }
        assert!(matches!(state.phase, VoicePhase::Interrupting));
        assert_eq!(state.listens(), headphones);
        // The next turn starts without it.
        state.turn_ended();
        assert!(matches!(state.phase, VoicePhase::Listening));
        state.phase = VoicePhase::Thinking;
        assert!(!state.listens(), "{headphones}");
    }
}

#[test]
fn microphone_lease_releases_the_operation_and_voice_slot_between_turns() {
    use crate::live::{LiveOpenError, UserGesture};
    use agent_core::{
        inference::ErrorCode,
        live::{LiveBytes, LivePhase, TerminalReason},
    };

    let engine = crate::tests::harness().engine;
    let lease = engine
        .open_voice_session(UserGesture::confirmed(), Duration::from_secs(5), || true)
        .unwrap();
    let other = engine
        .open_voice_session(UserGesture::confirmed(), Duration::from_secs(5), || true)
        .unwrap();
    assert!(matches!(
        lease.try_send(LiveBytes::new(b"raw").unwrap()),
        Err(crate::live::InputError::DisallowedSource)
    ));
    let unrelated = engine.reserve().unwrap();
    assert!(
        matches!(engine.reserve_voice_turn(&lease), Err(error) if error.code == ErrorCode::Busy)
    );
    drop(unrelated);

    let first = engine.reserve_voice_turn(&lease).unwrap();
    assert!(matches!(engine.reserve(), Err(error) if error.code == ErrorCode::Busy));
    assert!(matches!(
        engine.live_slots.claim(ResourceSlot::VoiceInference),
        Err(LiveOpenError::Busy)
    ));
    drop(first);
    assert!(engine.reserve().is_ok());
    assert!(engine.reserve_voice_turn(&other).is_ok());
    assert!(engine.reserve_voice_turn(&lease).is_ok());

    assert!(lease.control().idle_timeout());
    assert!(!lease.close());
    assert!(matches!(
        lease.status().phase,
        LivePhase::Closing {
            reason: TerminalReason::IdleTimeout
        } | LivePhase::Closed {
            receipt: agent_core::live::LiveReceipt {
                reason: TerminalReason::IdleTimeout,
                ..
            }
        }
    ));
    assert!(engine.reserve_voice_turn(&lease).is_err());
    assert!(!lease.control().is_active());
}

#[test]
fn an_ended_microphone_lease_cannot_resume_after_host_recovery() {
    use crate::live::UserGesture;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let engine = crate::tests::harness().engine;
    let awake = Arc::new(AtomicBool::new(true));
    let host = awake.clone();
    let lease = engine
        .open_voice_session(
            UserGesture::confirmed(),
            Duration::from_secs(5),
            move || host.load(Ordering::Acquire),
        )
        .unwrap();
    assert!(lease.control().is_active());
    awake.store(false, Ordering::Release);
    assert!(!lease.control().is_active());
    awake.store(true, Ordering::Release);
    assert!(!lease.control().is_active());
    assert!(engine.reserve_voice_turn(&lease).is_err());
}

#[test]
fn a_voice_turn_can_process_only_microphone_audio_locally() {
    use crate::policy::{Operation, Permission, Session};
    use agent_core::{
        audio::{LiveAudioKind, microphone_labels},
        capability::{Retention, TRANSCRIBE},
        inference::Cancellation,
    };

    let engine = crate::tests::harness().engine;
    let policy = engine.intelligence_policy();
    let session = Session::new(Cancellation::default());
    let operation = Operation::local(
        &session,
        TRANSCRIBE,
        "live-voice",
        microphone_labels(),
        Retention::Session,
    );
    assert_eq!(
        policy.authorize_local(Permission::Process, &operation),
        Ok("builtin.live-voice/1")
    );
    assert!(
        policy
            .authorize_local(Permission::Retain, &operation)
            .is_err()
    );
    let monitor = Operation::local(
        &session,
        TRANSCRIBE,
        "live-voice",
        LiveAudioKind::SystemAudio.labels(),
        Retention::Session,
    );
    assert!(
        policy
            .authorize_local(Permission::Process, &monitor)
            .is_err()
    );
}

#[test]
fn playback_can_interrupt_a_saved_turn_after_decode_has_ended() {
    use crate::{
        chat::{ChatEvent, ChatEventSink, VoiceOutput},
        live::UserGesture,
    };
    use agent_core::{
        audio::{microphone_labels, transcript_labels},
        chat::GenerationState,
        classification::{Classified, TRANSCRIPT},
        inference::{Cancellation, FinishReason},
    };
    use std::{future::Future, pin::Pin, sync::Arc};

    struct Output {
        cancel: Cancellation,
        store: Arc<std::sync::Mutex<storage::SqliteStore>>,
        id: ConversationId,
        message: std::sync::Mutex<Option<agent_core::chat::MessageId>>,
    }
    impl ChatEventSink for Output {
        fn send(&self, event: ChatEvent) {
            if let ChatEvent::Started { assistant, .. } = event {
                *self.message.lock().unwrap() = Some(assistant.id);
            }
        }
    }
    impl VoiceOutput for Output {
        fn fitted(&self, labels: Labels) {
            assert!(labels.contains(TRANSCRIPT));
        }

        fn capped(&self, _: usize) {}

        fn drain(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async {
                let conversation = self.store.lock().unwrap().get(self.id).unwrap();
                let assistant = conversation.messages.last().unwrap();
                assert_eq!(Some(assistant.id), *self.message.lock().unwrap());
                assert_eq!(assistant.state, GenerationState::Streaming);
                self.cancel.cancel();
            })
        }
    }

    let harness = crate::tests::harness();
    let settings = agent_core::chat::ModelSettings::recommended(1024);
    futures_executor::block_on(harness.engine.load_model(harness.model, settings)).unwrap();
    let id = harness.engine.create_conversation().unwrap().id;
    let lease = harness
        .engine
        .open_voice_session(UserGesture::confirmed(), Duration::from_secs(10), || true)
        .unwrap();
    let turn = harness.engine.reserve_voice_turn(&lease).unwrap();
    let cancel = Cancellation::default();
    let output = Arc::new(Output {
        cancel: cancel.clone(),
        store: harness.engine.store().clone(),
        id,
        message: Default::default(),
    });
    let labels = transcript_labels(&microphone_labels());
    let reply = futures_executor::block_on(turn.reply(
        id,
        Classified::derived("Hello from the microphone.".into(), [&labels], TRANSCRIPT),
        output,
        cancel,
    ))
    .unwrap();
    assert_eq!(reply.state, GenerationState::Interrupted);
    assert_eq!(reply.stats.unwrap().reason, FinishReason::EndOfGeneration);
    let saved = harness.engine.get_conversation(id).unwrap();
    assert_eq!(saved.messages[1].content, "Hello there.");
    assert_eq!(saved.messages[1].state, GenerationState::Interrupted);
    assert!(harness.engine.reserve().is_err());
    drop(turn);
    assert!(harness.engine.reserve().is_ok());
}

#[test]
fn an_interrupt_during_decoding_cancels_generation_and_saves_the_partial_reply() {
    use crate::chat::{ChatEvent, ChatEventSink, VoiceOutput};
    use agent_core::{
        audio::{microphone_labels, transcript_labels},
        chat::GenerationState,
        classification::{Classified, TRANSCRIPT},
        inference::{Cancellation, FinishReason},
    };
    use std::{future::Future, pin::Pin, sync::Arc};

    /// Interrupts when the first text arrives, while the model is decoding.
    struct Output(Cancellation);
    impl ChatEventSink for Output {
        fn send(&self, event: ChatEvent) {
            if matches!(event, ChatEvent::Delta { .. }) {
                self.0.cancel();
            }
        }
    }
    impl VoiceOutput for Output {
        fn fitted(&self, _: Labels) {}
        fn capped(&self, _: usize) {}

        fn drain(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async {})
        }
    }

    let (harness, lease) = loaded();
    let engine = &harness.engine;
    let id = engine.create_conversation().unwrap().id;
    let turn = engine.reserve_voice_turn(&lease).unwrap();
    let cancel = Cancellation::default();
    let labels = transcript_labels(&microphone_labels());
    // The scripted model emits "Partial", then decodes until it is cancelled.
    let reply = futures_executor::block_on(turn.reply(
        id,
        Classified::derived("Please wait.".into(), [&labels], TRANSCRIPT),
        Arc::new(Output(cancel.clone())),
        cancel,
    ))
    .unwrap();

    let saved = engine.get_conversation(id).unwrap();
    for message in [&reply, &saved.messages[1]] {
        assert_eq!(message.content, "Partial");
        assert_eq!(message.state, GenerationState::Interrupted);
        assert_eq!(
            message.stats.as_ref().unwrap().reason,
            FinishReason::Cancelled
        );
    }
    assert!(lease.control().is_active());
}

#[test]
fn only_voice_turns_split_prompt_and_decode_threads() {
    use crate::{
        chat::{ChatEvent, ChatEventSink, ChatOptions, VoiceOutput},
        live::UserGesture,
    };
    use agent_core::{
        audio::{microphone_labels, transcript_labels},
        chat::GenerationState,
        classification::{Classified, TRANSCRIPT},
        inference::{Cancellation, GenerationThreads},
    };
    use std::{future::Future, pin::Pin, sync::Arc};

    /// Interrupts as soon as the first text arrives, when asked to.
    struct Output(Option<Cancellation>);
    impl ChatEventSink for Output {
        fn send(&self, event: ChatEvent) {
            if let (ChatEvent::Delta { .. }, Some(cancel)) = (event, &self.0) {
                cancel.cancel();
            }
        }
    }
    impl VoiceOutput for Output {
        fn fitted(&self, _: Labels) {}
        fn capped(&self, _: usize) {}

        fn drain(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async {})
        }
    }

    let harness = crate::tests::harness();
    let engine = &harness.engine;
    let settings = agent_core::chat::ModelSettings::recommended(1024);
    futures_executor::block_on(engine.load_model(harness.model, settings)).unwrap();
    let id = engine.create_conversation().unwrap().id;
    let typed = |content: &str| {
        futures_executor::block_on(engine.send_message(
            id,
            content.into(),
            ChatOptions::default(),
            Arc::new(Output(None)),
        ))
        .unwrap()
    };
    let lease = engine
        .open_voice_session(UserGesture::confirmed(), Duration::from_secs(10), || true)
        .unwrap();
    let spoken = |content: &str, interrupt: bool| {
        let turn = engine.reserve_voice_turn(&lease).unwrap();
        let cancel = Cancellation::default();
        let labels = transcript_labels(&microphone_labels());
        futures_executor::block_on(turn.reply(
            id,
            Classified::derived(content.into(), [&labels], TRANSCRIPT),
            Arc::new(Output(interrupt.then(|| cancel.clone()))),
            cancel,
        ))
        .unwrap()
    };

    typed("Typed before voice.");
    spoken("Spoken question.", false);
    // Decoding is still running when this interruption arrives.
    let interrupted = spoken("Please wait while I interrupt.", true);
    assert_eq!(interrupted.state, GenerationState::Interrupted);
    typed("Typed after voice.");

    let split = Some(GenerationThreads {
        prompt: 4,
        decode: 2,
    });
    let seen: Vec<_> = harness
        .script
        .seen()
        .iter()
        .map(|seen| seen.threads)
        .collect();
    assert_eq!(seen, [None, split, split, None]);
}

/// Records what a voice turn tells its speech output, in order.
#[derive(Default)]
struct Spoken(std::sync::Mutex<Vec<String>>);

impl crate::chat::ChatEventSink for Spoken {
    fn send(&self, _: crate::chat::ChatEvent) {}
}

impl crate::chat::VoiceOutput for Spoken {
    fn fitted(&self, _: Labels) {}

    fn capped(&self, speakable: usize) {
        self.0.lock().unwrap().push(format!("capped {speakable}"));
    }

    fn drain(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async {
            self.0.lock().unwrap().push("drain".into());
        })
    }
}

fn typed(engine: &crate::Engine, id: ConversationId, content: &str) -> agent_core::chat::Message {
    futures_executor::block_on(engine.send_message(
        id,
        content.into(),
        crate::chat::ChatOptions::default(),
        std::sync::Arc::new(Spoken::default()),
    ))
    .unwrap()
}

fn voiced(
    engine: &crate::Engine,
    lease: &crate::live::LiveSession,
    id: ConversationId,
    content: &str,
) -> (agent_core::chat::Message, Vec<String>) {
    use agent_core::{
        audio::{microphone_labels, transcript_labels},
        classification::{Classified, TRANSCRIPT},
        inference::Cancellation,
    };

    let turn = engine.reserve_voice_turn(lease).unwrap();
    let output = std::sync::Arc::new(Spoken::default());
    let labels = transcript_labels(&microphone_labels());
    let reply = futures_executor::block_on(turn.reply(
        id,
        Classified::derived(content.into(), [&labels], TRANSCRIPT),
        output.clone(),
        Cancellation::default(),
    ))
    .unwrap();
    let events = output.0.lock().unwrap().clone();
    (reply, events)
}

fn loaded() -> (crate::tests::Harness, crate::live::LiveSession) {
    let harness = crate::tests::harness();
    let settings = agent_core::chat::ModelSettings::recommended(1024);
    futures_executor::block_on(harness.engine.load_model(harness.model, settings)).unwrap();
    let lease = harness
        .engine
        .open_voice_session(
            crate::live::UserGesture::confirmed(),
            Duration::from_secs(10),
            || true,
        )
        .unwrap();
    (harness, lease)
}

#[test]
fn only_voice_turns_ask_for_a_short_spoken_reply() {
    use crate::voice_reply::{VOICE_INSTRUCTIONS, VOICE_MAX_TOKENS};

    let (harness, lease) = loaded();
    let engine = &harness.engine;
    let own = "Always call me Sam.";
    let id = engine.create_conversation().unwrap().id;
    engine.set_system_prompt(id, own).unwrap();
    typed(engine, id, "Typed before voice.");
    voiced(engine, &lease, id, "Spoken question.");
    typed(engine, id, "Typed after voice.");
    let plain = engine.create_conversation().unwrap().id;
    let (reply, _) = voiced(engine, &lease, plain, "Spoken without instructions.");

    let seen = harness.script.seen();
    let saved = seen[0].max_tokens;
    assert!(saved > VOICE_MAX_TOKENS);
    assert_eq!(
        seen.iter()
            .map(|seen| (seen.system.clone(), seen.max_tokens))
            .collect::<Vec<_>>(),
        [
            (own.to_owned(), saved),
            (format!("{own}\n\n{VOICE_INSTRUCTIONS}"), VOICE_MAX_TOKENS),
            (own.to_owned(), saved),
            (VOICE_INSTRUCTIONS.to_owned(), VOICE_MAX_TOKENS),
        ]
    );
    for part in [
        "one to three short",
        "lists",
        "markdown",
        "URLs",
        "more detail",
    ] {
        assert!(VOICE_INSTRUCTIONS.contains(part), "missing {part}");
    }
    assert_eq!(engine.get_conversation(id).unwrap().system_prompt, own);
    // The app's own wording adds nothing to the receipt.
    let receipts = engine
        .store()
        .lock()
        .unwrap()
        .intelligence_receipts(reply.id)
        .unwrap();
    assert!(
        receipts[0]["used"]
            .as_array()
            .unwrap()
            .iter()
            .all(|source| source["kind"] != "system_prompt")
    );
}

#[test]
fn a_capped_voice_reply_is_kept_whole_and_spoken_to_its_last_sentence() {
    use agent_core::chat::GenerationState;

    let (harness, lease) = loaded();
    let engine = &harness.engine;
    let id = engine.create_conversation().unwrap().id;
    let (finished, events) = voiced(engine, &lease, id, "A spoken question.");
    assert_eq!(finished.state, GenerationState::Complete);
    assert_eq!(events, ["drain"]);

    let (reply, events) = voiced(engine, &lease, id, "Run past the cap");
    let whole = "Paris is lovely. It sits on the";
    assert_eq!(
        events,
        [
            format!("capped {}", "Paris is lovely.".len()),
            "drain".into()
        ]
    );
    assert_eq!(reply.state, GenerationState::Truncated);
    assert_eq!(reply.content, whole);
    let saved = engine.get_conversation(id).unwrap().messages;
    assert_eq!(saved.last().unwrap().content, whole);
    // Continue would replay the prompt without the voice instruction, so a
    // spoken reply doesn't offer it.
    assert!(engine.continuation_remaining(id, reply.id).is_err());

    let reply = typed(engine, id, "Run past the cap");
    assert_eq!(reply.state, GenerationState::Truncated);
    assert_eq!(engine.continuation_remaining(id, reply.id).unwrap(), 3);
}
