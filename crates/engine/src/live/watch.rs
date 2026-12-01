//! Screen watching with the vision model kept ready. Watching is the screen
//! lease: the model is loaded when it starts, and everything here ends with it.
//! No lease means no helper process and no frame.
//!
//! One thread owns the model for the length of a watch, so the helper is
//! started, kept and stopped from the same place. Another follows the lease, so
//! the frame is dropped even while the model's thread is busy.

use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use agent_core::{
    inference::{Cancellation, ErrorCode, InferenceError, Result},
    live::{LiveSessionId, LiveSessionKind, LiveSource},
    vision::{ScreenReader, VisionFrame, WatchedVision},
};
use serde::Serialize;

use super::{LiveControl, LiveSession};
use crate::Engine;

#[derive(Clone, Copy)]
struct Pace {
    /// How often a ready model is asked to stay loaded.
    keep_every: Duration,
    /// How often the lease is looked at.
    poll: Duration,
}

const PACE: Pace = Pace {
    // Well inside the helper's two idle minutes.
    keep_every: Duration::from_secs(30),
    poll: Duration::from_millis(10),
};

/// The latest frame of a watched screen. Only one is held, in wiped native
/// memory, and none once watching has ended.
#[derive(Clone, Default)]
pub struct ScreenFrames(Arc<Frames>);

#[derive(Default)]
struct Frames {
    held: Mutex<Held>,
    changed: Condvar,
}

#[derive(Default)]
struct Held {
    latest: Option<VisionFrame>,
    closed: bool,
    delivered: u64,
}

impl ScreenFrames {
    fn held(&self) -> MutexGuard<'_, Held> {
        // Nothing under this lock can leave the slot half written.
        self.0
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Replace the held frame. Dropped once watching has ended.
    pub fn push(&self, frame: VisionFrame) {
        let mut held = self.held();
        if held.closed {
            return;
        }
        held.delivered += 1;
        held.latest = Some(frame);
        self.0.changed.notify_all();
    }

    /// Drop the held frame and accept no more.
    pub fn close(&self) {
        let mut held = self.held();
        held.closed = true;
        held.latest = None;
        self.0.changed.notify_all();
    }

    /// Frames received while watching.
    pub fn delivered(&self) -> u64 {
        self.held().delivered
    }

    pub fn holds_frame(&self) -> bool {
        self.held().latest.is_some()
    }
}

/// Where the vision model of a watch stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelState {
    Loading,
    Ready,
    /// It could not be loaded. Watching goes on until the user stops it, and
    /// nothing can be asked.
    Failed {
        code: ErrorCode,
        message: String,
    },
    /// Watching has ended and the model has been released.
    Ended,
}

/// How long the first load of a watch took.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preload {
    /// Finding, verifying and opening what the model needs.
    pub open_ms: u64,
    /// Starting the helper and loading the model into it.
    pub load_ms: u64,
    pub total_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchStatus {
    pub lease: LiveSessionId,
    pub model: ModelState,
    pub preload: Option<Preload>,
    /// Frames received from the screen.
    pub frames: u64,
}

/// The model of a watch and what reads the screen's text for it.
pub type VisionParts = (Box<dyn WatchedVision>, Box<dyn ScreenReader>);

/// Prepares the parts on the watch's own thread. It must give up when the
/// cancellation it is given is cancelled, which the end of watching does.
pub type VisionLoader = Box<dyn FnOnce(&Cancellation) -> Result<VisionParts> + Send>;

struct Watch {
    control: LiveControl,
    lease: LiveSessionId,
    frames: ScreenFrames,
    /// Cancelled when watching ends.
    ending: Cancellation,
    state: Mutex<(ModelState, Option<Preload>)>,
    stopped: Condvar,
}

impl Watch {
    fn state(&self) -> MutexGuard<'_, (ModelState, Option<Preload>)> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set(&self, model: ModelState) {
        self.state().0 = model;
        self.stopped.notify_all();
    }

    fn live(&self) -> bool {
        !self.ending.is_cancelled() && self.control.is_active()
    }

    fn check(&self) -> Result<()> {
        if self.live() { Ok(()) } else { Err(ended()) }
    }
}

/// The model of one screen watch. Dropping it ends watching.
pub struct ScreenWatch(Arc<Watch>);

impl ScreenWatch {
    /// Where the host puts the screen's frames.
    pub fn frames(&self) -> ScreenFrames {
        self.0.frames.clone()
    }

    pub fn lease(&self) -> LiveSessionId {
        self.0.lease
    }

    pub fn status(&self) -> WatchStatus {
        let (model, preload) = self.0.state().clone();
        WatchStatus {
            lease: self.0.lease,
            model,
            preload,
            frames: self.0.frames.delivered(),
        }
    }

    /// End watching: cancel the lease, drop the frame and have the model
    /// released. Does not wait for that release.
    pub fn stop(&self) {
        self.0.control.cancel();
        self.0.ending.cancel();
        self.0.frames.close();
    }

    /// Wait until the model has been released. False if it still is not.
    pub fn wait_stopped(&self, timeout: Duration) -> bool {
        let state = self.0.state();
        let (state, _) = self
            .0
            .stopped
            .wait_timeout_while(state, timeout, |state| state.0 != ModelState::Ended)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.0 == ModelState::Ended
    }
}

impl Drop for ScreenWatch {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Engine {
    /// Start the vision model for a screen watch the user has allowed. It
    /// loads in the background; [`ScreenWatch::status`] says where it stands.
    pub fn watch_screen(
        self: &Arc<Self>,
        session: &LiveSession,
        loader: VisionLoader,
    ) -> Result<ScreenWatch> {
        self.watch_paced(session, loader, PACE)
    }

    fn watch_paced(
        self: &Arc<Self>,
        session: &LiveSession,
        loader: VisionLoader,
        pace: Pace,
    ) -> Result<ScreenWatch> {
        let shared = &session.0;
        if shared.negotiation.kind != LiveSessionKind::Screen
            || shared.source != LiveSource::PortalScreen
            || !Arc::ptr_eq(&self.policy, &shared.policy)
        {
            return Err(InferenceError::new(
                ErrorCode::PolicyDenied,
                "Only screen watching can use the screen model.",
            ));
        }
        let control = session.control();
        if !control.is_active() {
            return Err(ended());
        }
        let watch = Arc::new(Watch {
            control,
            lease: shared.id,
            frames: ScreenFrames::default(),
            ending: Cancellation::default(),
            state: Mutex::new((ModelState::Loading, None)),
            stopped: Condvar::new(),
        });
        let follower = Arc::clone(&watch);
        spawn("agent-screen-lease", move || follow(&follower, pace))?;
        let held = Arc::clone(&watch);
        if let Err(error) = spawn("agent-screen-watch", move || keep(&held, loader, pace)) {
            watch.ending.cancel();
            return Err(error);
        }
        Ok(ScreenWatch(watch))
    }
}

fn spawn(name: &str, run: impl FnOnce() + Send + 'static) -> Result<()> {
    thread::Builder::new()
        .name(name.into())
        .spawn(run)
        .map(drop)
        .map_err(|_| InferenceError::new(ErrorCode::LoadFailed, "Screen watching could not start."))
}

/// Drop the frame and stop the loading as soon as the lease ends.
fn follow(watch: &Watch, pace: Pace) {
    while watch.live() {
        thread::sleep(pace.poll);
    }
    watch.ending.cancel();
    watch.frames.close();
}

/// Own the model from its loading until watching ends.
fn keep(watch: &Watch, loader: VisionLoader, pace: Pace) {
    // Released in this order: the model, then the end is announced.
    {
        let mut parts = prepare(watch, loader);
        let mut kept = Instant::now();
        while watch.live() {
            thread::sleep(pace.poll);
            let Some((runtime, _)) = parts.as_mut() else {
                continue;
            };
            if kept.elapsed() < pace.keep_every {
                continue;
            }
            kept = Instant::now();
            if !runtime.keep_loaded() && !load(watch, runtime.as_mut()) {
                parts = None;
            }
        }
    }
    watch.frames.close();
    watch.set(ModelState::Ended);
}

/// The first load of a watch. `None` when it failed or watching ended.
fn prepare(watch: &Watch, loader: VisionLoader) -> Option<VisionParts> {
    let began = Instant::now();
    let loaded = loader(&watch.ending).and_then(|mut parts| {
        watch.check()?;
        let open_ms = millis(began);
        let loading = Instant::now();
        parts.0.load(&mut || watch.check())?;
        watch.check()?;
        let preload = Preload {
            open_ms,
            load_ms: millis(loading),
            total_ms: millis(began),
        };
        Ok((parts, preload))
    });
    match loaded {
        Ok((parts, preload)) => {
            watch.state().1 = Some(preload);
            watch.set(ModelState::Ready);
            Some(parts)
        }
        Err(error) => {
            failed(watch, error);
            None
        }
    }
}

/// Load a model that is no longer loaded.
fn load(watch: &Watch, runtime: &mut dyn WatchedVision) -> bool {
    watch.set(ModelState::Loading);
    match runtime.load(&mut || watch.check()) {
        Ok(()) => {
            watch.set(ModelState::Ready);
            true
        }
        Err(error) => {
            failed(watch, error);
            false
        }
    }
}

/// A load that failed while watching goes on. One stopped by the end of
/// watching is no failure.
fn failed(watch: &Watch, error: InferenceError) {
    if watch.live() {
        watch.set(ModelState::Failed {
            code: error.code,
            message: error.message,
        });
    }
}

fn millis(since: Instant) -> u64 {
    since.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

fn ended() -> InferenceError {
    InferenceError::new(ErrorCode::Cancelled, "Screen watching has ended.")
}

#[cfg(test)]
mod tests;
