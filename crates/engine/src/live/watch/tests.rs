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
    inference::{ErrorCode, InferenceError, Result},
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
    live::{LiveRequest, UserGesture},
    tests::harness,
};

const WAIT: Duration = Duration::from_secs(5);

/// What the stand-in model did, seen from the test.
#[derive(Default)]
struct Seen {
    loads: AtomicU32,
    kept: AtomicU32,
    released: AtomicBool,
    /// The next request to stay loaded finds the model gone.
    lost: AtomicBool,
}

/// While the model loads.
type Load = Box<dyn FnMut(&mut dyn FnMut() -> Result<()>) -> Result<()> + Send>;

struct Model {
    seen: Arc<Seen>,
    load: Load,
}

impl VisionRuntime for Model {
    fn model_id(&self) -> &str {
        "stand-in-vision"
    }

    fn observe(
        &mut self,
        _: &VisionRequest<'_>,
        _: &mut Compose<'_>,
        _: &mut dyn FnMut() -> Result<()>,
        _: &mut dyn FnMut(&str) -> Result<()>,
    ) -> Result<VisionReport> {
        panic!("nothing asks in these tests")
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

struct NoReader;

impl ScreenReader for NoReader {
    fn engine(&self) -> &str {
        "no-reader"
    }

    fn read(&mut self, _: &VisionFrame, _: &dyn Fn() -> Result<()>) -> Result<Zeroizing<String>> {
        panic!("nothing asks in these tests")
    }
}

fn loading(load: Load) -> (VisionLoader, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    let model = Model {
        seen: Arc::clone(&seen),
        load,
    };
    let loader: VisionLoader = Box::new(move |_| {
        Ok((
            Box::new(model) as Box<dyn WatchedVision>,
            Box::new(NoReader) as Box<dyn ScreenReader>,
        ))
    });
    (loader, seen)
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

fn pace(keep_every: Duration) -> Pace {
    Pace {
        keep_every,
        poll: Duration::from_millis(2),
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

fn watched(loader: VisionLoader, lifetime: Duration, keep_every: Duration) -> Watched {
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
    let started = Instant::now();
    let watched = watched(loader, LONG, LONG);
    assert!(started.elapsed() < Duration::from_secs(1));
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
    let lifetime = match how {
        Ending::Expire => Duration::from_millis(300),
        _ => LONG,
    };
    let watched = watched(loader, lifetime, LONG);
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
    until("released", || seen.released.load(Ordering::SeqCst));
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
