//! A question spoken in a voice turn and answered from the screen. The turn
//! already holds the engine, so its screen part runs inside that one
//! operation: being a voice turn does not stop it, and only the turn's own
//! interruption, its microphone lease or the end of watching does.

use agent_core::{
    audio::{microphone_labels, transcript_labels},
    classification::{Classified, Labels, TRANSCRIPT},
};

use super::voice::{Phase, Stage, staged, start_voice};
use super::*;
use crate::live::voice::VoiceTurn;

const AFTER: [Phase; 6] = [
    Phase::Queued,
    Phase::Picture,
    Phase::Reading,
    Phase::Counting,
    Phase::Prompt,
    Phase::Generating,
];

/// A transcript as the speech recogniser's labels make it.
fn heard(text: &str) -> Result<Classified<Zeroizing<String>>> {
    let labels = transcript_labels(&microphone_labels());
    Ok(Classified::derived(
        Zeroizing::new(text.into()),
        [&labels],
        TRANSCRIPT,
    ))
}

fn spoken_with(
    turn: &VoiceTurn<'_>,
    watch: Option<&ScreenWatch>,
    question: Result<Classified<Zeroizing<String>>>,
    cancellation: Cancellation,
) -> (ScreenReply, String) {
    let mut passed = String::new();
    let reply = turn.ask_screen(
        watch,
        UserGesture::confirmed(),
        question,
        cancellation,
        &mut |piece| {
            passed.push_str(piece.value());
            Ok(())
        },
    );
    (reply, passed)
}

fn spoken(turn: &VoiceTurn<'_>, watched: &Watched) -> ScreenReply {
    spoken_with(
        turn,
        Some(&watched.watch),
        heard(QUESTION),
        Cancellation::default(),
    )
    .0
}

/// The engine is the voice turn's alone.
fn only_the_turn(engine: &Engine, what: &str) {
    assert!(engine.reserve().is_err(), "{what}: the gate is held");
    assert!(engine.voice_turn_active(), "{what}: the voice slot is held");
    let other = voice(engine);
    assert!(
        engine.reserve_voice_turn(&other).is_err(),
        "{what}: no second turn"
    );
}

fn recorded(engine: &Engine, reply: &ScreenReply) {
    assert_eq!(engine.screen_ask_receipts().last(), Some(&reply.receipt));
    assert_eq!(reply.receipt.origin, AskOrigin::Voice);
}

#[test]
fn a_spoken_question_is_answered_inside_its_voice_turn() {
    let (loader, seen) = quick();
    let watched = ready_with(loader);
    let engine = &watched.engine;
    let voice = voice(engine);
    let turn = start_voice(engine, &voice);
    let (reply, passed) = spoken_with(
        &turn,
        Some(&watched.watch),
        heard(QUESTION),
        Cancellation::default(),
    );
    recorded(engine, &reply);
    assert_eq!(reply.receipt.outcome, AskOutcome::Answered);
    assert_eq!(reply.receipt.refusal, None);
    assert_eq!(reply.receipt.frame, Some(FrameState::Settled));
    assert_eq!(reply.receipt.lease, Some(watched.watch.lease()));
    assert_eq!(reply.receipt.model.as_deref(), Some("stand-in-vision"));
    let answer = reply.answer.unwrap();
    assert_eq!(answer.text.value().as_str(), "Port 5817.");
    assert_eq!(passed, "Port 5817.");
    // The answer keeps the microphone's classes as well as the screen's.
    let labels: Vec<_> = answer.text.labels().ids().collect();
    for class in Labels::derived([transcript_labels(&microphone_labels())], TRANSCRIPT).ids() {
        assert!(labels.contains(&class), "{class} missing from {labels:?}");
    }
    assert_eq!(answer.receipt.grant, "builtin.voice-screen-question/1");
    assert!(
        seen.prompt
            .lock()
            .unwrap()
            .ends_with("Question: Which port is open?")
    );
    only_the_turn(engine, "after the answer");
    drop(turn);
    assert!(engine.reserve().is_ok());
}

#[test]
fn the_receipt_holds_no_word_of_the_question_screen_or_answer() {
    let (loader, _) = quick();
    let watched = ready_with(loader);
    let voice = voice(&watched.engine);
    let turn = start_voice(&watched.engine, &voice);
    let reply = spoken(&turn, &watched);
    let written = serde_json::to_string(&reply.receipt).unwrap();
    for word in ["port", "open", "5817", "host", "question"] {
        assert!(
            !written.to_lowercase().contains(word),
            "{word} in {written}"
        );
    }
    assert!(written.contains("\"origin\":\"voice\""), "{written}");
}

#[test]
fn the_turn_is_one_operation_and_its_own_voice_does_not_stop_the_screen_part() {
    for at in AFTER {
        let stage = staged_for_turn(at);
        let engine = &stage.watched.engine;
        let voice = voice(engine);
        let turn = start_voice(engine, &voice);
        thread::scope(|scope| {
            let asking = scope.spawn(|| spoken(&turn, &stage.watched));
            stage.reached();
            only_the_turn(engine, "while looking");
            // A typed question cannot slip in beside it.
            let typed = ask(&stage.watched).0;
            assert_eq!(
                typed.receipt.refusal,
                Some(AskRefusal::VoiceActive),
                "{at:?}"
            );
            assert!(!asking.is_finished(), "{at:?}");
            stage.release();
            let reply = asking.join().unwrap();
            assert_eq!(reply.receipt.outcome, AskOutcome::Answered, "{at:?}");
            assert_eq!(reply.receipt.cancel_reason, None, "{at:?}");
        });
        only_the_turn(engine, "after looking");
        assert_eq!(stage.seen.asked.load(Ordering::SeqCst), 1, "{at:?}");
        drop(turn);
        assert!(engine.reserve().is_ok(), "{at:?}");
    }
}

/// A stage that goes on when released, for a question that is meant to finish.
fn staged_for_turn(at: Phase) -> Stage {
    staged(at, true, false)
}

#[test]
fn interrupting_the_turn_stops_its_screen_part_in_every_phase() {
    for at in AFTER {
        let stage = staged(at, false, false);
        let engine = &stage.watched.engine;
        let voice = voice(engine);
        let turn = start_voice(engine, &voice);
        let interrupt = Cancellation::default();
        thread::scope(|scope| {
            let asking = scope.spawn(|| {
                spoken_with(
                    &turn,
                    Some(&stage.watched.watch),
                    heard(QUESTION),
                    interrupt.clone(),
                )
                .0
            });
            stage.reached();
            interrupt.cancel();
            let reply = asking.join().unwrap();
            recorded(engine, &reply);
            assert_eq!(reply.receipt.outcome, AskOutcome::Cancelled, "{at:?}");
            assert_eq!(reply.receipt.cancel_reason, None, "{at:?}");
            assert!(reply.answer.is_err(), "{at:?}");
            // The turn still holds the engine until it ends.
            only_the_turn(engine, "after the interruption");
            if at == Phase::Queued {
                stage.release();
                thread::sleep(Duration::from_millis(40));
                // The abandoned question never reaches the model.
                assert_eq!(stage.seen.asked.load(Ordering::SeqCst), 0);
            }
        });
        drop(turn);
        assert_eq!(model(&stage.watched), ModelState::Ready, "{at:?}");
        let turn = start_voice(engine, &voice);
        assert!(spoken(&turn, &stage.watched).answer.is_ok(), "{at:?}");
    }
}

#[test]
fn interrupting_while_the_screen_settles_or_no_picture_has_come_stops_there() {
    for pictured in [true, false] {
        let (loader, seen) = quick();
        let watched = watched(loader, LONG, LONG);
        until("ready", || model(&watched) == ModelState::Ready);
        // A changing screen, or none at all.
        let _moving =
            pictured.then(|| Pushing::start(watched.watch.frames(), |turn| 20 + (turn % 2) as u8));
        thread::sleep(Duration::from_millis(20));
        let voice = voice(&watched.engine);
        let turn = start_voice(&watched.engine, &voice);
        let interrupt = Cancellation::default();
        thread::scope(|scope| {
            let asking = scope.spawn(|| {
                spoken_with(
                    &turn,
                    Some(&watched.watch),
                    heard(QUESTION),
                    interrupt.clone(),
                )
                .0
            });
            thread::sleep(SETTLE / 3);
            let began = Instant::now();
            interrupt.cancel();
            let reply = asking.join().unwrap();
            assert!(began.elapsed() < SETTLE / 3, "{:?}", began.elapsed());
            assert_eq!(reply.receipt.outcome, AskOutcome::Cancelled, "{pictured}");
            assert_eq!(reply.receipt.frame, None);
        });
        assert_eq!(seen.asked.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn losing_the_microphone_stops_the_screen_part() {
    for at in [Phase::Picture, Phase::Generating] {
        let stage = staged(at, false, false);
        let engine = &stage.watched.engine;
        let voice = voice(engine);
        let turn = start_voice(engine, &voice);
        thread::scope(|scope| {
            let asking = scope.spawn(|| spoken(&turn, &stage.watched));
            stage.reached();
            assert!(voice.control().revoke());
            let reply = asking.join().unwrap();
            assert_eq!(reply.receipt.outcome, AskOutcome::Cancelled, "{at:?}");
        });
        // Watching is its own lease.
        assert!(stage.watched.session.control().is_active());
    }
}

#[test]
fn watching_that_ends_during_the_turn_stops_the_screen_part_and_not_the_voice() {
    for at in AFTER {
        let stage = staged(at, false, false);
        let engine = &stage.watched.engine;
        let voice = voice(engine);
        let turn = start_voice(engine, &voice);
        thread::scope(|scope| {
            let asking = scope.spawn(|| spoken(&turn, &stage.watched));
            stage.reached();
            assert!(stage.watched.session.control().revoke());
            if at == Phase::Queued {
                stage.release();
            }
            let reply = asking.join().unwrap();
            recorded(engine, &reply);
            assert_eq!(reply.receipt.outcome, AskOutcome::Cancelled, "{at:?}");
            assert_eq!(
                reply.answer.err().unwrap().message,
                "Screen watching has ended.",
                "{at:?}"
            );
        });
        assert!(voice.control().is_active(), "{at:?}");
        assert!(turn.check_lease().is_ok(), "{at:?}");
        // Asking again says that nothing is watched.
        let reply = spoken(&turn, &stage.watched);
        assert_eq!(reply.receipt.refusal, Some(AskRefusal::NotWatching));
    }
}

#[test]
fn a_typed_question_gives_way_to_the_turn_which_then_looks_itself() {
    let stage = staged(Phase::Generating, false, false);
    let engine = &stage.watched.engine;
    let voice = voice(engine);
    thread::scope(|scope| {
        let typed = scope.spawn(|| ask(&stage.watched).0);
        stage.reached();
        let turn = start_voice(engine, &voice);
        let reply = spoken(&turn, &stage.watched);
        assert_eq!(
            typed.join().unwrap().receipt.cancel_reason,
            Some(CancelReason::VoiceStarted)
        );
        assert_eq!(reply.receipt.outcome, AskOutcome::Answered);
        only_the_turn(engine, "after looking");
    });
}

#[test]
fn a_model_the_turn_is_waiting_for_is_loaded_inside_it() {
    // Loading given up when the turn started, and a helper lost to a typed
    // question the turn stopped.
    let (loader, seen, loading_now) = first_load_endless();
    let watched = watched(loader, LONG, LONG);
    watched.watch.frames().push(frame(9));
    loading_now.recv_timeout(WAIT).unwrap();
    let voice = voice(&watched.engine);
    let turn = start_voice(&watched.engine, &voice);
    until("waiting", || model(&watched) == ModelState::WaitingForVoice);
    // Nothing loads while the turn has no use for it.
    thread::sleep(Duration::from_millis(40));
    assert_eq!(seen.loads.load(Ordering::SeqCst), 1);
    let reply = spoken(&turn, &watched);
    assert_eq!(reply.receipt.outcome, AskOutcome::Answered);
    assert_eq!(seen.loads.load(Ordering::SeqCst), 2);
    only_the_turn(&watched.engine, "after loading inside the turn");

    let stage = staged(Phase::Picture, false, true);
    let engine = &stage.watched.engine;
    let voice = self::voice(engine);
    thread::scope(|scope| {
        let typed = scope.spawn(|| ask(&stage.watched).0);
        stage.reached();
        let turn = start_voice(engine, &voice);
        typed.join().unwrap();
        let reply = spoken(&turn, &stage.watched);
        assert_eq!(reply.receipt.outcome, AskOutcome::Answered);
        assert_eq!(stage.seen.loads.load(Ordering::SeqCst), 2);
    });
}

#[test]
fn a_model_lost_after_the_turn_has_looked_waits_for_the_turn_to_end() {
    let (loader, seen) = quick();
    let watched = watched(loader, LONG, Duration::from_millis(5));
    watched.watch.frames().push(frame(9));
    until("ready", || model(&watched) == ModelState::Ready);
    let voice = voice(&watched.engine);
    let turn = start_voice(&watched.engine, &voice);
    assert!(spoken(&turn, &watched).answer.is_ok());
    // Speech may now be using the processor, so nothing loads beside it.
    seen.lost.store(true, Ordering::SeqCst);
    until("waiting", || model(&watched) == ModelState::WaitingForVoice);
    thread::sleep(Duration::from_millis(40));
    assert_eq!(seen.loads.load(Ordering::SeqCst), 1);
    drop(turn);
    until("ready", || model(&watched) == ModelState::Ready);
}

#[test]
fn a_question_that_was_not_understood_asks_nothing() {
    let (loader, seen) = quick();
    let watched = ready_with(loader);
    let voice = voice(&watched.engine);
    let turn = start_voice(&watched.engine, &voice);
    let silent = Err(InferenceError::new(
        ErrorCode::InvalidConfig,
        "No speech was recognized. Try again closer to the microphone.",
    ));
    for question in [heard(""), heard("   "), heard(" ... "), heard("?!"), silent] {
        let reply = spoken_with(
            &turn,
            Some(&watched.watch),
            question,
            Cancellation::default(),
        )
        .0;
        recorded(&watched.engine, &reply);
        assert_eq!(reply.receipt.refusal, Some(AskRefusal::InvalidQuestion));
        assert_eq!(reply.receipt.outcome, AskOutcome::Refused);
        assert_eq!(reply.receipt.frame, None);
    }
    assert_eq!(seen.asked.load(Ordering::SeqCst), 0);
}

#[test]
fn a_question_that_could_not_be_transcribed_still_leaves_a_receipt() {
    let (loader, seen) = quick();
    let watched = ready_with(loader);
    let voice = voice(&watched.engine);
    let turn = start_voice(&watched.engine, &voice);
    for (code, outcome) in [
        (ErrorCode::Cancelled, AskOutcome::Cancelled),
        (ErrorCode::TimedOut, AskOutcome::TimedOut),
        (ErrorCode::GenerationFailed, AskOutcome::Failed),
    ] {
        let reply = spoken_with(
            &turn,
            Some(&watched.watch),
            Err(InferenceError::new(code, "no transcript")),
            Cancellation::default(),
        )
        .0;
        recorded(&watched.engine, &reply);
        assert_eq!(reply.receipt.outcome, outcome);
        assert_eq!(reply.receipt.error, Some(code));
    }
    assert_eq!(seen.asked.load(Ordering::SeqCst), 0);
}

#[test]
fn every_other_outcome_of_a_spoken_question_leaves_a_receipt() {
    // Nothing watched.
    let (loader, _) = quick();
    let watched = ready_with(loader);
    let engine = &watched.engine;
    let voice = voice(engine);
    let turn = start_voice(engine, &voice);
    let reply = spoken_with(&turn, None, heard(QUESTION), Cancellation::default()).0;
    recorded(engine, &reply);
    assert_eq!(reply.receipt.refusal, Some(AskRefusal::NotWatching));
    assert_eq!(reply.receipt.lease, None);
    drop(turn);
    drop(watched);

    // A model that cannot be loaded.
    let (loader, seen) = loading(Box::new(|_| {
        Err(InferenceError::new(ErrorCode::LoadFailed, "no model here"))
    }));
    let watched = self::watched(loader, LONG, LONG);
    watched.watch.frames().push(frame(9));
    let voice = self::voice(&watched.engine);
    let turn = start_voice(&watched.engine, &voice);
    let reply = spoken(&turn, &watched);
    recorded(&watched.engine, &reply);
    assert_eq!(reply.receipt.refusal, Some(AskRefusal::ModelUnavailable));
    assert_eq!(seen.asked.load(Ordering::SeqCst), 0);
    drop(turn);
    drop(watched);

    // Cut, from the picture alone, failed and without any picture.
    let (loader, seen) = quick();
    let watched = ready_with(loader);
    let voice = self::voice(&watched.engine);
    let turn = start_voice(&watched.engine, &voice);
    seen.truncated.store(true, Ordering::SeqCst);
    let cut = spoken(&turn, &watched);
    assert_eq!(cut.receipt.outcome, AskOutcome::Cut);
    assert!(cut.receipt.truncated);
    seen.truncated.store(false, Ordering::SeqCst);
    seen.screen.store(BLANK, Ordering::SeqCst);
    assert_eq!(
        spoken(&turn, &watched).receipt.outcome,
        AskOutcome::ImageOnly
    );
    drop(turn);
    drop(watched);

    let (loader, _) = answering(Box::new(|_, _| {
        Err(InferenceError::new(ErrorCode::GenerationFailed, "broken"))
    }));
    let watched = ready_with(loader);
    let voice = self::voice(&watched.engine);
    let turn = start_voice(&watched.engine, &voice);
    let failed = spoken(&turn, &watched);
    recorded(&watched.engine, &failed);
    assert_eq!(failed.receipt.outcome, AskOutcome::Failed);
    drop(turn);
    drop(watched);

    let (loader, _) = quick();
    let watched = self::watched(loader, LONG, LONG);
    until("ready", || model(&watched) == ModelState::Ready);
    let voice = self::voice(&watched.engine);
    let turn = start_voice(&watched.engine, &voice);
    let blind = spoken(&turn, &watched);
    recorded(&watched.engine, &blind);
    assert_eq!(blind.receipt.outcome, AskOutcome::TimedOut);
}

#[test]
fn a_cloud_voice_session_cannot_have_the_screen_looked_at() {
    let (loader, seen) = quick();
    let watched = ready_with(loader);
    let engine = &watched.engine;
    let voice = voice(engine);
    // Taken before the cloud session, so that only the screen part is at stake.
    let turn = start_voice(engine, &voice);
    let cloud = engine
        .live_slots
        .claim_cloud_voice()
        .unwrap_or_else(|_| panic!("the cloud voice slot is free"));
    let reply = spoken(&turn, &watched);
    recorded(engine, &reply);
    assert_eq!(reply.receipt.refusal, Some(AskRefusal::VoiceActive));
    assert_eq!(
        reply.answer.err().unwrap().message,
        "A cloud voice session is on. Ask about your screen after it ends."
    );
    assert_eq!(seen.asked.load(Ordering::SeqCst), 0);
    drop(cloud);
}

#[test]
fn a_cloud_voice_session_that_opens_while_a_turn_looks_stops_it() {
    let stage = staged(Phase::Generating, false, false);
    let engine = &stage.watched.engine;
    let voice = voice(engine);
    let turn = start_voice(engine, &voice);
    thread::scope(|scope| {
        let asking = scope.spawn(|| spoken(&turn, &stage.watched));
        stage.reached();
        let _cloud = engine
            .live_slots
            .claim_cloud_voice()
            .unwrap_or_else(|_| panic!("the cloud voice slot is free"));
        let reply = asking.join().unwrap();
        assert_eq!(reply.receipt.outcome, AskOutcome::Cancelled);
    });
}

#[test]
fn only_a_voice_turn_can_ask_with_the_voice_origin() {
    let (loader, seen) = quick();
    let watched = ready_with(loader);
    let claimed = ScreenAsk {
        origin: AskOrigin::Voice,
        ..question(QUESTION)
    };
    let reply = send(&watched.engine, Some(&watched.watch), claimed).0;
    assert_eq!(reply.receipt.refusal, Some(AskRefusal::NotTyped));
    assert_eq!(seen.asked.load(Ordering::SeqCst), 0);
}
