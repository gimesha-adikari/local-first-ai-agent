use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use agent_core::{
    inference::{Cancellation, ErrorCode, InferenceError, Result},
    live::{
        ChannelBounds, LivePhase, LiveSessionKind, LiveSessionOffer, LiveSource, TerminalReason,
    },
    vision::{
        Compose, ScreenReader, VisionFrame, VisionPixels, VisionReport, VisionRequest,
        VisionRuntime, WatchedVision,
    },
};
use zeroize::Zeroizing;

use super::*;
use crate::{
    live::{
        LiveRequest, ResourceSlot, UserGesture,
        vision::{MAX_SCREEN_QUESTION_BYTES, SelectionMode},
    },
    tests::harness,
};

mod spoken;
mod voice;

const WAIT: Duration = Duration::from_secs(5);

/// What the stand-in model did, seen from the test.
#[derive(Default)]
struct Seen {
    /// Times the model's files were looked for and opened.
    opened: AtomicU32,
    loads: AtomicU32,
    kept: AtomicU32,
    released: AtomicBool,
    /// The next request to stay loaded finds the model gone.
    lost: AtomicBool,
    /// Questions taken up, the first byte of the last picture and the last
    /// text that followed it.
    asked: AtomicU32,
    pixel: AtomicU32,
    prompt: Mutex<String>,
    /// The next answers reach the token limit.
    truncated: AtomicBool,
    /// What reading the screen finds.
    screen: AtomicU32,
}

/// What [`Seen::screen`] makes the reader do.
const READS: u32 = 0;
const BLANK: u32 = 1;
const UNREADABLE: u32 = 2;

/// While the model loads.
type Load = Box<dyn FnMut(&mut dyn FnMut() -> Result<()>) -> Result<()> + Send>;

/// While the model answers.
type Answer = Box<
    dyn FnMut(&mut dyn FnMut() -> Result<()>, &mut dyn FnMut(&str) -> Result<()>) -> Result<()>
        + Send,
>;

struct Model {
    seen: Arc<Seen>,
    load: Load,
    answer: Answer,
}

impl VisionRuntime for Model {
    fn model_id(&self) -> &str {
        "stand-in-vision"
    }

    fn observe(
        &mut self,
        request: &VisionRequest<'_>,
        compose: &mut Compose<'_>,
        check: &mut dyn FnMut() -> Result<()>,
        on_text: &mut dyn FnMut(&str) -> Result<()>,
    ) -> Result<VisionReport> {
        self.seen.asked.fetch_add(1, Ordering::SeqCst);
        self.seen
            .pixel
            .store(request.frame.pixels()[0].into(), Ordering::SeqCst);
        check()?;
        let prompt = compose(&mut |lines: &str| Ok(lines.lines().map(|_| 1).collect()))?;
        *self.seen.prompt.lock().unwrap() = prompt.to_string();
        (self.answer)(check, on_text)?;
        Ok(VisionReport {
            output_tokens: 3,
            image_ms: 11,
            prompt_ms: 12,
            truncated: self.seen.truncated.load(Ordering::SeqCst),
            ..Default::default()
        })
    }
}

impl WatchedVision for Model {
    fn load(&mut self, check: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        self.seen.loads.fetch_add(1, Ordering::SeqCst);
        check()?;
        (self.load)(check)
    }

    fn keep_loaded(&mut self) -> bool {
        self.seen.kept.fetch_add(1, Ordering::SeqCst);
        !self.seen.lost.swap(false, Ordering::SeqCst)
    }
}

impl Drop for Model {
    fn drop(&mut self) {
        self.seen.released.store(true, Ordering::SeqCst);
    }
}

const ON_SCREEN: &str = "Open port 5817 on host\n";

struct Reader(Arc<Seen>);

impl ScreenReader for Reader {
    fn engine(&self) -> &str {
        "stand-in-reader"
    }

    fn read(&mut self, _: &VisionFrame, _: &dyn Fn() -> Result<()>) -> Result<Zeroizing<String>> {
        match self.0.screen.load(Ordering::SeqCst) {
            READS => Ok(Zeroizing::new(ON_SCREEN.into())),
            BLANK => Ok(Zeroizing::new(String::new())),
            _ => Err(InferenceError::new(
                ErrorCode::UnsupportedCapability,
                "no reader",
            )),
        }
    }
}

fn parts(load: Load, answer: Answer) -> (VisionLoader, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    let reader = Reader(Arc::clone(&seen));
    let model = Model {
        seen: Arc::clone(&seen),
        load,
        answer,
    };
    let opening = Arc::clone(&seen);
    let mut made = Some((model, reader));
    let loader: VisionLoader = Box::new(move |_| {
        opening.opened.fetch_add(1, Ordering::SeqCst);
        let (model, reader) = made.take().expect("prepared once");
        Ok((
            Box::new(model) as Box<dyn WatchedVision>,
            Box::new(reader) as Box<dyn ScreenReader>,
        ))
    });
    (loader, seen)
}

fn says() -> Answer {
    Box::new(|_, on_text| on_text("Port 5817."))
}

fn loading(load: Load) -> (VisionLoader, Arc<Seen>) {
    parts(load, says())
}

fn answering(answer: Answer) -> (VisionLoader, Arc<Seen>) {
    parts(Box::new(|_| Ok(())), answer)
}

fn quick() -> (VisionLoader, Arc<Seen>) {
    loading(Box::new(|_| Ok(())))
}

fn screen(engine: &Engine, source: LiveSource, lifetime: Duration) -> LiveSession {
    let until = Instant::now() + WAIT;
    loop {
        let session = engine.open_session(
            LiveRequest {
                offer: LiveSessionOffer {
                    kind: LiveSessionKind::Screen,
                    bounds: ChannelBounds::LOOPBACK,
                },
                source,
                lifetime,
            },
            UserGesture::confirmed(),
            || true,
        );
        match session {
            Ok(session) => return session,
            // An earlier session releases its slot on its own thread.
            Err(error) => assert!(Instant::now() < until, "{error:?}"),
        }
        thread::sleep(Duration::from_millis(5));
    }
}

const QUIET: Duration = Duration::from_millis(60);
const SETTLE: Duration = Duration::from_millis(300);

fn pace(keep_every: Duration) -> Pace {
    Pace {
        keep_every,
        poll: Duration::from_millis(2),
        quiet: QUIET,
        settle: SETTLE,
        ready: WAIT,
    }
}

fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(2));
    }
}

fn frame(value: u8) -> VisionFrame {
    VisionFrame::new(
        64,
        32,
        256,
        VisionPixels::Bgrx,
        Zeroizing::new(vec![value; 256 * 32]),
    )
    .unwrap()
}

struct Watched {
    engine: Arc<Engine>,
    session: LiveSession,
    watch: ScreenWatch,
}

/// A watch whose screen the host has said is shared.
fn watched(loader: VisionLoader, lifetime: Duration, keep_every: Duration) -> Watched {
    let watched = unshared(loader, lifetime, keep_every);
    watched.watch.screen_shared();
    watched
}

/// A watch still waiting for the user's screen choice.
fn unshared(loader: VisionLoader, lifetime: Duration, keep_every: Duration) -> Watched {
    let engine = Arc::new(harness().engine);
    let session = screen(&engine, LiveSource::PortalScreen, lifetime);
    let watch = engine
        .watch_paced(&session, loader, pace(keep_every))
        .unwrap();
    Watched {
        engine,
        session,
        watch,
    }
}

const LONG: Duration = Duration::from_secs(60);

fn model(watched: &Watched) -> ModelState {
    watched.watch.status().model
}

#[test]
fn watching_loads_the_model_in_the_background_and_says_when_it_is_ready() {
    let (release, held) = mpsc::channel::<()>();
    let (loader, seen) = loading(Box::new(move |_| {
        held.recv_timeout(WAIT).unwrap();
        thread::sleep(Duration::from_millis(20));
        Ok(())
    }));
    // The loader is held until released below, so a start that waited for it
    // would fail the load instead of returning here still loading.
    let watched = watched(loader, LONG, LONG);
    let status = watched.watch.status();
    assert_eq!(status.model, ModelState::Loading);
    assert_eq!(status.preload, None);
    assert_eq!(status.lease, watched.session.status().id);
    assert_eq!(watched.watch.lease(), status.lease);
    release.send(()).unwrap();
    until("ready", || model(&watched) == ModelState::Ready);
    let preload = watched.watch.status().preload.expect("a measured load");
    assert!(preload.load_ms >= 20, "{preload:?}");
    assert!(preload.total_ms >= preload.load_ms, "{preload:?}");
    assert_eq!(seen.loads.load(Ordering::SeqCst), 1);
    assert!(!seen.released.load(Ordering::SeqCst));
    // Nothing about watching holds the operation gate.
    assert!(watched.engine.reserve().is_ok());
}

#[test]
fn nothing_is_opened_or_loaded_until_the_screen_is_shared() {
    let (loader, seen) = quick();
    let watched = unshared(loader, LONG, Duration::from_millis(5));
    watched.watch.frames().push(frame(1));
    thread::sleep(Duration::from_millis(60));
    assert_eq!(model(&watched), ModelState::AwaitingScreen);
    assert_eq!(seen.opened.load(Ordering::SeqCst), 0);
    assert_eq!(seen.loads.load(Ordering::SeqCst), 0);
    assert_eq!(seen.kept.load(Ordering::SeqCst), 0);
    watched.watch.screen_shared();
    until("ready", || model(&watched) == ModelState::Ready);
    assert_eq!(seen.opened.load(Ordering::SeqCst), 1);
    assert_eq!(seen.loads.load(Ordering::SeqCst), 1);
    // The picture that arrived before then is still held.
    assert!(watched.watch.frames().holds_frame());
    // Saying so again starts nothing again.
    watched.watch.screen_shared();
    thread::sleep(Duration::from_millis(20));
    assert_eq!(model(&watched), ModelState::Ready);
    assert_eq!(seen.opened.load(Ordering::SeqCst), 1);
}

#[test]
fn watching_that_ends_before_the_screen_is_shared_loads_nothing() {
    for how in ENDINGS {
        let (loader, seen) = quick();
        ends_from(unshared, how, loader, |watched| {
            assert_eq!(model(watched), ModelState::AwaitingScreen);
        });
        // The loader and its model are dropped unused.
        until("dropped", || Arc::strong_count(&seen) == 1);
        assert_eq!(seen.opened.load(Ordering::SeqCst), 0, "{how:?}");
        assert_eq!(seen.loads.load(Ordering::SeqCst), 0, "{how:?}");
    }
}

#[test]
fn a_share_that_arrives_after_watching_ended_loads_nothing() {
    let (loader, seen) = quick();
    let watched = unshared(loader, LONG, LONG);
    assert!(watched.session.control().revoke());
    watched.watch.screen_shared();
    assert!(watched.watch.wait_stopped(WAIT));
    assert_eq!(model(&watched), ModelState::Ended);
    assert_eq!(seen.opened.load(Ordering::SeqCst), 0);
}

#[test]
fn a_question_asked_before_the_screen_is_shared_waits_for_the_model() {
    let (loader, seen) = quick();
    let watched = unshared(loader, LONG, LONG);
    watched.watch.frames().push(frame(9));
    thread::scope(|scope| {
        let asking = scope.spawn(|| ask(&watched).0);
        thread::sleep(Duration::from_millis(60));
        assert!(!asking.is_finished());
        watched.watch.screen_shared();
        assert!(asking.join().unwrap().answer.is_ok());
    });
    assert_eq!(seen.asked.load(Ordering::SeqCst), 1);
}

/// A voice session of the engine, whose turns hold the voice slot.
fn voice(engine: &Engine) -> LiveSession {
    engine
        .open_voice_session(UserGesture::confirmed(), LONG, || true)
        .unwrap()
}

#[test]
fn preload_waits_for_a_voice_turn_to_end() {
    let (loader, seen) = quick();
    let watched = unshared(loader, LONG, LONG);
    let voice = voice(&watched.engine);
    let turn = watched.engine.reserve_voice_turn(&voice).unwrap();
    watched.watch.screen_shared();
    until("waiting", || model(&watched) == ModelState::WaitingForVoice);
    thread::sleep(Duration::from_millis(60));
    assert_eq!(model(&watched), ModelState::WaitingForVoice);
    assert_eq!(seen.opened.load(Ordering::SeqCst), 0);
    assert_eq!(seen.loads.load(Ordering::SeqCst), 0);
    drop(turn);
    until("ready", || model(&watched) == ModelState::Ready);
    assert_eq!(seen.opened.load(Ordering::SeqCst), 1);
    assert_eq!(seen.loads.load(Ordering::SeqCst), 1);
}

#[test]
fn a_voice_turn_stops_the_opening_of_the_model_until_it_ends() {
    let (mut opens, seen) = quick();
    let (inside, opening) = mpsc::channel();
    let mut first = true;
    // Verifying the files the first time goes on until it is told to stop.
    let loader: VisionLoader = Box::new(move |cancellation| {
        if std::mem::replace(&mut first, false) {
            inside.send(()).unwrap();
            let deadline = Instant::now() + WAIT;
            while !cancellation.is_cancelled() {
                assert!(Instant::now() < deadline, "never told to stop");
                thread::sleep(Duration::from_millis(2));
            }
            return Err(InferenceError::new(ErrorCode::Cancelled, "stopped"));
        }
        opens(cancellation)
    });
    let watched = watched(loader, LONG, LONG);
    opening.recv_timeout(WAIT).unwrap();
    let voice = voice(&watched.engine);
    let turn = watched.engine.reserve_voice_turn(&voice).unwrap();
    until("waiting", || model(&watched) == ModelState::WaitingForVoice);
    thread::sleep(Duration::from_millis(40));
    assert_eq!(seen.opened.load(Ordering::SeqCst), 0);
    assert_eq!(seen.loads.load(Ordering::SeqCst), 0);
    drop(turn);
    until("ready", || model(&watched) == ModelState::Ready);
    assert_eq!(seen.opened.load(Ordering::SeqCst), 1);
}

/// A first load that goes on until it is told to stop, after saying it began;
/// later loads succeed at once.
fn first_load_endless() -> (VisionLoader, Arc<Seen>, mpsc::Receiver<()>) {
    let (inside, loading_now) = mpsc::channel();
    let mut first = true;
    let (loader, seen) = loading(Box::new(move |check| {
        if std::mem::replace(&mut first, false) {
            inside.send(()).unwrap();
            let deadline = Instant::now() + WAIT;
            loop {
                check()?;
                assert!(Instant::now() < deadline, "never told to stop");
                thread::sleep(Duration::from_millis(2));
            }
        }
        Ok(())
    }));
    (loader, seen, loading_now)
}

#[test]
fn a_voice_turn_stops_the_loading_of_the_model_until_it_ends() {
    let (loader, seen, loading_now) = first_load_endless();
    let watched = watched(loader, LONG, LONG);
    loading_now.recv_timeout(WAIT).unwrap();
    let voice = voice(&watched.engine);
    let turn = watched.engine.reserve_voice_turn(&voice).unwrap();
    until("waiting", || model(&watched) == ModelState::WaitingForVoice);
    thread::sleep(Duration::from_millis(40));
    assert_eq!(seen.loads.load(Ordering::SeqCst), 1);
    assert!(!seen.released.load(Ordering::SeqCst));
    drop(turn);
    until("ready", || model(&watched) == ModelState::Ready);
    // The files are not opened and verified a second time.
    assert_eq!(seen.opened.load(Ordering::SeqCst), 1);
    assert_eq!(seen.loads.load(Ordering::SeqCst), 2);
}

#[test]
fn a_voice_turn_starts_at_once_while_the_model_is_busy_loading() {
    let (inside, busy) = mpsc::channel();
    let (release, held) = mpsc::channel::<()>();
    // Inside one native call, which hears nothing.
    let (loader, _) = loading(Box::new(move |_| {
        inside.send(()).unwrap();
        held.recv_timeout(WAIT).unwrap();
        Ok(())
    }));
    let watched = watched(loader, LONG, LONG);
    busy.recv_timeout(WAIT).unwrap();
    let voice = voice(&watched.engine);
    let began = Instant::now();
    let turn = watched.engine.reserve_voice_turn(&voice);
    let took = began.elapsed();
    assert!(turn.is_ok());
    assert!(took < Duration::from_millis(250), "{took:?}");
    release.send(()).unwrap();
}

#[test]
fn a_lost_model_is_loaded_again_only_after_the_voice_turn() {
    let (loader, seen) = quick();
    let watched = watched(loader, LONG, Duration::from_millis(10));
    until("ready", || model(&watched) == ModelState::Ready);
    let voice = voice(&watched.engine);
    let turn = watched.engine.reserve_voice_turn(&voice).unwrap();
    seen.lost.store(true, Ordering::SeqCst);
    until("waiting", || model(&watched) == ModelState::WaitingForVoice);
    thread::sleep(Duration::from_millis(40));
    assert_eq!(seen.loads.load(Ordering::SeqCst), 1);
    drop(turn);
    until("ready", || model(&watched) == ModelState::Ready);
    assert_eq!(seen.loads.load(Ordering::SeqCst), 2);
}

#[test]
fn the_screen_model_is_not_loaded_while_a_cloud_voice_session_is_on() {
    let (loader, seen) = quick();
    let watched = unshared(loader, LONG, LONG);
    let cloud = watched
        .engine
        .live_slots
        .claim_cloud_voice()
        .unwrap_or_else(|_| panic!("the cloud voice slot is free"));
    watched.watch.screen_shared();
    until("waiting", || model(&watched) == ModelState::WaitingForVoice);
    thread::sleep(Duration::from_millis(40));
    assert_eq!(seen.loads.load(Ordering::SeqCst), 0);
    drop(cloud);
    until("ready", || model(&watched) == ModelState::Ready);
    assert_eq!(seen.loads.load(Ordering::SeqCst), 1);
}

#[test]
fn watching_that_ends_while_preload_waits_for_voice_loads_nothing() {
    for how in ENDINGS {
        let (loader, seen) = quick();
        let held = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&held);
        ends_from(unshared, how, loader, move |watched| {
            *slot.lock().unwrap() = Some(
                watched
                    .engine
                    .live_slots
                    .claim(ResourceSlot::VoiceInference)
                    .unwrap_or_else(|_| panic!("the voice slot is free")),
            );
            watched.watch.screen_shared();
            until("waiting", || model(watched) == ModelState::WaitingForVoice);
        });
        until("dropped", || Arc::strong_count(&seen) == 1);
        assert_eq!(seen.opened.load(Ordering::SeqCst), 0, "{how:?}");
    }
}

#[test]
fn a_question_waiting_for_the_model_is_refused_as_soon_as_voice_starts() {
    let (loader, seen, loading_now) = first_load_endless();
    let watched = watched(loader, LONG, LONG);
    watched.watch.frames().push(frame(9));
    loading_now.recv_timeout(WAIT).unwrap();
    let voice = voice(&watched.engine);
    thread::scope(|scope| {
        let asking = scope.spawn(|| ask(&watched).0);
        thread::sleep(Duration::from_millis(40));
        let turn = watched.engine.reserve_voice_turn(&voice).unwrap();
        // Answered while the turn goes on: it is not queued behind it.
        let reply = asking.join().unwrap();
        assert_eq!(reply.receipt.refusal, Some(AskRefusal::VoiceActive));
        drop(turn);
    });
    assert_eq!(seen.asked.load(Ordering::SeqCst), 0);
}

#[test]
fn a_model_that_cannot_be_loaded_is_released_and_reported() {
    for during_loader in [true, false] {
        let (loader, seen) = loading(Box::new(|_| {
            Err(InferenceError::new(ErrorCode::LoadFailed, "no model"))
        }));
        let loader: VisionLoader = if during_loader {
            drop(loader);
            Box::new(|_| Err(InferenceError::new(ErrorCode::LoadFailed, "no model")))
        } else {
            loader
        };
        let watched = watched(loader, LONG, Duration::from_millis(5));
        until("failed", || {
            model(&watched)
                == ModelState::Failed {
                    code: ErrorCode::LoadFailed,
                    message: "no model".into(),
                }
        });
        until("released", || seen.released.load(Ordering::SeqCst));
        // Watching goes on until the user stops it, and nothing is retried.
        thread::sleep(Duration::from_millis(40));
        assert!(watched.session.control().is_active());
        assert!(seen.loads.load(Ordering::SeqCst) <= 1);
        assert_eq!(seen.kept.load(Ordering::SeqCst), 0);
        watched.watch.stop();
        assert!(watched.watch.wait_stopped(WAIT));
        assert_eq!(model(&watched), ModelState::Ended);
    }
}

#[derive(Debug, Clone, Copy)]
enum Ending {
    Close,
    Revoke,
    SourceEnded,
    Expire,
    Stop,
    DropWatch,
    DropSession,
}

const ENDINGS: [Ending; 7] = [
    Ending::Close,
    Ending::Revoke,
    Ending::SourceEnded,
    Ending::Expire,
    Ending::Stop,
    Ending::DropWatch,
    Ending::DropSession,
];

/// Start watching, end it in the given way, and check that the model is
/// released, the frame dropped and the lease over.
fn ends(how: Ending, loader: VisionLoader, seen: &Seen, started: impl FnOnce(&Watched)) {
    ends_from(watched, how, loader, started);
    until("released", || seen.released.load(Ordering::SeqCst));
}

fn ends_from(
    start: fn(VisionLoader, Duration, Duration) -> Watched,
    how: Ending,
    loader: VisionLoader,
    started: impl FnOnce(&Watched),
) {
    let lifetime = match how {
        Ending::Expire => Duration::from_millis(300),
        _ => LONG,
    };
    let watched = start(loader, lifetime, LONG);
    let frames = watched.watch.frames();
    frames.push(frame(1));
    assert!(frames.holds_frame(), "{how:?}");
    started(&watched);
    let Watched {
        engine: _engine,
        session,
        watch,
    } = watched;
    let control = session.control();
    let (mut session, mut watch) = (Some(session), Some(watch));
    match how {
        Ending::Close => assert!(session.as_ref().unwrap().close()),
        Ending::Revoke => assert!(control.revoke()),
        Ending::SourceEnded => assert!(control.source_ended()),
        Ending::Expire => {}
        Ending::Stop => watch.as_ref().unwrap().stop(),
        Ending::DropWatch => watch = None,
        Ending::DropSession => session = None,
    }
    until("frame dropped", || !frames.holds_frame());
    assert!(!control.is_active(), "{how:?}");
    // A frame arriving late is not kept.
    frames.push(frame(2));
    assert!(!frames.holds_frame(), "{how:?}");
    if let Some(watch) = &watch {
        assert!(watch.wait_stopped(WAIT), "{how:?}");
        assert_eq!(watch.status().model, ModelState::Ended, "{how:?}");
    }
    if let (Ending::Revoke, Some(session)) = (how, &session) {
        until("receipt", || {
            matches!(
                session.status().phase,
                LivePhase::Closed { receipt } if receipt.reason == TerminalReason::Revoked
            )
        });
    }
}

#[test]
fn the_end_of_watching_releases_the_model_and_drops_the_frame() {
    for how in ENDINGS {
        let (loader, seen) = quick();
        ends(how, loader, &seen, |watched| {
            until("ready", || model(watched) == ModelState::Ready);
        });
    }
}

#[test]
fn watching_that_ends_while_the_model_loads_stops_the_loading() {
    for how in ENDINGS {
        let (inside, loading_now) = mpsc::channel();
        // Loads until it is told to stop.
        let (loader, seen) = loading(Box::new(move |check| {
            inside.send(()).unwrap();
            let deadline = Instant::now() + WAIT;
            while Instant::now() < deadline {
                check()?;
                thread::sleep(Duration::from_millis(2));
            }
            panic!("never told to stop")
        }));
        ends(how, loader, &seen, |_| {
            loading_now.recv_timeout(WAIT).unwrap();
        });
    }
}

#[test]
fn the_frame_is_dropped_even_while_the_model_is_busy() {
    let (inside, busy) = mpsc::channel();
    let (release, held) = mpsc::channel::<()>();
    // Loads without listening, as a model does inside one native call.
    let (loader, seen) = loading(Box::new(move |_| {
        inside.send(()).unwrap();
        held.recv_timeout(WAIT).unwrap();
        Ok(())
    }));
    let watched = watched(loader, LONG, LONG);
    let frames = watched.watch.frames();
    frames.push(frame(1));
    busy.recv_timeout(WAIT).unwrap();
    assert!(watched.session.control().revoke());
    until("frame dropped", || !frames.holds_frame());
    assert!(!seen.released.load(Ordering::SeqCst));
    assert!(!watched.watch.wait_stopped(Duration::from_millis(20)));
    release.send(()).unwrap();
    assert!(watched.watch.wait_stopped(WAIT));
    assert!(seen.released.load(Ordering::SeqCst));
}

#[test]
fn watching_that_ends_while_the_model_is_prepared_cancels_the_preparing() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let noticed = Arc::clone(&cancelled);
    let (inside, preparing) = mpsc::channel();
    let loader: VisionLoader = Box::new(move |cancellation| {
        inside.send(()).unwrap();
        let deadline = Instant::now() + WAIT;
        while !cancellation.is_cancelled() {
            assert!(Instant::now() < deadline, "never cancelled");
            thread::sleep(Duration::from_millis(2));
        }
        noticed.store(true, Ordering::SeqCst);
        Err(InferenceError::new(ErrorCode::Cancelled, "stopped"))
    });
    let watched = watched(loader, LONG, LONG);
    preparing.recv_timeout(WAIT).unwrap();
    assert!(watched.session.control().revoke());
    assert!(watched.watch.wait_stopped(WAIT));
    assert!(cancelled.load(Ordering::SeqCst));
}

#[test]
fn an_idle_model_is_kept_loaded_and_a_lost_one_is_loaded_again() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let (release, held) = mpsc::channel::<()>();
    let loaded = Arc::clone(&order);
    let (loader, seen) = loading(Box::new(move |_| {
        let mut loaded = loaded.lock().unwrap();
        loaded.push(());
        if loaded.len() == 2 {
            drop(loaded);
            held.recv_timeout(WAIT).unwrap();
        }
        Ok(())
    }));
    let watched = watched(loader, LONG, Duration::from_millis(10));
    until("kept", || seen.kept.load(Ordering::SeqCst) >= 3);
    assert_eq!(model(&watched), ModelState::Ready);
    assert_eq!(seen.loads.load(Ordering::SeqCst), 1);
    let first = watched.watch.status().preload;
    seen.lost.store(true, Ordering::SeqCst);
    until("loading again", || model(&watched) == ModelState::Loading);
    release.send(()).unwrap();
    until("ready again", || model(&watched) == ModelState::Ready);
    assert_eq!(seen.loads.load(Ordering::SeqCst), 2);
    // The figure is the first load's.
    assert_eq!(watched.watch.status().preload, first);
}

#[test]
fn only_an_active_portal_screen_session_of_this_engine_starts_a_model() {
    let engine = Arc::new(harness().engine);
    let elsewhere = Arc::new(harness().engine);
    let refused = |session: &LiveSession| {
        let (loader, seen) = quick();
        let error = engine.watch_screen(session, loader).err().expect("refused");
        // The loader was never run, so no model was ever made.
        thread::sleep(Duration::from_millis(20));
        assert_eq!(seen.loads.load(Ordering::SeqCst), 0);
        error.code
    };
    let synthetic = screen(&engine, LiveSource::Synthetic, LONG);
    assert_eq!(refused(&synthetic), ErrorCode::PolicyDenied);
    synthetic.close();
    let foreign = screen(&elsewhere, LiveSource::PortalScreen, LONG);
    assert_eq!(refused(&foreign), ErrorCode::PolicyDenied);
    let voice = engine
        .open_voice_session(UserGesture::confirmed(), LONG, || true)
        .unwrap();
    assert_eq!(refused(&voice), ErrorCode::PolicyDenied);
    let over = screen(&engine, LiveSource::PortalScreen, LONG);
    over.close();
    assert_eq!(refused(&over), ErrorCode::Cancelled);
}

#[test]
fn only_the_latest_frame_is_held() {
    let frames = ScreenFrames::default();
    assert!(!frames.holds_frame());
    frames.push(frame(1));
    frames.push(frame(2));
    assert_eq!(frames.delivered(), 2);
    assert!(frames.holds_frame());
    frames.close();
    assert!(!frames.holds_frame());
    frames.push(frame(3));
    assert_eq!(frames.delivered(), 2);
}

const QUESTION: &str = "  Which port is open?  ";

fn question(text: &str) -> ScreenAsk {
    ScreenAsk {
        question: Zeroizing::new(text.into()),
        origin: AskOrigin::Typed,
        cancellation: Cancellation::default(),
    }
}

/// The reply and the text passed on while it was made.
fn send(engine: &Engine, watch: Option<&ScreenWatch>, ask: ScreenAsk) -> (ScreenReply, String) {
    let mut passed = String::new();
    let reply = engine.ask_screen(watch, UserGesture::confirmed(), ask, &mut |piece| {
        passed.push_str(piece.value());
        Ok(())
    });
    (reply, passed)
}

fn ask(watched: &Watched) -> (ScreenReply, String) {
    send(&watched.engine, Some(&watched.watch), question(QUESTION))
}

fn code(reply: &ScreenReply) -> ErrorCode {
    reply.answer.as_ref().err().expect("no answer").code
}

/// A ready watch holding one still frame.
fn ready_with(loader: VisionLoader) -> Watched {
    let watched = watched(loader, LONG, LONG);
    watched.watch.frames().push(frame(9));
    until("ready", || model(&watched) == ModelState::Ready);
    watched
}

#[test]
fn a_typed_question_is_answered_from_the_still_screen() {
    let (loader, seen) = quick();
    let watched = ready_with(loader);
    thread::sleep(QUIET);
    let began = Instant::now();
    let (reply, passed) = ask(&watched);
    // A screen that is already still is not waited for.
    assert!(began.elapsed() < SETTLE, "{:?}", began.elapsed());
    assert_eq!(reply.receipt.refusal, None);
    assert_eq!(reply.receipt.frame, Some(FrameState::Settled));
    let answer = reply.answer.unwrap();
    assert_eq!(answer.text.value().as_str(), "Port 5817.");
    assert_eq!(passed, "Port 5817.");
    assert!(!answer.cut && !answer.image_only);
    assert_eq!(answer.receipt.session, watched.watch.lease());
    assert_eq!(seen.pixel.load(Ordering::SeqCst), 9);
    let prompt = seen.prompt.lock().unwrap().clone();
    assert!(!prompt.contains("changing"), "{prompt}");
    assert!(prompt.ends_with("Open port 5817 on host\nQuestion: Which port is open?"));
    // Watching goes on, with the same model and nothing held for the ask.
    assert!(watched.engine.reserve().is_ok());
    assert!(ask(&watched).0.answer.is_ok());
    assert_eq!(seen.loads.load(Ordering::SeqCst), 1);
}

/// Pushes a frame every few milliseconds, taking its value from `value`.
struct Pushing(Arc<AtomicBool>, Option<thread::JoinHandle<()>>);

impl Pushing {
    fn start(frames: ScreenFrames, value: impl Fn(u32) -> u8 + Send + 'static) -> Self {
        let over = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&over);
        let pushing = thread::spawn(move || {
            for turn in 0.. {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                frames.push(frame(value(turn)));
                thread::sleep(Duration::from_millis(5));
            }
        });
        Self(over, Some(pushing))
    }
}

impl Drop for Pushing {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
        self.1.take().unwrap().join().unwrap();
    }
}

#[test]
fn a_screen_that_never_holds_still_is_sent_late_and_noted() {
    let (loader, seen) = quick();
    let watched = ready_with(loader);
    let _moving = Pushing::start(watched.watch.frames(), |turn| 20 + (turn % 2) as u8);
    thread::sleep(Duration::from_millis(20));
    let began = Instant::now();
    let (reply, _) = ask(&watched);
    assert!(began.elapsed() >= SETTLE, "{:?}", began.elapsed());
    assert_eq!(reply.receipt.frame, Some(FrameState::Changing));
    assert!(reply.answer.is_ok());
    // The latest frame, not the one held when the question came.
    assert!([20, 21].contains(&seen.pixel.load(Ordering::SeqCst)));
    let prompt = seen.prompt.lock().unwrap().clone();
    let note = prompt.find("still changing").expect("the app's note");
    assert!(note < prompt.find("Text read from the screen").unwrap());
}

#[test]
fn a_stream_repeating_the_same_picture_is_still() {
    let (loader, _) = quick();
    let watched = ready_with(loader);
    let _repeating = Pushing::start(watched.watch.frames(), |_| 9);
    thread::sleep(QUIET);
    let began = Instant::now();
    let (reply, _) = ask(&watched);
    assert!(began.elapsed() < SETTLE, "{:?}", began.elapsed());
    assert_eq!(reply.receipt.frame, Some(FrameState::Settled));
}

#[test]
fn a_question_waits_for_a_screen_that_has_just_changed() {
    let (loader, seen) = quick();
    let watched = ready_with(loader);
    thread::sleep(QUIET);
    watched.watch.frames().push(frame(30));
    let began = Instant::now();
    let (reply, _) = ask(&watched);
    assert!(began.elapsed() >= QUIET / 2, "{:?}", began.elapsed());
    assert_eq!(reply.receipt.frame, Some(FrameState::Settled));
    assert_eq!(seen.pixel.load(Ordering::SeqCst), 30);
}

#[test]
fn without_any_frame_the_question_times_out() {
    let (loader, seen) = quick();
    let watched = watched(loader, LONG, LONG);
    until("ready", || model(&watched) == ModelState::Ready);
    let (reply, _) = ask(&watched);
    assert_eq!(code(&reply), ErrorCode::TimedOut);
    assert_eq!((reply.receipt.frame, reply.receipt.refusal), (None, None));
    assert_eq!(seen.asked.load(Ordering::SeqCst), 0);
    // A first frame arriving while the question waits is used.
    let frames = watched.watch.frames();
    let late = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        frames.push(frame(40));
    });
    assert!(ask(&watched).0.answer.is_ok());
    assert_eq!(seen.pixel.load(Ordering::SeqCst), 40);
    late.join().unwrap();
}

/// A model that loads when told to, or when watching ends.
fn held_loading() -> (VisionLoader, Arc<Seen>, mpsc::Sender<()>) {
    let (release, held) = mpsc::channel::<()>();
    let (loader, seen) = loading(Box::new(move |check| {
        let deadline = Instant::now() + WAIT;
        while held.try_recv().is_err() {
            check()?;
            assert!(Instant::now() < deadline, "never released");
            thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }));
    (loader, seen, release)
}

#[test]
fn a_question_asked_while_the_model_loads_waits_for_it() {
    let (loader, seen, release) = held_loading();
    let watched = watched(loader, LONG, LONG);
    watched.watch.frames().push(frame(9));
    let releasing = thread::spawn(move || {
        thread::sleep(Duration::from_millis(80));
        release.send(()).unwrap();
    });
    let began = Instant::now();
    let (reply, _) = ask(&watched);
    assert!(began.elapsed() >= Duration::from_millis(80));
    assert_eq!(reply.answer.unwrap().text.value().as_str(), "Port 5817.");
    assert_eq!(seen.loads.load(Ordering::SeqCst), 1);
    releasing.join().unwrap();
}

#[test]
fn a_question_waiting_for_the_model_can_be_cancelled_or_ended() {
    // Cancelled: the question stops and watching goes on.
    let (loader, seen, release) = held_loading();
    let watched = watched(loader, LONG, LONG);
    watched.watch.frames().push(frame(9));
    let waiting = question(QUESTION);
    let cancellation = waiting.cancellation.clone();
    let cancelling = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        cancellation.cancel();
    });
    let (reply, _) = send(&watched.engine, Some(&watched.watch), waiting);
    assert_eq!(code(&reply), ErrorCode::Cancelled);
    assert_eq!(model(&watched), ModelState::Loading);
    release.send(()).unwrap();
    assert!(ask(&watched).0.answer.is_ok());
    assert_eq!(seen.asked.load(Ordering::SeqCst), 1);
    cancelling.join().unwrap();

    // Ended: the question stops and the loading with it.
    let (loader, seen, _release) = held_loading();
    let watched = self::watched(loader, LONG, LONG);
    watched.watch.frames().push(frame(9));
    let control = watched.session.control();
    let revoking = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        control.revoke();
    });
    assert_eq!(code(&ask(&watched).0), ErrorCode::Cancelled);
    assert!(watched.watch.wait_stopped(WAIT));
    assert_eq!(seen.asked.load(Ordering::SeqCst), 0);
    revoking.join().unwrap();
}

#[test]
fn a_question_does_not_wait_for_ever_for_the_model() {
    let engine = Arc::new(harness().engine);
    let session = screen(&engine, LiveSource::PortalScreen, LONG);
    let (loader, _, _release) = held_loading();
    let watch = engine
        .watch_paced(
            &session,
            loader,
            Pace {
                ready: Duration::from_millis(40),
                ..pace(LONG)
            },
        )
        .unwrap();
    let (reply, _) = send(&engine, Some(&watch), question(QUESTION));
    assert_eq!(code(&reply), ErrorCode::TimedOut);
}

#[test]
fn what_cannot_be_asked_is_refused_with_its_reason_before_the_model_sees_it() {
    let (loader, seen) = quick();
    let watched = ready_with(loader);
    let engine = &watched.engine;
    let watch = Some(&watched.watch);
    let refused = |watch: Option<&ScreenWatch>, ask: ScreenAsk, why: AskRefusal, expected| {
        let (reply, passed) = send(engine, watch, ask);
        assert_eq!(reply.receipt.refusal, Some(why));
        assert_eq!(reply.receipt.outcome, AskOutcome::Refused);
        assert_eq!(reply.receipt.error, Some(expected));
        assert_eq!(reply.receipt.frame, None);
        assert_eq!(code(&reply), expected, "{why:?}");
        let message = reply.answer.err().unwrap().message;
        assert!(message.len() > 10, "{why:?}");
        assert!(passed.is_empty());
        message
    };
    let dictated = ScreenAsk {
        origin: AskOrigin::Dictated,
        ..question(QUESTION)
    };
    refused(
        watch,
        dictated,
        AskRefusal::NotTyped,
        ErrorCode::PolicyDenied,
    );
    let long = "x".repeat(MAX_SCREEN_QUESTION_BYTES + 1);
    for text in ["", "  ", long.as_str()] {
        refused(
            watch,
            question(text),
            AskRefusal::InvalidQuestion,
            ErrorCode::InvalidConfig,
        );
    }
    refused(
        None,
        question(QUESTION),
        AskRefusal::NotWatching,
        ErrorCode::PolicyDenied,
    );
    let other = engine.reserve().unwrap();
    refused(watch, question(QUESTION), AskRefusal::Busy, ErrorCode::Busy);
    drop(other);
    let voice = engine
        .open_voice_session(UserGesture::confirmed(), LONG, || true)
        .unwrap();
    // A voice session between turns does not stand in the way.
    assert!(ask(&watched).0.answer.is_ok());
    let turn = engine.reserve_voice_turn(&voice).unwrap();
    let message = refused(
        watch,
        question(QUESTION),
        AskRefusal::VoiceActive,
        ErrorCode::Busy,
    );
    assert!(message.contains("voice"), "{message}");
    drop(turn);
    assert_eq!(seen.asked.load(Ordering::SeqCst), 1);
    // Refusals queue nothing: only what is asked afresh runs.
    thread::sleep(Duration::from_millis(30));
    assert_eq!(seen.asked.load(Ordering::SeqCst), 1);
    assert!(watched.session.control().revoke());
    refused(
        watch,
        question(QUESTION),
        AskRefusal::NotWatching,
        ErrorCode::PolicyDenied,
    );
}

#[test]
fn a_model_that_failed_to_load_refuses_questions() {
    let (loader, seen) = loading(Box::new(|_| {
        Err(InferenceError::new(ErrorCode::LoadFailed, "no model here"))
    }));
    let watched = watched(loader, LONG, LONG);
    watched.watch.frames().push(frame(9));
    // Asked while it is still loading, and again afterwards.
    for _ in 0..2 {
        let (reply, _) = ask(&watched);
        assert_eq!(reply.receipt.refusal, Some(AskRefusal::ModelUnavailable));
        assert_eq!(code(&reply), ErrorCode::LoadFailed);
        assert_eq!(reply.answer.err().unwrap().message, "no model here");
        until("released", || seen.released.load(Ordering::SeqCst));
    }
    assert_eq!(seen.asked.load(Ordering::SeqCst), 0);
}

#[test]
fn a_voice_turn_that_starts_while_the_question_waits_refuses_it() {
    let (loader, seen, release) = held_loading();
    let watched = watched(loader, LONG, LONG);
    watched.watch.frames().push(frame(9));
    let voice = watched
        .engine
        .open_voice_session(UserGesture::confirmed(), LONG, || true)
        .unwrap();
    thread::scope(|scope| {
        let asking = scope.spawn(|| ask(&watched).0);
        thread::sleep(Duration::from_millis(40));
        let turn = watched.engine.reserve_voice_turn(&voice).unwrap();
        release.send(()).unwrap();
        let reply = asking.join().unwrap();
        assert_eq!(reply.receipt.refusal, Some(AskRefusal::VoiceActive));
        drop(turn);
    });
    assert_eq!(seen.asked.load(Ordering::SeqCst), 0);
}

#[test]
fn one_question_is_answered_at_a_time() {
    let (inside, answering_now) = mpsc::channel();
    let (release, held) = mpsc::channel::<()>();
    let (loader, seen) = answering(Box::new(move |_, on_text| {
        inside.send(()).unwrap();
        held.recv_timeout(WAIT).unwrap();
        on_text("done")
    }));
    let watched = ready_with(loader);
    thread::scope(|scope| {
        let first = scope.spawn(|| ask(&watched).0);
        answering_now.recv_timeout(WAIT).unwrap();
        let (second, _) = ask(&watched);
        assert_eq!(second.receipt.refusal, Some(AskRefusal::AskInProgress));
        release.send(()).unwrap();
        assert!(first.join().unwrap().answer.is_ok());
    });
    assert_eq!(seen.asked.load(Ordering::SeqCst), 1);
}

/// An answer that goes on until something stops it, after saying it began.
fn endless() -> (Answer, mpsc::Receiver<()>) {
    let (inside, answering) = mpsc::channel();
    let answer: Answer = Box::new(move |check, on_text| {
        on_text("part ")?;
        inside.send(()).unwrap();
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            check()?;
            thread::sleep(Duration::from_millis(2));
        }
        panic!("never stopped")
    });
    (answer, answering)
}

#[test]
fn the_end_of_watching_stops_a_question_being_answered() {
    // The watch is borrowed by the question, so it cannot be dropped under it.
    for how in [
        Ending::Close,
        Ending::Revoke,
        Ending::SourceEnded,
        Ending::Expire,
        Ending::Stop,
    ] {
        let (answer, answering_now) = endless();
        let (loader, seen) = answering(answer);
        let lifetime = match how {
            Ending::Expire => Duration::from_millis(400),
            _ => LONG,
        };
        let watched = watched(loader, lifetime, LONG);
        let frames = watched.watch.frames();
        frames.push(frame(9));
        thread::scope(|scope| {
            let asking = scope.spawn(|| ask(&watched));
            answering_now.recv_timeout(WAIT).unwrap();
            match how {
                Ending::Close => assert!(watched.session.close()),
                Ending::Revoke => assert!(watched.session.control().revoke()),
                Ending::SourceEnded => assert!(watched.session.control().source_ended()),
                Ending::Stop => watched.watch.stop(),
                _ => {}
            }
            let (reply, passed) = asking.join().unwrap();
            assert_eq!(code(&reply), ErrorCode::Cancelled, "{how:?}");
            assert_eq!(reply.receipt.frame, Some(FrameState::Settled));
            assert_eq!(passed, "part ", "{how:?}");
        });
        assert!(watched.watch.wait_stopped(WAIT), "{how:?}");
        assert!(seen.released.load(Ordering::SeqCst), "{how:?}");
        assert!(!frames.holds_frame(), "{how:?}");
        assert!(watched.engine.reserve().is_ok());
    }
}

#[test]
fn dropping_the_session_stops_a_question_being_answered() {
    let (answer, answering_now) = endless();
    let (loader, seen) = answering(answer);
    let Watched {
        engine,
        session,
        watch,
    } = ready_with(loader);
    thread::scope(|scope| {
        let asking = scope.spawn(|| send(&engine, Some(&watch), question(QUESTION)).0);
        answering_now.recv_timeout(WAIT).unwrap();
        drop(session);
        assert_eq!(code(&asking.join().unwrap()), ErrorCode::Cancelled);
    });
    assert!(watch.wait_stopped(WAIT));
    assert!(seen.released.load(Ordering::SeqCst));
}

#[test]
fn a_cancelled_question_leaves_watching_on_and_a_lost_model_is_loaded_again() {
    let (mut unending, answering_now) = endless();
    let mut turn = 0;
    let (loader, seen) = answering(Box::new(move |check, on_text| {
        turn += 1;
        if turn == 1 {
            unending(check, on_text)
        } else {
            on_text("again")
        }
    }));
    let watched = ready_with(loader);
    let waiting = question(QUESTION);
    let cancellation = waiting.cancellation.clone();
    thread::scope(|scope| {
        let asking = scope.spawn(|| send(&watched.engine, Some(&watched.watch), waiting).0);
        answering_now.recv_timeout(WAIT).unwrap();
        // Ending the helper is how a model call is interrupted.
        seen.lost.store(true, Ordering::SeqCst);
        cancellation.cancel();
        assert_eq!(code(&asking.join().unwrap()), ErrorCode::Cancelled);
    });
    assert!(watched.session.control().is_active());
    until("loaded again", || seen.loads.load(Ordering::SeqCst) == 2);
    let again = ask(&watched).0.answer.unwrap();
    assert_eq!(again.text.value().as_str(), "again");
}

#[test]
fn a_host_that_cannot_take_the_text_stops_the_question() {
    let (answer, _answering) = endless();
    let (loader, _) = answering(answer);
    let watched = ready_with(loader);
    let reply = watched.engine.ask_screen(
        Some(&watched.watch),
        UserGesture::confirmed(),
        question(QUESTION),
        &mut |_| Err(InferenceError::new(ErrorCode::StreamClosed, "window gone")),
    );
    assert_eq!(code(&reply), ErrorCode::StreamClosed);
    assert!(watched.session.control().is_active());
    until("free", || watched.engine.reserve().is_ok());
}

const SECRETS: [&str; 5] = ["Which", "port is open", "5817", "on host", "screenshot"];

/// A receipt names no word of the question, the screen or the answer.
fn holds_no_content(receipt: &ScreenAskReceipt) {
    let recorded = serde_json::to_string(receipt).unwrap() + &format!("{receipt:?}");
    for content in SECRETS {
        assert!(!recorded.contains(content), "{content}: {recorded}");
    }
}

/// The one receipt kept for a reply.
fn kept(engine: &Engine, reply: &ScreenReply) -> ScreenAskReceipt {
    let kept = engine.screen_ask_receipts();
    assert_eq!(kept.last(), Some(&reply.receipt));
    holds_no_content(&reply.receipt);
    reply.receipt.clone()
}

#[test]
fn an_answered_question_has_a_receipt_of_what_happened() {
    let (loader, _) = quick();
    let watched = ready_with(loader);
    thread::sleep(QUIET);
    assert!(watched.engine.screen_ask_receipts().is_empty());
    let (reply, _) = ask(&watched);
    let receipt = kept(&watched.engine, &reply);
    assert_eq!(receipt.lease, Some(watched.watch.lease()));
    assert_eq!(receipt.outcome, AskOutcome::Answered);
    assert_eq!((receipt.error, receipt.refusal), (None, None));
    assert_eq!(receipt.frame, Some(FrameState::Settled));
    assert_eq!((receipt.ocr, receipt.ocr_error), (OcrStatus::Read, None));
    assert!(!receipt.truncated && !receipt.image_only);
    assert_eq!(receipt.selection, Some(SelectionMode::Whole));
    assert_eq!(receipt.model.as_deref(), Some("stand-in-vision"));
    let timings = receipt.timings;
    for phase in [
        timings.ready_wait_ms,
        timings.settle_ms,
        timings.ocr_ms,
        timings.waited_ms,
        timings.selection_ms,
        timings.load_ms,
        timings.image_ms,
        timings.prompt_ms,
        timings.first_text_ms,
    ] {
        assert!(phase.is_some(), "{timings:?}");
    }
    assert_eq!((timings.image_ms, timings.prompt_ms), (Some(11), Some(12)));
    // The host passes exactly these fields on.
    let value = serde_json::to_value(&receipt).unwrap();
    let fields: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        fields,
        [
            "cancelReason",
            "error",
            "frame",
            "id",
            "imageOnly",
            "lease",
            "model",
            "ocr",
            "ocrError",
            "origin",
            "outcome",
            "refusal",
            "selection",
            "timings",
            "truncated",
        ]
    );
    assert_eq!(value["origin"], "typed");
    assert_eq!(value["outcome"], "answered");
    assert_eq!(value["frame"], "settled");
    assert_eq!(value["selection"], "whole");
}

#[test]
fn cut_picture_only_and_changing_answers_are_receipted_as_such() {
    let (loader, seen) = quick();
    let watched = ready_with(loader);
    seen.truncated.store(true, Ordering::SeqCst);
    let receipt = kept(&watched.engine, &ask(&watched).0);
    assert_eq!(receipt.outcome, AskOutcome::Cut);
    assert!(receipt.truncated && !receipt.image_only);
    for (screen, ocr, ocr_error) in [
        (BLANK, OcrStatus::NoText, None),
        (
            UNREADABLE,
            OcrStatus::Failed,
            Some(ErrorCode::UnsupportedCapability),
        ),
    ] {
        seen.screen.store(screen, Ordering::SeqCst);
        // A cut answer from the picture alone is both, and says both.
        let receipt = kept(&watched.engine, &ask(&watched).0);
        assert_eq!(receipt.outcome, AskOutcome::ImageOnly);
        assert!(receipt.truncated && receipt.image_only);
        assert_eq!((receipt.ocr, receipt.ocr_error), (ocr, ocr_error));
        assert_eq!(receipt.error, None);
        assert_eq!(receipt.selection.is_some(), screen == BLANK);
    }
    seen.screen.store(READS, Ordering::SeqCst);
    seen.truncated.store(false, Ordering::SeqCst);
    let _moving = Pushing::start(watched.watch.frames(), |turn| (turn % 2) as u8);
    thread::sleep(Duration::from_millis(20));
    let receipt = kept(&watched.engine, &ask(&watched).0);
    assert_eq!(receipt.outcome, AskOutcome::Answered);
    assert_eq!(receipt.frame, Some(FrameState::Changing));
    assert!(receipt.timings.settle_ms >= Some(SETTLE.as_millis() as u64));
}

#[test]
fn refused_cancelled_timed_out_and_failed_questions_are_receipted() {
    let mut turn = 0;
    let (loader, _) = answering(Box::new(move |check, on_text| {
        turn += 1;
        match turn {
            1 => Err(InferenceError::new(
                ErrorCode::GenerationFailed,
                "the model said 5817",
            )),
            _ => {
                on_text("5817")?;
                let deadline = Instant::now() + WAIT;
                while Instant::now() < deadline {
                    check()?;
                    thread::sleep(Duration::from_millis(2));
                }
                panic!("never stopped")
            }
        }
    }));
    let watched = watched(loader, LONG, LONG);
    until("ready", || model(&watched) == ModelState::Ready);
    let engine = &watched.engine;

    // No frame yet.
    let receipt = kept(engine, &ask(&watched).0);
    assert_eq!(receipt.outcome, AskOutcome::TimedOut);
    assert_eq!(receipt.error, Some(ErrorCode::TimedOut));
    assert_eq!((receipt.frame, receipt.ocr), (None, OcrStatus::NotUsed));
    assert!(receipt.timings.ready_wait_ms.is_some());
    assert!(receipt.timings.settle_ms >= Some(SETTLE.as_millis() as u64));
    assert_eq!(receipt.timings.ocr_ms, None);

    watched.watch.frames().push(frame(9));
    let receipt = kept(engine, &ask(&watched).0);
    assert_eq!(receipt.outcome, AskOutcome::Failed);
    assert_eq!(receipt.error, Some(ErrorCode::GenerationFailed));
    assert_eq!(receipt.frame, Some(FrameState::Settled));
    // What was reached before the failure is still told.
    assert_eq!(receipt.ocr, OcrStatus::Read);
    assert_eq!(receipt.selection, Some(SelectionMode::Whole));
    assert_eq!(receipt.timings.first_text_ms, None);
    assert_eq!(receipt.timings.image_ms, None);

    let waiting = question(QUESTION);
    let cancellation = waiting.cancellation.clone();
    thread::scope(|scope| {
        let asking = scope.spawn(|| send(engine, Some(&watched.watch), waiting).0);
        thread::sleep(Duration::from_millis(150));
        // Refused while another is answered.
        let receipt = kept(engine, &ask(&watched).0);
        assert_eq!(receipt.outcome, AskOutcome::Refused);
        assert_eq!(receipt.refusal, Some(AskRefusal::AskInProgress));
        assert_eq!(receipt.lease, Some(watched.watch.lease()));
        cancellation.cancel();
        let receipt = kept(engine, &asking.join().unwrap());
        assert_eq!(receipt.outcome, AskOutcome::Cancelled);
        assert_eq!(receipt.error, Some(ErrorCode::Cancelled));
        assert!(receipt.timings.first_text_ms.is_some());
    });

    let receipt = kept(engine, &send(engine, None, question(QUESTION)).0);
    assert_eq!(receipt.outcome, AskOutcome::Refused);
    assert_eq!(receipt.refusal, Some(AskRefusal::NotWatching));
    assert_eq!((receipt.lease, receipt.model), (None, None));

    // One receipt for each question, in order.
    let ids: Vec<u64> = engine
        .screen_ask_receipts()
        .iter()
        .map(|receipt| receipt.id)
        .collect();
    assert_eq!(ids, [1, 2, 3, 4, 5]);
}

#[test]
fn only_the_latest_receipts_are_kept() {
    let engine = harness().engine;
    for _ in 0..MAX_RECEIPTS + 3 {
        send(&engine, None, question(QUESTION));
    }
    let kept = engine.screen_ask_receipts();
    assert_eq!(kept.len(), MAX_RECEIPTS);
    assert_eq!(kept[0].id, 4);
    assert_eq!(kept.last().unwrap().id, MAX_RECEIPTS as u64 + 3);
}

#[test]
fn a_model_thread_that_dies_ends_watching_and_is_receipted_as_a_failure() {
    let (loader, seen) = answering(Box::new(|_, _| panic!("model thread")));
    let watched = ready_with(loader);
    let frames = watched.watch.frames();
    let receipt = kept(&watched.engine, &ask(&watched).0);
    assert_eq!(receipt.outcome, AskOutcome::Failed);
    assert_eq!(receipt.error, Some(ErrorCode::WorkerStopped));
    assert!(watched.watch.wait_stopped(WAIT));
    assert!(!watched.session.control().is_active());
    assert!(!frames.holds_frame());
    assert!(seen.released.load(Ordering::SeqCst));
    assert!(watched.engine.reserve().is_ok());
}
