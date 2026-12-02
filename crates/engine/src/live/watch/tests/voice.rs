//! A voice turn has priority over a question about the screen: whatever the
//! question has reached once its picture is taken, the turn starts at once and
//! the question is stopped.

use std::sync::mpsc::{Receiver, Sender};

use super::*;

/// The most the start of a voice turn may take, whatever the screen job is
/// doing.
const AT_ONCE: Duration = Duration::from_millis(250);
const STOPPED: &str = "Stopped because a voice turn started. Ask again when it ends.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    /// The question waits for the model's thread.
    Queued,
    /// The picture is being taken in.
    Picture,
    /// The model waits for the screen's text to be read.
    Reading,
    /// The screen's lines are being counted.
    Counting,
    /// The text after the picture is being evaluated.
    Prompt,
    /// The answer is being generated.
    Generating,
}

/// Where a stand-in job stops, once. There it says so, then waits to be told
/// to stop or, if `deaf`, hears nothing until it is let go.
struct Stop {
    at: Phase,
    deaf: bool,
    /// Stopping the job costs the model, as an ended helper does.
    loses_model: bool,
    armed: AtomicBool,
    there: Sender<()>,
    go: Mutex<Receiver<()>>,
}

impl Stop {
    fn here(&self, at: Phase, check: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        if at != self.at || !self.armed.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        self.there.send(()).unwrap();
        if self.deaf {
            self.go.lock().unwrap().recv_timeout(WAIT).unwrap();
            return check();
        }
        let deadline = Instant::now() + WAIT;
        loop {
            check()?;
            assert!(Instant::now() < deadline, "never told to stop");
            thread::sleep(Duration::from_millis(2));
        }
    }
}

struct Staged {
    seen: Arc<Seen>,
    stop: Arc<Stop>,
}

impl Staged {
    fn run(
        &self,
        compose: &mut Compose<'_>,
        check: &mut dyn FnMut() -> Result<()>,
        on_text: &mut dyn FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        check()?;
        self.stop.here(Phase::Picture, check)?;
        compose(&mut |lines: &str| {
            self.stop.here(Phase::Counting, check)?;
            Ok(lines.lines().map(|_| 1).collect())
        })?;
        self.stop.here(Phase::Prompt, check)?;
        on_text("Port ")?;
        self.stop.here(Phase::Generating, check)?;
        on_text("5817.")
    }
}

impl VisionRuntime for Staged {
    fn model_id(&self) -> &str {
        "staged-vision"
    }

    fn observe(
        &mut self,
        _: &VisionRequest<'_>,
        compose: &mut Compose<'_>,
        check: &mut dyn FnMut() -> Result<()>,
        on_text: &mut dyn FnMut(&str) -> Result<()>,
    ) -> Result<VisionReport> {
        self.seen.asked.fetch_add(1, Ordering::SeqCst);
        let run = self.run(compose, check, on_text);
        if run.is_err() && self.stop.loses_model {
            self.seen.lost.store(true, Ordering::SeqCst);
        }
        run.map(|()| VisionReport::default())
    }
}

impl WatchedVision for Staged {
    fn load(&mut self, _: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        self.seen.loads.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn keep_loaded(&mut self) -> bool {
        // Keeps the model's thread busy, so that a question queues behind it.
        self.stop.here(Phase::Queued, &mut || Ok(())).unwrap();
        !self.seen.lost.swap(false, Ordering::SeqCst)
    }
}

struct StagedReader(Arc<Stop>);

impl ScreenReader for StagedReader {
    fn engine(&self) -> &str {
        "staged-reader"
    }

    fn read(
        &mut self,
        _: &VisionFrame,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Zeroizing<String>> {
        self.0.here(Phase::Reading, &mut || check())?;
        Ok(Zeroizing::new(ON_SCREEN.into()))
    }
}

pub(super) struct Stage {
    pub(super) watched: Watched,
    pub(super) seen: Arc<Seen>,
    stop: Arc<Stop>,
    there: Receiver<()>,
    go: Sender<()>,
}

/// A ready watch whose next job stops at `at`.
pub(super) fn staged(at: Phase, deaf: bool, loses_model: bool) -> Stage {
    let (there_tx, there) = mpsc::channel();
    let (go, go_rx) = mpsc::channel();
    let stop = Arc::new(Stop {
        at,
        deaf: deaf || at == Phase::Queued,
        loses_model,
        armed: AtomicBool::new(false),
        there: there_tx,
        go: Mutex::new(go_rx),
    });
    let seen = Arc::new(Seen::default());
    let mut made = Some((
        Staged {
            seen: Arc::clone(&seen),
            stop: Arc::clone(&stop),
        },
        StagedReader(Arc::clone(&stop)),
    ));
    let loader: VisionLoader = Box::new(move |_| {
        let (model, reader) = made.take().expect("prepared once");
        Ok((
            Box::new(model) as Box<dyn WatchedVision>,
            Box::new(reader) as Box<dyn ScreenReader>,
        ))
    });
    // Only a queued question needs the model's thread kept busy.
    let keep_every = if at == Phase::Queued {
        Duration::from_millis(5)
    } else {
        LONG
    };
    let watched = super::watched(loader, LONG, keep_every);
    watched.watch.frames().push(frame(9));
    until("ready", || model(&watched) == ModelState::Ready);
    stop.armed.store(true, Ordering::SeqCst);
    if at == Phase::Queued {
        there
            .recv_timeout(WAIT)
            .expect("the model's thread is busy");
    }
    Stage {
        watched,
        seen,
        stop,
        there,
        go,
    }
}

impl Stage {
    /// Let a job that hears nothing go on.
    pub(super) fn release(&self) {
        self.go.send(()).unwrap();
    }

    /// Wait until the question has got as far as it is staged to.
    pub(super) fn reached(&self) {
        if self.stop.at == Phase::Queued {
            // Time for the still screen to be taken and the job to be sent.
            thread::sleep(SETTLE + Duration::from_millis(100));
        } else {
            self.there
                .recv_timeout(WAIT)
                .unwrap_or_else(|_| panic!("{:?} never reached", self.stop.at));
        }
    }
}

/// Start a voice turn, which must succeed without waiting for anything.
pub(super) fn start_voice<'a>(
    engine: &'a Engine,
    voice: &'a LiveSession,
) -> crate::live::voice::VoiceTurn<'a> {
    let began = Instant::now();
    let turn = engine.reserve_voice_turn(voice);
    let took = began.elapsed();
    assert!(took < AT_ONCE, "{took:?}");
    turn.unwrap_or_else(|error| panic!("the voice turn did not start: {}", error.message))
}

fn assert_stopped_for_voice(reply: &ScreenReply, at: Phase) {
    let receipt = &reply.receipt;
    assert_eq!(receipt.outcome, AskOutcome::Cancelled, "{at:?}");
    assert_eq!(
        receipt.cancel_reason,
        Some(CancelReason::VoiceStarted),
        "{at:?}"
    );
    assert_eq!(receipt.refusal, None, "{at:?}");
    assert_eq!(receipt.error, Some(ErrorCode::Cancelled), "{at:?}");
    assert_eq!(receipt.frame, Some(FrameState::Settled), "{at:?}");
    let error = reply.answer.as_ref().err().expect("no answer");
    assert_eq!(error.message, STOPPED, "{at:?}");
}

#[test]
fn a_voice_turn_stops_a_question_in_every_phase_after_its_picture() {
    for at in [
        Phase::Queued,
        Phase::Picture,
        Phase::Reading,
        Phase::Counting,
        Phase::Prompt,
        Phase::Generating,
    ] {
        let stage = staged(at, false, false);
        let engine = &stage.watched.engine;
        let voice = voice(engine);
        thread::scope(|scope| {
            let asking = scope.spawn(|| ask(&stage.watched).0);
            stage.reached();
            let turn = start_voice(engine, &voice);
            let reply = asking.join().unwrap();
            assert_stopped_for_voice(&reply, at);
            assert_eq!(engine.screen_ask_receipts().last(), Some(&reply.receipt));
            if at == Phase::Queued {
                stage.go.send(()).unwrap();
                thread::sleep(Duration::from_millis(40));
                assert_eq!(stage.seen.asked.load(Ordering::SeqCst), 0);
            }
            // The gate is the voice turn's until it ends.
            assert!(engine.reserve().is_err(), "{at:?}");
            drop(turn);
        });
        assert!(engine.reserve().is_ok(), "{at:?}");
        // Watching goes on with the model it had.
        assert_eq!(model(&stage.watched), ModelState::Ready, "{at:?}");
        assert_eq!(stage.seen.loads.load(Ordering::SeqCst), 1, "{at:?}");
        assert!(ask(&stage.watched).0.answer.is_ok(), "{at:?}");
    }
}

#[test]
fn a_voice_turn_does_not_wait_for_a_job_that_cannot_be_interrupted() {
    let stage = staged(Phase::Picture, true, false);
    let engine = &stage.watched.engine;
    let voice = voice(engine);
    thread::scope(|scope| {
        let asking = scope.spawn(|| ask(&stage.watched).0);
        stage.reached();
        let turn = start_voice(engine, &voice);
        thread::sleep(Duration::from_millis(40));
        assert!(!asking.is_finished());
        // The turn ends first, and another operation takes the gate. The job
        // that handed it over must not free it when it returns.
        drop(turn);
        let other = engine.reserve().expect("the job gave the gate up");
        stage.go.send(()).unwrap();
        assert_stopped_for_voice(&asking.join().unwrap(), Phase::Picture);
        assert!(engine.reserve().is_err());
        drop(other);
    });
    assert!(engine.reserve().is_ok());
}

#[test]
fn a_model_lost_to_a_voice_turn_is_loaded_again_after_it() {
    let stage = staged(Phase::Picture, false, true);
    let engine = &stage.watched.engine;
    let voice = voice(engine);
    thread::scope(|scope| {
        let asking = scope.spawn(|| ask(&stage.watched).0);
        stage.reached();
        let turn = start_voice(engine, &voice);
        assert_stopped_for_voice(&asking.join().unwrap(), Phase::Picture);
        until("waiting", || {
            model(&stage.watched) == ModelState::WaitingForVoice
        });
        assert_eq!(stage.seen.loads.load(Ordering::SeqCst), 1);
        drop(turn);
    });
    until("ready", || model(&stage.watched) == ModelState::Ready);
    assert_eq!(stage.seen.loads.load(Ordering::SeqCst), 2);
}

#[test]
fn anything_that_takes_the_voice_slot_stops_a_question() {
    let stage = staged(Phase::Generating, false, false);
    thread::scope(|scope| {
        let asking = scope.spawn(|| ask(&stage.watched).0);
        stage.reached();
        let held = stage
            .watched
            .engine
            .live_slots
            .claim(ResourceSlot::VoiceInference)
            .unwrap_or_else(|_| panic!("the voice slot is free"));
        assert_stopped_for_voice(&asking.join().unwrap(), Phase::Generating);
        drop(held);
    });
}

#[test]
fn a_question_the_user_stopped_first_is_not_put_down_to_voice() {
    let stage = staged(Phase::Picture, true, false);
    let engine = &stage.watched.engine;
    let voice = voice(engine);
    let asked = question(QUESTION);
    let cancellation = asked.cancellation.clone();
    thread::scope(|scope| {
        let asking = scope.spawn(|| send(engine, Some(&stage.watched.watch), asked).0);
        stage.reached();
        cancellation.cancel();
        let turn = start_voice(engine, &voice);
        stage.go.send(()).unwrap();
        let reply = asking.join().unwrap();
        assert_eq!(reply.receipt.outcome, AskOutcome::Cancelled);
        assert_eq!(reply.receipt.cancel_reason, None);
        drop(turn);
    });
}

#[test]
fn a_voice_turn_that_starts_while_the_screen_settles_refuses_the_question() {
    let stage = staged(Phase::Generating, false, false);
    let engine = &stage.watched.engine;
    let voice = voice(engine);
    let frames = stage.watched.watch.frames();
    let changing = AtomicBool::new(true);
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut value = 0u8;
            while changing.load(Ordering::SeqCst) {
                value = value.wrapping_add(1);
                frames.push(frame(value));
                thread::sleep(Duration::from_millis(5));
            }
        });
        thread::sleep(Duration::from_millis(20));
        let asking = scope.spawn(|| ask(&stage.watched).0);
        thread::sleep(SETTLE / 3);
        let turn = start_voice(engine, &voice);
        let reply = asking.join().unwrap();
        changing.store(false, Ordering::SeqCst);
        assert_eq!(reply.receipt.refusal, Some(AskRefusal::VoiceActive));
        assert_eq!(reply.receipt.cancel_reason, None);
        drop(turn);
    });
    assert_eq!(stage.seen.asked.load(Ordering::SeqCst), 0);
}

const CLOUD_STOPPED: &str =
    "Stopped because a cloud voice session started. Ask again after it ends.";
const CLOUD_ON: &str = "A cloud voice session is on. Ask about your screen after it ends.";

#[test]
fn a_cloud_voice_session_stops_a_question_and_refuses_new_ones_while_it_is_on() {
    let stage = staged(Phase::Generating, false, false);
    let engine = &stage.watched.engine;
    thread::scope(|scope| {
        let asking = scope.spawn(|| ask(&stage.watched).0);
        stage.reached();
        let cloud = engine
            .live_slots
            .claim_cloud_voice()
            .unwrap_or_else(|_| panic!("the cloud voice slot is free"));
        let reply = asking.join().unwrap();
        assert_eq!(reply.receipt.outcome, AskOutcome::Cancelled);
        assert_eq!(
            reply.receipt.cancel_reason,
            Some(CancelReason::VoiceStarted)
        );
        let error = reply.answer.as_ref().err().expect("no answer");
        assert_eq!(error.message, CLOUD_STOPPED);

        assert!(engine.voice_turn_active());
        let refused = ask(&stage.watched).0;
        assert_eq!(refused.receipt.refusal, Some(AskRefusal::VoiceActive));
        let error = refused.answer.as_ref().err().expect("no answer");
        assert_eq!(error.message, CLOUD_ON);
        assert_eq!(stage.seen.asked.load(Ordering::SeqCst), 1);
        drop(cloud);
    });
    assert!(!engine.voice_turn_active());
    assert!(ask(&stage.watched).0.answer.is_ok());
}
