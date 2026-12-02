//! Screen watching with the vision model kept ready. Watching is the screen
//! lease: the model is loaded once the host says the screen is shared, and
//! everything here ends with the lease. No lease means no helper process and no
//! frame.
//!
//! Loading gives way to voice: it does not start during a voice turn, is given
//! up when one starts, and runs again once that ends. The exception is a voice
//! turn that asks about the screen and is waiting for the model: loading then
//! runs inside it.
//!
//! One thread owns the model for the length of a watch, so the helper is
//! started, kept, asked and stopped from the same place. Another follows the
//! lease, so the frame is dropped even while the model's thread is busy.
//!
//! A typed question is its own operation and gives way to voice
//! ([`Engine::ask_screen`]). A spoken one is part of its voice turn
//! ([`VoiceTurn::ask_screen`]).
//!
//! The screen is only looked at when the user asks about it: nothing here
//! reads, keeps or analyses a frame on its own.

use std::{
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use agent_core::{
    capability::Invocation,
    classification::{Classified, USER_INPUT},
    inference::{Cancellation, ErrorCode, InferenceError, Result},
    live::{LiveSessionId, LiveSessionKind, LiveSource},
    vision::{ScreenQuestion, ScreenReader, ScreenText, VisionFrame, WatchedVision},
};
use serde::Serialize;
use zeroize::Zeroizing;

mod receipt;

pub(crate) use receipt::Ledger;
#[cfg(test)]
use receipt::MAX_RECEIPTS;
pub use receipt::{AskOutcome, AskPhases, CancelReason, FrameState, OcrStatus, ScreenAskReceipt};

use super::{
    LiveControl, LiveSession, UserGesture,
    vision::{Admission, AskTrace, MAX_SCREEN_QUESTION_BYTES, ScreenAnswer},
    voice::VoiceTurn,
};
use crate::Engine;

/// A screen that has not changed for this long is still.
pub const SETTLE_QUIET: Duration = Duration::from_millis(400);
/// The longest a question waits for a still screen.
pub const SETTLE_TIMEOUT: Duration = Duration::from_millis(1500);
/// The longest a question waits for the model to be loaded.
pub const READY_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Clone, Copy)]
struct Pace {
    /// How often a ready model is asked to stay loaded.
    keep_every: Duration,
    /// How often the lease is looked at.
    poll: Duration,
    quiet: Duration,
    settle: Duration,
    ready: Duration,
}

const PACE: Pace = Pace {
    // Well inside the helper's two idle minutes.
    keep_every: Duration::from_secs(30),
    poll: Duration::from_millis(10),
    quiet: SETTLE_QUIET,
    settle: SETTLE_TIMEOUT,
    ready: READY_TIMEOUT,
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
    /// When the latest picture first differed from the one before it.
    changed: Option<Instant>,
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
        if !held
            .latest
            .as_ref()
            .is_some_and(|latest| latest.same_picture(&frame))
        {
            held.changed = Some(Instant::now());
        }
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

    /// A copy of the latest frame once the screen has held still for `quiet`,
    /// or of whatever is latest after `timeout`, with whether it held still.
    fn settled(
        &self,
        quiet: Duration,
        timeout: Duration,
        poll: Duration,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<(VisionFrame, bool)> {
        let deadline = Instant::now() + timeout;
        loop {
            check()?;
            let held = self.held();
            if held.closed {
                return Err(ended());
            }
            let still = held.changed.is_some_and(|at| at.elapsed() >= quiet);
            let late = Instant::now() >= deadline;
            match &held.latest {
                Some(latest) if still || late => return Ok((latest.duplicate(), still)),
                None if late => {
                    return Err(InferenceError::new(
                        ErrorCode::TimedOut,
                        "No picture of your screen has arrived yet. Try again.",
                    ));
                }
                _ => {}
            }
            // Woken early by a new frame or by the end of watching.
            drop(
                self.0
                    .changed
                    .wait_timeout(held, poll)
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
        }
    }
}

/// Where the vision model of a watch stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelState {
    /// The screen is not shared yet, so nothing has been opened or started.
    AwaitingScreen,
    /// A voice turn is going on, and the model is loaded once it ends.
    WaitingForVoice,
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

/// How long the first load of a watch took, without the time it gave way to
/// voice.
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
/// cancellation it is given is cancelled, which the end of watching and the
/// start of a voice turn do. After the latter it is called again; once it has
/// returned the parts it is not.
pub type VisionLoader = Box<dyn FnMut(&Cancellation) -> Result<VisionParts> + Send>;

/// Where the model of a watch stands.
struct Standing {
    model: ModelState,
    preload: Option<Preload>,
    /// The model's name, once it has been prepared.
    name: Option<String>,
}

struct Watch {
    control: LiveControl,
    lease: LiveSessionId,
    frames: ScreenFrames,
    /// Cancelled when watching ends.
    ending: Cancellation,
    /// What stops the step of loading being run.
    loading: Mutex<Cancellation>,
    state: Mutex<Standing>,
    stopped: Condvar,
    /// A question is being taken up or answered.
    asking: AtomicBool,
    /// A voice turn is waiting for the model.
    wanted: AtomicBool,
    pace: Pace,
}

impl Watch {
    fn state(&self) -> MutexGuard<'_, Standing> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set(&self, model: ModelState) {
        self.state().model = model;
        self.stopped.notify_all();
    }

    fn loading(&self) -> MutexGuard<'_, Cancellation> {
        self.loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Stop everything the end of watching stops.
    fn wind_up(&self) {
        // Ending first: a step registered after this sees that it is over.
        self.ending.cancel();
        self.loading().cancel();
        self.frames.close();
    }

    fn live(&self) -> bool {
        !self.ending.is_cancelled() && self.control.is_active()
    }

    fn check(&self) -> Result<()> {
        if self.live() { Ok(()) } else { Err(ended()) }
    }

    /// The frame a question is asked about, once the screen holds still or the
    /// wait for that runs out, and whether it held still.
    fn look(
        &self,
        check: &dyn Fn() -> Result<()>,
        receipt: &mut ScreenAskReceipt,
    ) -> Result<(VisionFrame, bool)> {
        let pace = self.pace;
        let settling = Instant::now();
        let settled = self
            .frames
            .settled(pace.quiet, pace.settle, pace.poll, check);
        receipt.timings.settle_ms = Some(millis(settling));
        let (frame, still) = settled?;
        receipt.frame = Some(if still {
            FrameState::Settled
        } else {
            FrameState::Changing
        });
        Ok((frame, still))
    }

    /// Wait for the screen to be shared. False if watching ended first.
    fn shared_screen(&self) -> bool {
        while self.live() {
            if self.state().model != ModelState::AwaitingScreen {
                return true;
            }
            thread::sleep(self.pace.poll);
        }
        false
    }
}

const CLOUD_VOICE_STARTED: &str =
    "Stopped because a cloud voice session started. Ask again after it ends.";

/// How a question reached the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AskOrigin {
    Typed,
    /// Any part of it was spoken.
    Dictated,
    /// It is the transcript of a voice turn. Only that turn can ask with it,
    /// through [`VoiceTurn::ask_screen`].
    Voice,
}

/// One question about the watched screen.
pub struct ScreenAsk {
    pub question: Zeroizing<String>,
    pub origin: AskOrigin,
    /// Cancelling it stops this question and leaves watching on.
    pub cancellation: Cancellation,
}

/// Why a question was not taken up. Nothing of it is queued or kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AskRefusal {
    NotTyped,
    InvalidQuestion,
    NotWatching,
    VoiceActive,
    /// Something else holds the engine.
    Busy,
    AskInProgress,
    ModelUnavailable,
}

/// What became of one question: its receipt, whatever happened, and the
/// answer or why there is none.
pub struct ScreenReply {
    pub receipt: ScreenAskReceipt,
    pub answer: Result<ScreenAnswer>,
}

/// A question on its way to the model's thread.
struct Job {
    question: Classified<Zeroizing<String>>,
    frame: VisionFrame,
    changing: bool,
    cancellation: Cancellation,
    admission: Admission,
    reply: Sender<Answering>,
}

enum Answering {
    Started,
    Text(ScreenText),
    Done(Box<(Result<ScreenAnswer>, AskTrace)>),
}

/// A voice turn is waiting for the model, so it may be loaded during that turn.
/// Dropping it, or the model's thread taking up the turn's question, ends that.
struct Wanted<'a>(&'a AtomicBool);

impl Drop for Wanted<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The one question being taken up. Dropping it admits the next.
struct Asking<'a>(&'a AtomicBool);

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The model of one screen watch. Dropping it ends watching.
pub struct ScreenWatch {
    shared: Arc<Watch>,
    jobs: Sender<Job>,
}

impl ScreenWatch {
    /// Where the host puts the screen's frames.
    pub fn frames(&self) -> ScreenFrames {
        self.shared.frames.clone()
    }

    pub fn lease(&self) -> LiveSessionId {
        self.shared.lease
    }

    /// The share the user allowed is granted and running: start loading the
    /// model. Nothing is opened or started before this.
    pub fn screen_shared(&self) {
        let mut state = self.shared.state();
        if state.model == ModelState::AwaitingScreen {
            state.model = ModelState::Loading;
        }
    }

    pub fn status(&self) -> WatchStatus {
        let (model, preload) = {
            let state = self.shared.state();
            (state.model.clone(), state.preload)
        };
        WatchStatus {
            lease: self.shared.lease,
            model,
            preload,
            frames: self.shared.frames.delivered(),
        }
    }

    /// End watching: cancel the lease, drop the frame and have the model
    /// released. Does not wait for that release.
    pub fn stop(&self) {
        self.shared.control.cancel();
        self.shared.ending.cancel();
        self.shared.frames.close();
    }

    /// Wait until the model has been released. False if it still is not.
    pub fn wait_stopped(&self, timeout: Duration) -> bool {
        let state = self.shared.state();
        let (state, _) = self
            .shared
            .stopped
            .wait_timeout_while(state, timeout, |state| state.model != ModelState::Ended)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.model == ModelState::Ended
    }
}

impl Drop for ScreenWatch {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Engine {
    /// Prepare the vision model of a screen watch the user has allowed. Once
    /// [`ScreenWatch::screen_shared`] is called it loads in the background;
    /// [`ScreenWatch::status`] says where it stands.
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
            loading: Mutex::default(),
            state: Mutex::new(Standing {
                model: ModelState::AwaitingScreen,
                preload: None,
                name: None,
            }),
            stopped: Condvar::new(),
            asking: AtomicBool::new(false),
            wanted: AtomicBool::new(false),
            pace,
        });
        let follower = Arc::clone(&watch);
        spawn("agent-screen-lease", move || follow(&follower))?;
        let (jobs, queued) = mpsc::channel();
        let (engine, held) = (Arc::clone(self), Arc::clone(&watch));
        let keeping = move || keep(&engine, &held, loader, &queued);
        if let Err(error) = spawn("agent-screen-watch", keeping) {
            watch.ending.cancel();
            return Err(error);
        }
        Ok(ScreenWatch {
            shared: watch,
            jobs,
        })
    }

    /// Whether a voice turn is being transcribed, answered or spoken, or a
    /// cloud voice session is open.
    pub fn voice_turn_active(&self) -> bool {
        self.live_slots.voice_held()
    }

    /// Answer a question the user typed about the screen they are letting the
    /// app watch. It waits for the model to be loaded and for the screen to
    /// hold still, then asks about the latest frame as
    /// [`Engine::answer_screen_question`] does. A question that cannot be
    /// taken up is refused with its reason; nothing is queued for later. Every
    /// call leaves one receipt.
    pub fn ask_screen(
        &self,
        watch: Option<&ScreenWatch>,
        gesture: UserGesture,
        ask: ScreenAsk,
        on_text: &mut dyn FnMut(ScreenText) -> Result<()>,
    ) -> ScreenReply {
        self.receipted(watch, ask.origin, gesture, |receipt| {
            self.take_up(watch, ask, receipt, on_text)
        })
    }

    /// Take up one question and leave its receipt, whatever becomes of it.
    fn receipted(
        &self,
        watch: Option<&ScreenWatch>,
        origin: AskOrigin,
        gesture: UserGesture,
        take_up: impl FnOnce(&mut ScreenAskReceipt) -> std::result::Result<ScreenAnswer, Unanswered>,
    ) -> ScreenReply {
        // The gesture is spent on this one question.
        let UserGesture(_) = gesture;
        let began = Instant::now();
        let mut receipt = ScreenAskReceipt::begun(watch.map(ScreenWatch::lease), origin);
        let answer = match take_up(&mut receipt) {
            Ok(answer) => Ok(answer),
            Err(Unanswered::Refused(why, error)) => {
                receipt.refusal = Some(why);
                Err(error)
            }
            Err(Unanswered::Failed(error)) => Err(error),
        };
        receipt.ended(&answer);
        receipt.timings.total_ms = millis(began);
        ScreenReply {
            receipt: self.screen_receipts.record(receipt),
            answer,
        }
    }

    /// The receipts of the latest questions about the screen, oldest first.
    pub fn screen_ask_receipts(&self) -> Vec<ScreenAskReceipt> {
        self.screen_receipts.all()
    }

    fn take_up(
        &self,
        watch: Option<&ScreenWatch>,
        ask: ScreenAsk,
        receipt: &mut ScreenAskReceipt,
        on_text: &mut dyn FnMut(ScreenText) -> Result<()>,
    ) -> std::result::Result<ScreenAnswer, Unanswered> {
        use AskRefusal as Why;
        let ScreenAsk {
            question,
            origin,
            cancellation,
        } = ask;
        if origin != AskOrigin::Typed {
            return Err(refused(
                Why::NotTyped,
                "Questions about your screen can only be typed.",
            ));
        }
        let length = question.trim().len();
        if let Some(watch) = watch {
            receipt.model = watch.shared.state().name.clone();
        }
        if length == 0 || length > MAX_SCREEN_QUESTION_BYTES {
            return Err(refused(
                Why::InvalidQuestion,
                if length == 0 {
                    "Type a question about your screen."
                } else {
                    "Ask a shorter question about the screen."
                },
            ));
        }
        let Some(watch) = watch.filter(|watch| watch.shared.live()) else {
            return Err(refused(
                Why::NotWatching,
                "Your screen isn't being watched. Start watching, then ask.",
            ));
        };
        let shared = &*watch.shared;
        self.free_to_look()?;
        if shared.asking.swap(true, Ordering::AcqRel) {
            return Err(refused(
                Why::AskInProgress,
                "A question about your screen is already being answered.",
            ));
        }
        let _asking = Asking(&shared.asking);
        if self.operations.load(Ordering::Acquire) {
            return Err(refused(
                Why::Busy,
                "Wait for the current operation to finish, then ask again.",
            ));
        }
        let check = || {
            if cancellation.is_cancelled() {
                return Err(stopped());
            }
            shared.check()
        };
        let waiting = Instant::now();
        let ready = shared.ready(&check, &|| self.free_to_look());
        receipt.timings.ready_wait_ms = Some(millis(waiting));
        receipt.model = shared.state().name.clone();
        ready?;
        // One may have begun while the model was loading.
        self.free_to_look()?;
        let (frame, still) = shared.look(&check, receipt)?;
        // From here on the question gives way to a voice turn that starts.
        let Some(offer) = self.live_slots.yield_to_voice(cancellation.clone()) else {
            self.free_to_look()?;
            return Err(voice_active());
        };
        let (reply, replies) = mpsc::channel();
        let job = Job {
            question: Classified::from_source(question, USER_INPUT),
            frame,
            changing: !still,
            cancellation: cancellation.clone(),
            admission: Admission::Own(Some(Arc::clone(&offer))),
            reply,
        };
        let answered = watch.put(job, &replies, &check, receipt, on_text);
        match answered {
            Err(_) if offer.to_voice() => {
                receipt.cancel_reason = Some(CancelReason::VoiceStarted);
                let message = if self.live_slots.cloud_voice_held() {
                    CLOUD_VOICE_STARTED
                } else {
                    "Stopped because a voice turn started. Ask again when it ends."
                };
                Err(InferenceError::new(ErrorCode::Cancelled, message).into())
            }
            answered => answered,
        }
    }

    /// [`Engine::take_up`] for the transcript of the voice turn in hand. The
    /// turn already holds the engine and the voice slot, so neither is a
    /// reason to refuse or to stop.
    fn take_up_spoken(
        &self,
        turn: &VoiceTurn<'_>,
        watch: Option<&ScreenWatch>,
        heard: Result<Classified<Zeroizing<String>>>,
        cancellation: Cancellation,
        receipt: &mut ScreenAskReceipt,
        on_text: &mut dyn FnMut(ScreenText) -> Result<()>,
    ) -> std::result::Result<ScreenAnswer, Unanswered> {
        use AskRefusal as Why;
        const NOT_UNDERSTOOD: &str =
            "Your question wasn't understood, so your screen wasn't looked at.";
        if let Some(watch) = watch {
            receipt.model = watch.shared.state().name.clone();
        }
        let question = heard.map_err(|error| match error.code {
            // Silence, or speech with no words in it.
            ErrorCode::InvalidConfig => refused(Why::InvalidQuestion, NOT_UNDERSTOOD),
            _ => Unanswered::Failed(error),
        })?;
        let asked = question.value().trim();
        if !asked.chars().any(char::is_alphanumeric) {
            return Err(refused(Why::InvalidQuestion, NOT_UNDERSTOOD));
        }
        if asked.len() > MAX_SCREEN_QUESTION_BYTES {
            return Err(refused(
                Why::InvalidQuestion,
                "Ask a shorter question about the screen.",
            ));
        }
        let Some(watch) = watch.filter(|watch| watch.shared.live()) else {
            return Err(refused(
                Why::NotWatching,
                "Your screen isn't being watched. Start watching, then ask.",
            ));
        };
        let shared = &*watch.shared;
        self.no_cloud_voice()?;
        let check = || {
            if cancellation.is_cancelled() {
                return Err(stopped());
            }
            turn.check_lease()?;
            if self.live_slots.cloud_voice_held() {
                return Err(InferenceError::new(
                    ErrorCode::Cancelled,
                    CLOUD_VOICE_STARTED,
                ));
            }
            shared.check()
        };
        let waiting = Instant::now();
        // A typed question this turn stopped may still be returning.
        while shared.asking.swap(true, Ordering::AcqRel) {
            check()?;
            if waiting.elapsed() >= shared.pace.ready {
                return Err(refused(
                    Why::AskInProgress,
                    "An earlier question about your screen hasn't stopped yet.",
                ));
            }
            thread::sleep(shared.pace.poll);
        }
        let _asking = Asking(&shared.asking);
        shared.wanted.store(true, Ordering::Release);
        let _wanted = Wanted(&shared.wanted);
        let ready = shared.ready(&check, &|| self.no_cloud_voice());
        receipt.timings.ready_wait_ms = Some(millis(waiting));
        receipt.model = shared.state().name.clone();
        ready?;
        let (frame, still) = shared.look(&check, receipt)?;
        // Stops the job alone, so that stopping it for another reason does not
        // read as the user interrupting the turn.
        let job_cancellation = Cancellation::default();
        let (reply, replies) = mpsc::channel();
        let job = Job {
            question,
            frame,
            changing: !still,
            cancellation: job_cancellation,
            admission: Admission::VoiceTurn,
            reply,
        };
        watch.put(job, &replies, &check, receipt, on_text)
    }

    fn no_cloud_voice(&self) -> std::result::Result<(), Unanswered> {
        if self.live_slots.cloud_voice_held() {
            return Err(refused(
                AskRefusal::VoiceActive,
                "A cloud voice session is on. Ask about your screen after it ends.",
            ));
        }
        Ok(())
    }

    fn free_to_look(&self) -> std::result::Result<(), Unanswered> {
        self.no_cloud_voice()?;
        if self.voice_turn_active() {
            return Err(voice_active());
        }
        Ok(())
    }
}

impl VoiceTurn<'_> {
    /// Answer this turn's spoken question from the watched screen, as
    /// [`Engine::ask_screen`] does a typed one, but inside the turn: the one
    /// operation the turn holds covers it, and nothing else can run until the
    /// turn is dropped. `heard` is the transcript, untrusted data, or why
    /// there is none; `cancellation` interrupts this turn. The microphone
    /// lease and the screen watch must both stay allowed. `gesture` is the
    /// user having asked for the screen to be included. Every call leaves one
    /// receipt, and nothing is stored.
    pub fn ask_screen(
        &self,
        watch: Option<&ScreenWatch>,
        gesture: UserGesture,
        heard: Result<Classified<Zeroizing<String>>>,
        cancellation: Cancellation,
        on_text: &mut dyn FnMut(ScreenText) -> Result<()>,
    ) -> ScreenReply {
        let engine = self.engine;
        engine.receipted(watch, AskOrigin::Voice, gesture, |receipt| {
            engine.take_up_spoken(self, watch, heard, cancellation, receipt, on_text)
        })
    }
}

fn voice_active() -> Unanswered {
    refused(
        AskRefusal::VoiceActive,
        "A voice reply is in progress. Ask about your screen after it ends.",
    )
}

impl ScreenWatch {
    /// Give a question to the model's thread and pass on what comes back.
    /// `check` says why the question should stop. A typed one is stopped by
    /// its own cancellation, which the model's thread sees; a voice turn's is
    /// stopped from here.
    fn put(
        &self,
        job: Job,
        replies: &Receiver<Answering>,
        check: &dyn Fn() -> Result<()>,
        receipt: &mut ScreenAskReceipt,
        on_text: &mut dyn FnMut(ScreenText) -> Result<()>,
    ) -> std::result::Result<ScreenAnswer, Unanswered> {
        let pace = self.shared.pace;
        let cancellation = job.cancellation.clone();
        let in_turn = matches!(job.admission, Admission::VoiceTurn);
        self.jobs.send(job).map_err(|_| ended())?;
        let mut started = false;
        // The host could not take a piece of the answer.
        let mut undelivered = None;
        loop {
            if in_turn && let Err(error) = check() {
                cancellation.cancel();
                // Once started, it is waited for: the turn must not end, nor
                // anything else run, while the model is still at work.
                if !started {
                    return Err(error.into());
                }
            }
            match replies.recv_timeout(pace.poll) {
                Ok(Answering::Started) => started = true,
                Ok(Answering::Text(piece)) => {
                    if undelivered.is_none()
                        && let Err(error) = on_text(piece)
                    {
                        undelivered = Some(error);
                        cancellation.cancel();
                    }
                }
                Ok(Answering::Done(done)) => {
                    let (answer, trace) = *done;
                    receipt.traced(&trace);
                    return match (undelivered, answer) {
                        (Some(error), _) => Err(error.into()),
                        (None, Ok(answer)) => Ok(answer),
                        // Why the turn stopped it, rather than how the model
                        // reported being stopped.
                        (None, Err(error)) if in_turn => Err(check().err().unwrap_or(error).into()),
                        (None, Err(error)) => Err(error.into()),
                    };
                }
                // A question the model's thread has not reached can be left
                // at once; it checks for itself when it gets there.
                Err(RecvTimeoutError::Timeout) if !started => check()?,
                Err(RecvTimeoutError::Timeout) => {}
                // Its thread died with the question.
                Err(RecvTimeoutError::Disconnected) if started => {
                    return Err(InferenceError::new(
                        ErrorCode::WorkerStopped,
                        "The screen model stopped unexpectedly.",
                    )
                    .into());
                }
                Err(RecvTimeoutError::Disconnected) => return Err(ended().into()),
            }
        }
    }
}

/// A question that gets no answer.
enum Unanswered {
    Refused(AskRefusal, InferenceError),
    Failed(InferenceError),
}

impl From<InferenceError> for Unanswered {
    fn from(error: InferenceError) -> Self {
        Self::Failed(error)
    }
}

fn refused(why: AskRefusal, message: &str) -> Unanswered {
    let code = match why {
        AskRefusal::NotTyped | AskRefusal::NotWatching => ErrorCode::PolicyDenied,
        AskRefusal::InvalidQuestion => ErrorCode::InvalidConfig,
        AskRefusal::VoiceActive | AskRefusal::Busy | AskRefusal::AskInProgress => ErrorCode::Busy,
        AskRefusal::ModelUnavailable => ErrorCode::LoadFailed,
    };
    Unanswered::Refused(why, InferenceError::new(code, message))
}

impl Watch {
    /// Wait until the model is loaded. A voice turn ends the wait, since the
    /// model is not loaded while one goes on.
    fn ready(
        &self,
        check: &dyn Fn() -> Result<()>,
        free: &dyn Fn() -> std::result::Result<(), Unanswered>,
    ) -> std::result::Result<(), Unanswered> {
        let began = Instant::now();
        loop {
            check()?;
            // Bound first, so the lock is not held while sleeping.
            let model = self.state().model.clone();
            match model {
                ModelState::Ready => return Ok(()),
                ModelState::Failed { code, message } => {
                    return Err(Unanswered::Refused(
                        AskRefusal::ModelUnavailable,
                        InferenceError::new(code, message),
                    ));
                }
                ModelState::Ended => return Err(ended().into()),
                ModelState::AwaitingScreen | ModelState::WaitingForVoice | ModelState::Loading => {
                    free()?
                }
            }
            if began.elapsed() >= self.pace.ready {
                return Err(InferenceError::new(
                    ErrorCode::TimedOut,
                    "The screen model took too long to load.",
                )
                .into());
            }
            thread::sleep(self.pace.poll);
        }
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
fn follow(watch: &Watch) {
    while watch.live() {
        thread::sleep(watch.pace.poll);
    }
    watch.wind_up();
}

/// Own the model from its loading until watching ends.
fn keep(engine: &Engine, watch: &Watch, loader: VisionLoader, jobs: &Receiver<Job>) {
    // Declared first, so the model is released before the end is announced,
    // however this thread ends.
    let _over = Over(watch);
    if !watch.shared_screen() {
        return;
    }
    {
        let mut parts = prepare(engine, watch, loader);
        let mut kept = Instant::now();
        while watch.live() {
            // Whether the model should be asked to stay loaded now.
            let due = match jobs.recv_timeout(watch.pace.poll) {
                Ok(job) => {
                    answer(engine, watch, parts.as_mut(), job);
                    // A stopped question may have taken the model with it.
                    true
                }
                Err(RecvTimeoutError::Timeout) => kept.elapsed() >= watch.pace.keep_every,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let Some((runtime, _)) = parts.as_mut().filter(|_| due && watch.live()) else {
                continue;
            };
            kept = Instant::now();
            if !runtime.keep_loaded() && !load(engine, watch, runtime.as_mut()) {
                parts = None;
            }
        }
    }
}

/// Dropping it ends watching: without its model's thread nothing can be
/// asked, so nothing may go on looking as if it could.
struct Over<'a>(&'a Watch);

impl Drop for Over<'_> {
    fn drop(&mut self) {
        self.0.control.cancel();
        self.0.wind_up();
        self.0.set(ModelState::Ended);
    }
}

/// Answer one question on the model's thread. Its frame and text are dropped
/// when this returns.
fn answer(engine: &Engine, watch: &Watch, parts: Option<&mut VisionParts>, job: Job) {
    let Job {
        question,
        frame,
        changing,
        cancellation,
        admission,
        reply,
    } = job;
    // From here the turn waits for this answer, not for a load.
    if matches!(admission, Admission::VoiceTurn) {
        watch.wanted.store(false, Ordering::Release);
    }
    // A question whose caller has left is not put to the model.
    if reply.send(Answering::Started).is_err() {
        return;
    }
    let mut trace = AskTrace::default();
    let result = match parts {
        Some((runtime, reader)) => {
            let input = ScreenQuestion { frame, question };
            engine.screen_question(
                &watch.control,
                Invocation::new(input, cancellation),
                changing,
                admission,
                &mut trace,
                reader.as_mut(),
                runtime.as_mut(),
                &mut |piece| reply.send(Answering::Text(piece)).map_err(|_| stopped()),
            )
        }
        None => Err(InferenceError::new(
            ErrorCode::LoadFailed,
            "The screen model is not loaded.",
        )),
    };
    let _ = reply.send(Answering::Done(Box::new((result, trace))));
}

/// Run one step of loading outside voice turns: it waits for one going on
/// that has no use for the model, is stopped by one that starts, and is then
/// run again. The step's time is that
/// of the run that finished. `None` once watching has ended.
fn between_voice_turns<T>(
    engine: &Engine,
    watch: &Watch,
    mut step: impl FnMut(&Cancellation) -> Result<T>,
) -> Option<Result<(T, u64)>> {
    while watch.live() {
        let attempt = Cancellation::default();
        // A voice turn holds loading back, unless it is itself waiting for
        // the model.
        let offer = engine
            .live_slots
            .yield_to_voice(attempt.clone())
            .or_else(|| {
                watch
                    .wanted
                    .load(Ordering::Acquire)
                    .then(|| engine.live_slots.yield_during_turn(attempt.clone()))
                    .flatten()
            });
        let Some(turn) = offer else {
            watch.set(ModelState::WaitingForVoice);
            thread::sleep(watch.pace.poll);
            continue;
        };
        *watch.loading() = attempt.clone();
        if !watch.live() {
            break;
        }
        watch.set(ModelState::Loading);
        let began = Instant::now();
        match step(&attempt) {
            Err(_) if turn.to_voice() => {}
            result => return Some(result.map(|done| (done, millis(began)))),
        }
    }
    None
}

/// Load the model into the helper, between voice turns.
fn load_into(
    engine: &Engine,
    watch: &Watch,
    runtime: &mut dyn WatchedVision,
) -> Option<Result<((), u64)>> {
    between_voice_turns(engine, watch, |attempt| {
        runtime.load(&mut || {
            watch.check()?;
            if attempt.is_cancelled() {
                return Err(InferenceError::new(
                    ErrorCode::Cancelled,
                    "Loading gave way to a voice turn.",
                ));
            }
            Ok(())
        })
    })
}

/// The first load of a watch. `None` when it failed or watching ended.
fn prepare(engine: &Engine, watch: &Watch, mut loader: VisionLoader) -> Option<VisionParts> {
    let opened = between_voice_turns(engine, watch, &mut loader)?;
    let loaded = opened.and_then(|(mut parts, open_ms)| {
        watch.state().name = Some(parts.0.model_id().to_owned());
        watch.check()?;
        let Some(loaded) = load_into(engine, watch, parts.0.as_mut()) else {
            return Err(ended());
        };
        let ((), load_ms) = loaded?;
        watch.check()?;
        let preload = Preload {
            open_ms,
            load_ms,
            total_ms: open_ms.saturating_add(load_ms),
        };
        Ok((parts, preload))
    });
    match loaded {
        Ok((parts, preload)) => {
            watch.state().preload = Some(preload);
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
fn load(engine: &Engine, watch: &Watch, runtime: &mut dyn WatchedVision) -> bool {
    match load_into(engine, watch, runtime) {
        Some(Ok(_)) => {
            watch.set(ModelState::Ready);
            true
        }
        Some(Err(error)) => {
            failed(watch, error);
            false
        }
        None => false,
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

fn stopped() -> InferenceError {
    InferenceError::new(ErrorCode::Cancelled, "The question was stopped.")
}

#[cfg(test)]
mod tests;
