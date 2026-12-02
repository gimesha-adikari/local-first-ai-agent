//! A voice turn that includes the screen, with stand-ins for the transcript,
//! the screen model and speech. The engine, its policy, the watch and the turn
//! are real.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use agent_core::{
    audio::transcript_labels,
    live::{ChannelBounds, LiveSessionKind, LiveSessionOffer, LiveSource, TerminalReason},
    vision::{
        Compose, ScreenReader, VisionFrame, VisionPixels, VisionReport, VisionRequest,
        VisionRuntime, WatchedVision,
    },
};
use engine::live::{
    LiveRequest, LiveSession,
    voice::VoiceMode,
    watch::{AskOrigin, AskOutcome, AskRefusal, VisionParts},
};

use super::{super::tests, *};

const QUESTION: &str = " Which port is open? ";
const WAIT: Duration = Duration::from_secs(20);

/// What the stand-in screen model does.
#[derive(Default)]
struct Script {
    answer: &'static str,
    truncated: bool,
    /// Keep working until the question is stopped.
    endless: bool,
    asked: AtomicU32,
    working: AtomicBool,
}

struct Model(Arc<Script>);

impl VisionRuntime for Model {
    fn model_id(&self) -> &str {
        "stand-in-vision"
    }

    fn observe(
        &mut self,
        _: &VisionRequest<'_>,
        compose: &mut Compose<'_>,
        check: &mut dyn FnMut() -> Result<()>,
        on_text: &mut dyn FnMut(&str) -> Result<()>,
    ) -> Result<VisionReport> {
        self.0.asked.fetch_add(1, Ordering::SeqCst);
        compose(&mut |lines: &str| Ok(lines.lines().map(|_| 1).collect()))?;
        on_text(self.0.answer)?;
        if self.0.endless {
            self.0.working.store(true, Ordering::SeqCst);
            loop {
                check()?;
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        Ok(VisionReport {
            truncated: self.0.truncated,
            ..Default::default()
        })
    }
}

impl WatchedVision for Model {
    fn load(&mut self, check: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        check()
    }

    fn keep_loaded(&mut self) -> bool {
        true
    }
}

struct Reader;

impl ScreenReader for Reader {
    fn engine(&self) -> &str {
        "stand-in-ocr"
    }

    fn read(&mut self, _: &VisionFrame, _: &dyn Fn() -> Result<()>) -> Result<Zeroizing<String>> {
        Ok(Zeroizing::new("Open port 5817\n".into()))
    }
}

struct Stage {
    engine: Arc<Engine>,
    screen: LiveSession,
    watch: ScreenWatch,
    script: Arc<Script>,
}

fn stage(script: Script) -> Stage {
    let engine = Arc::new(tests::engine());
    let screen = engine
        .open_session(
            LiveRequest {
                offer: LiveSessionOffer {
                    kind: LiveSessionKind::Screen,
                    bounds: ChannelBounds::LOOPBACK,
                },
                source: LiveSource::PortalScreen,
                lifetime: Duration::from_secs(120),
            },
            UserGesture::confirmed(),
            || true,
        )
        .unwrap();
    let script = Arc::new(script);
    let held = Arc::clone(&script);
    let watch = engine
        .watch_screen(
            &screen,
            Box::new(move |_| {
                let parts: VisionParts = (Box::new(Model(Arc::clone(&held))), Box::new(Reader));
                Ok(parts)
            }),
        )
        .unwrap();
    watch.screen_shared();
    watch.frames().push(
        VisionFrame::new(
            64,
            32,
            256,
            VisionPixels::Bgrx,
            Zeroizing::new(vec![7; 256 * 32]),
        )
        .unwrap(),
    );
    Stage {
        engine,
        screen,
        watch,
        script,
    }
}

fn says(answer: &'static str) -> Script {
    Script {
        answer,
        ..Default::default()
    }
}

/// A listening voice session with the switch on.
fn including(engine: &Engine, mode: VoiceMode) -> Arc<Run> {
    let run = super::super::open_run(engine, mode, None, UserGesture::confirmed()).unwrap();
    run.include_screen(None).unwrap();
    run
}

fn heard(text: &str) -> Result<Classified<Zeroizing<String>>> {
    let labels = transcript_labels(&microphone_labels());
    Ok(Classified::derived(
        Zeroizing::new(text.into()),
        [&labels],
        TRANSCRIPT,
    ))
}

struct Turned {
    result: Result<()>,
    /// What was given to speech.
    said: Vec<String>,
}

/// One screen turn as the session thread runs it.
fn turn(
    stage: &Stage,
    watch: Option<&ScreenWatch>,
    run: &Run,
    heard: Result<Classified<Zeroizing<String>>>,
) -> Turned {
    let cancel = run.start_turn().unwrap();
    assert!(run.state().screen.in_turn);
    let gate = stage.engine.reserve_voice_turn(&run.lease).unwrap();
    let mut said = Vec::new();
    let result = answer_from_screen(
        run,
        &stage.engine,
        &gate,
        watch,
        heard,
        &cancel,
        &mut |text| {
            // Speech runs inside the same operation as the screen part.
            assert!(stage.engine.reserve().is_err());
            said.push(text.text.value().trim().to_owned());
            Ok(())
        },
    );
    drop(gate);
    run.finish_turn(true);
    Turned { result, said }
}

fn saved(engine: &Engine) -> usize {
    engine.list_conversations("").unwrap().len()
}

fn snapshot(run: &Run) -> serde_json::Value {
    serde_json::to_value(run.snapshot()).unwrap()
}

fn listening(run: &Run) -> bool {
    run.lease.control().is_active() && matches!(run.state().activity.phase, VoicePhase::Listening)
}

#[test]
fn the_switch_starts_off_applies_from_the_next_turn_and_ends_with_the_session() {
    let engine = tests::engine();
    let run = tests::session(&engine);
    assert_eq!(snapshot(&run)["includeScreen"], false);
    let refused = run
        .include_screen(Some("Start screen watching to use this."))
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::PolicyDenied);
    assert_eq!(refused.message, "Start screen watching to use this.");
    assert_eq!(snapshot(&run)["includeScreen"], false);

    // Turned on during a turn, it leaves that turn as it began.
    run.start_turn().unwrap();
    run.include_screen(None).unwrap();
    assert_eq!(snapshot(&run)["includeScreen"], true);
    assert_eq!(snapshot(&run)["turnIncludesScreen"], false);
    run.finish_turn(true);
    assert_eq!(run.snapshot().settled, 1);

    run.start_turn().unwrap();
    assert_eq!(snapshot(&run)["turnIncludesScreen"], true);
    // And off again, the turn in hand still includes the screen.
    run.exclude_screen();
    assert_eq!(snapshot(&run)["turnIncludesScreen"], true);
    run.finish_turn(true);
    assert_eq!(snapshot(&run)["turnIncludesScreen"], false);
    // Nothing for Chat to reload after it.
    assert_eq!(run.snapshot().settled, 1);

    run.include_screen(None).unwrap();
    run.end(TerminalReason::UserStopped, None);
    run.include_screen(None).unwrap();
    let Some(agent_core::live::LiveEvent::SessionClosed { receipt }) =
        tauri::async_runtime::block_on(run.lease.next_event())
    else {
        panic!("missing terminal event");
    };
    run.finish_session(receipt);
    assert_eq!(snapshot(&run)["includeScreen"], false);
    assert!(!tests::session(&engine).state().screen.include);
}

#[test]
fn a_screen_turn_is_answered_and_spoken_and_nothing_of_it_is_saved() {
    let stage = stage(says("Port 5817 is open."));
    let run = including(&stage.engine, VoiceMode::Speakers);
    let done = turn(&stage, Some(&stage.watch), &run, heard(QUESTION));
    done.result.unwrap();
    assert_eq!(done.said, ["Port five eight one seven is open."]);
    assert!(listening(&run));
    assert_eq!(saved(&stage.engine), 0);

    let view = snapshot(&run);
    assert_eq!(view["conversationId"], serde_json::Value::Null);
    assert_eq!(view["settled"], 0);
    // The ordinary transcript and reply stay empty.
    assert_eq!(
        (&view["transcript"], &view["answer"]),
        (&"".into(), &"".into())
    );
    assert_eq!(
        view["screenTurns"],
        serde_json::json!([{
            "key": 1, "question": "Which port is open?", "text": "Port 5817 is open.",
            "state": "answered", "cut": false, "imageOnly": false, "changing": false,
            "note": null,
        }])
    );
    let receipts = stage.engine.screen_ask_receipts();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].origin, AskOrigin::Voice);
    assert_eq!(receipts[0].outcome, AskOutcome::Answered);
    assert!(!serde_json::to_string(&receipts).unwrap().contains("5817"));

    // Ending the session clears the panel.
    run.end(TerminalReason::UserStopped, None);
    let Some(agent_core::live::LiveEvent::SessionClosed { receipt }) =
        tauri::async_runtime::block_on(run.lease.next_event())
    else {
        panic!("missing terminal event");
    };
    run.finish_session(receipt);
    assert_eq!(snapshot(&run)["screenTurns"], serde_json::json!([]));
    let written = snapshot(&run).to_string();
    assert!(!written.contains("5817") && !written.contains("Which port"));
}

#[test]
fn a_cut_answer_is_marked_shown_whole_and_spoken_to_its_last_sentence() {
    let stage = stage(Script {
        truncated: true,
        ..says("Port 5817 is open. It belongs to")
    });
    let run = including(&stage.engine, VoiceMode::Speakers);
    let done = turn(&stage, Some(&stage.watch), &run, heard(QUESTION));
    done.result.unwrap();
    assert_eq!(done.said, ["Port five eight one seven is open."]);
    let view = snapshot(&run);
    assert_eq!(view["screenTurns"][0]["cut"], true);
    assert_eq!(
        view["screenTurns"][0]["text"],
        "Port 5817 is open. It belongs to"
    );
}

#[test]
fn a_question_that_was_not_understood_is_not_asked_and_the_session_listens_on() {
    let stage = stage(says("unused"));
    let run = including(&stage.engine, VoiceMode::Speakers);
    let silent = Err(InferenceError::new(
        ErrorCode::InvalidConfig,
        "No speech was recognized. Try again closer to the microphone.",
    ));
    for question in [silent, heard(""), heard(" ?! ")] {
        let done = turn(&stage, Some(&stage.watch), &run, question);
        done.result.unwrap();
        assert!(done.said.is_empty());
        assert!(listening(&run));
        let view = snapshot(&run);
        assert_eq!(view["screenTurns"], serde_json::json!([]));
        assert_eq!(
            view["screenNotice"],
            "Your question wasn't understood, so your screen wasn't looked at."
        );
    }
    assert_eq!(stage.script.asked.load(Ordering::SeqCst), 0);
    assert_eq!(saved(&stage.engine), 0);
    let receipts = stage.engine.screen_ask_receipts();
    assert_eq!(receipts.len(), 3);
    assert!(
        receipts
            .iter()
            .all(|receipt| receipt.refusal == Some(AskRefusal::InvalidQuestion))
    );
    // The next turn starts without the note.
    run.start_turn().unwrap();
    assert_eq!(snapshot(&run)["screenNotice"], serde_json::Value::Null);
}

#[test]
fn a_transcription_that_broke_is_receipted_and_ends_the_session_as_in_any_turn() {
    let stage = stage(says("unused"));
    let run = including(&stage.engine, VoiceMode::Speakers);
    let done = turn(
        &stage,
        Some(&stage.watch),
        &run,
        Err(InferenceError::new(
            ErrorCode::WorkerStopped,
            "Speech recognition stopped.",
        )),
    );
    assert_eq!(
        done.result.unwrap_err().message,
        "Speech recognition stopped."
    );
    assert_eq!(
        stage.engine.screen_ask_receipts()[0].outcome,
        AskOutcome::Failed
    );
    assert_eq!(stage.script.asked.load(Ordering::SeqCst), 0);
}

#[test]
fn watching_that_ended_refuses_the_turn_without_sending_it_to_chat() {
    let stage = stage(says("unused"));
    let run = including(&stage.engine, VoiceMode::Speakers);
    assert!(stage.screen.control().revoke());
    for watch in [Some(&stage.watch), None] {
        let done = turn(&stage, watch, &run, heard(QUESTION));
        done.result.unwrap();
        assert!(done.said.is_empty());
        assert!(listening(&run));
    }
    // The switch stays on, so the next turn doesn't turn into ordinary Chat.
    assert_eq!(snapshot(&run)["includeScreen"], true);
    assert_eq!(snapshot(&run)["screenTurns"], serde_json::json!([]));
    assert_eq!(
        snapshot(&run)["screenNotice"],
        "Your screen isn't being watched. Start watching, then ask."
    );
    assert_eq!(saved(&stage.engine), 0);
    assert_eq!(run.snapshot().settled, 0);
    assert_eq!(stage.script.asked.load(Ordering::SeqCst), 0);
}

#[test]
fn the_button_and_in_headphones_speech_interrupt_the_screen_part() {
    for (mode, by_voice) in [
        (VoiceMode::Speakers, false),
        (VoiceMode::Headphones, false),
        (VoiceMode::Headphones, true),
    ] {
        let stage = stage(Script {
            endless: true,
            ..says("Port")
        });
        let run = including(&stage.engine, mode);
        let done = std::thread::scope(|scope| {
            let asking = scope.spawn(|| turn(&stage, Some(&stage.watch), &run, heard(QUESTION)));
            let until = Instant::now() + WAIT;
            while !stage.script.working.load(Ordering::SeqCst) {
                assert!(Instant::now() < until, "the model never started");
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(
                run.state().activity.listens(),
                mode == VoiceMode::Headphones
            );
            run.interrupt(&mut run.state(), by_voice);
            if run.state().interruptions == 0 {
                // Free the turn, so that a failure is reported at once.
                stage.screen.control().revoke();
            }
            asking.join().unwrap()
        });
        done.result.unwrap();
        assert!(done.said.is_empty());
        assert!(listening(&run), "{mode:?}");
        assert_eq!(run.state().interruptions, 1);
        let view = snapshot(&run);
        assert_eq!(view["screenTurns"][0]["state"], "failed");
        assert_eq!(
            view["screenTurns"][0]["note"],
            "Stopped. The answer is incomplete."
        );
        assert_eq!(
            stage.engine.screen_ask_receipts()[0].outcome,
            AskOutcome::Cancelled
        );
        assert_eq!(saved(&stage.engine), 0);
    }
}

#[test]
fn stopping_speech_keeps_the_answer_and_a_speech_failure_ends_the_session() {
    let stage = stage(says("Port 5817 is open."));
    let run = including(&stage.engine, VoiceMode::Speakers);
    for (code, ends) in [
        (ErrorCode::Cancelled, false),
        (ErrorCode::GenerationFailed, true),
    ] {
        let cancel = run.start_turn().unwrap();
        let gate = stage.engine.reserve_voice_turn(&run.lease).unwrap();
        let result = answer_from_screen(
            &run,
            &stage.engine,
            &gate,
            Some(&stage.watch),
            heard(QUESTION),
            &cancel,
            &mut |_| {
                cancel.cancel();
                Err(InferenceError::new(code, "speech"))
            },
        );
        drop(gate);
        run.finish_turn(true);
        assert_eq!(result.is_err(), ends);
        let view = snapshot(&run);
        let turns = view["screenTurns"].as_array().unwrap();
        assert_eq!(turns.last().unwrap()["state"], "answered");
    }
}

#[test]
fn the_panel_keeps_a_bounded_number_of_screen_turns() {
    let engine = tests::engine();
    let run = tests::session(&engine);
    for _ in 0..super::super::MAX_SCREEN_TURNS + 3 {
        run.screen_asked("again");
    }
    let state = run.state();
    assert_eq!(state.screen.turns.len(), super::super::MAX_SCREEN_TURNS);
    assert_eq!(state.screen.turns[0].key, 4);
}
