//! The main-window owner of a gesture-scoped microphone and local voice turns.

#[cfg(all(test, target_arch = "x86_64"))]
mod measure;
mod turn;

use std::{
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use agent_core::{
    audio::LiveAudioKind,
    chat::ConversationId,
    inference::{Cancellation, ErrorCode, InferenceError, Result},
    live::{LiveSessionId, TerminalReason},
};
use engine::{
    Engine,
    live::{
        LiveOpenError, LiveSession, UserGesture,
        voice::{TurnDetector, Utterance, VoiceActivity, VoiceMode, VoicePhase},
    },
};
use gtk::{gdk, prelude::*};
use serde::{Deserialize, Serialize};
use tauri::{Manager, State, WebviewWindow};
use zeroize::Zeroize;

use crate::{
    captions::linux::{
        ARM_TIMEOUT, IndicatorHeartbeat, capture_error, indicator_window_uncovered,
        indicator_window_visible, uses_native_x11,
    },
    capture::pipewire::audio::{self, AudioFailure, Device},
    commands::Desktop,
    kokoro_process,
    live::{LiveDesk, SharedScreen, SuspendGuard, confirm},
    speech_output::{AudioCaptureGuard, SpeechDesk},
    speech_process,
};

const UNREAD_NOTICE: &str = "Part of this reply could not be read aloud.";
pub(crate) const INDICATOR_LOST: &str =
    "The microphone indicator is no longer visible. Press Start to begin again.";
const LEASE: Duration = Duration::from_secs(600);
const POLL: Duration = Duration::from_millis(5);
/// Screen questions kept on the panel, the oldest dropped first.
const MAX_SCREEN_TURNS: usize = 16;

#[derive(Default)]
pub(crate) struct VoiceDesk {
    current: Mutex<Option<Arc<Run>>>,
    prompt: tokio::sync::Mutex<()>,
    x11: AtomicBool,
    unobscured: AtomicBool,
}

struct Run {
    lease: LiveSession,
    mode: VoiceMode,
    started: Instant,
    indicator: IndicatorHeartbeat,
    copy_samples: Arc<AtomicBool>,
    state: Mutex<Session>,
}

struct QueuedTurn {
    audio: Utterance,
    #[cfg(test)]
    endpoint_ms: u64,
}

#[cfg(test)]
#[derive(Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Metrics {
    endpoint_ms: u64,
    transcript_ms: Option<u64>,
    first_token_ms: Option<u64>,
    playback_ms: Option<u64>,
    /// Speech steps of the latest turn, for latency splits.
    speak_ms: Option<u64>,
    kokoro_ready_ms: Option<u64>,
    first_segment_ms: Option<u64>,
    interrupt_ms: Option<u64>,
    /// When the screen model's answer was complete.
    screen_answer_ms: Option<u64>,
    /// Whether decoding was still running when the interruption arrived.
    decode_active_at_interrupt: Option<bool>,
    #[serde(skip)]
    decode_done: bool,
}

#[cfg(test)]
fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// Which check revoked a voice session. The receipt and one log line keep it
/// for diagnosis; it carries no content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RevocationSource {
    IndicatorUnavailable,
    WindowUnfocused,
    WindowHidden,
    WindowClosed,
    SourceLost,
    /// The lease was revoked without one of the desktop checks above.
    Other,
}

impl RevocationSource {
    fn log(self) {
        eprintln!("Voice session revoked: {}", serde_json::json!(self));
    }
}

/// One question spoken with the screen included. It is held here for the panel
/// alone: never saved, and cleared when the session ends.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScreenTurn {
    key: u32,
    question: String,
    text: String,
    state: ScreenTurnState,
    cut: bool,
    image_only: bool,
    changing: bool,
    note: Option<String>,
}

impl Drop for ScreenTurn {
    fn drop(&mut self) {
        self.question.zeroize();
        self.text.zeroize();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ScreenTurnState {
    Asking,
    Answered,
    Failed,
}

/// The panel's screen questions and whether turns include the screen.
#[derive(Default)]
struct ScreenPanel {
    /// The switch. Off when a session starts and again when it ends.
    include: bool,
    /// What the switch said when the latest turn began.
    in_turn: bool,
    turns: Vec<ScreenTurn>,
    asked: u32,
    /// Why the latest turn asked nothing.
    notice: Option<String>,
}

impl ScreenPanel {
    fn find(&mut self, key: u32) -> Option<&mut ScreenTurn> {
        self.turns.iter_mut().find(|turn| turn.key == key)
    }
}

struct Session {
    screen: ScreenPanel,
    activity: VoiceActivity,
    pending: bool,
    turn: Option<Cancellation>,
    microphone_open: bool,
    conversation_id: Option<ConversationId>,
    transcript: String,
    answer: String,
    turns: u32,
    interruptions: u32,
    skipped_segments: u32,
    /// Whether the reply on screen has a part that wasn't read aloud.
    partly_unread: bool,
    /// Counts the finished turns that Chat may have saved.
    settled: u32,
    notice: Option<String>,
    revocation: Option<RevocationSource>,
    closing: bool,
    closed: Option<agent_core::live::LiveReceipt>,
    #[cfg(test)]
    metrics: Metrics,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum StartReason {
    UserGesture,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    mode: VoiceMode,
    start_reason: StartReason,
    stop_reason: TerminalReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    revocation: Option<RevocationSource>,
    turns: u32,
    interruptions: u32,
    skipped_segments: u32,
    elapsed_ms: u64,
    on_device: bool,
    transmitted_groups: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    phase: VoicePhase,
    microphone_open: bool,
    listening: bool,
    conversation_id: Option<ConversationId>,
    transcript: String,
    answer: String,
    settled: u32,
    notice: Option<String>,
    reading_notice: Option<&'static str>,
    include_screen: bool,
    /// The turn in hand includes the screen.
    turn_includes_screen: bool,
    screen_turns: Vec<ScreenTurn>,
    screen_notice: Option<String>,
    receipt: Option<Receipt>,
    #[cfg(test)]
    metrics: Metrics,
}

impl Run {
    fn new(lease: LiveSession, mode: VoiceMode, conversation_id: Option<ConversationId>) -> Self {
        let started = Instant::now();
        let mut activity = VoiceActivity::new(mode, started);
        activity.phase = VoicePhase::Starting;
        Self {
            lease,
            mode,
            started,
            indicator: IndicatorHeartbeat::default(),
            copy_samples: Arc::new(AtomicBool::new(false)),
            state: Mutex::new(Session {
                screen: ScreenPanel::default(),
                activity,
                pending: false,
                turn: None,
                microphone_open: false,
                conversation_id,
                transcript: String::new(),
                answer: String::new(),
                turns: 0,
                interruptions: 0,
                skipped_segments: 0,
                partly_unread: false,
                settled: 0,
                notice: None,
                revocation: None,
                closing: false,
                closed: None,
                #[cfg(test)]
                metrics: Metrics::default(),
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, Session> {
        self.state.lock().expect("voice session state")
    }

    fn allow_samples(&self, state: &Session) {
        let copy =
            state.microphone_open && !state.closing && !state.pending && state.activity.listens();
        self.copy_samples.store(copy, Ordering::Release);
    }

    fn end(&self, reason: TerminalReason, message: Option<String>) {
        self.stop(reason, None, message);
    }

    /// Request a terminal reason. Only the request that ends the lease sets the
    /// notice and the revocation source.
    fn stop(
        &self,
        reason: TerminalReason,
        source: Option<RevocationSource>,
        message: Option<String>,
    ) {
        let mut state = self.state();
        let control = self.lease.control();
        let won = match reason {
            TerminalReason::UserStopped => self.lease.close(),
            TerminalReason::IdleTimeout => control.idle_timeout(),
            TerminalReason::SourceEnded => control.source_ended(),
            TerminalReason::Revoked => control.revoke(),
            TerminalReason::ProviderError => control.fail(),
            TerminalReason::ResourceBusy => control.resource_busy(),
            _ => control.cancel(),
        };
        if won {
            state.notice = message;
            if let Some(source) = source {
                state.revocation = Some(source);
                source.log();
            }
        }
        state.closing = true;
        self.copy_samples.store(false, Ordering::Release);
        if state.activity.phase != VoicePhase::Finishing
            && let Some(turn) = &state.turn
        {
            turn.cancel();
        }
    }

    fn keep_running(&self, armed: bool) -> bool {
        if !self.lease.control().is_active() {
            self.end(TerminalReason::Cancelled, None);
            return false;
        }
        if !self.indicator.marked() && (armed || self.started.elapsed() >= ARM_TIMEOUT) {
            self.lose_indicator(RevocationSource::IndicatorUnavailable);
            return false;
        }
        if self.state().activity.idle(Instant::now()) {
            self.end(TerminalReason::IdleTimeout, None);
            return false;
        }
        true
    }

    fn lose_indicator(&self, source: RevocationSource) {
        self.stop(
            TerminalReason::Revoked,
            Some(source),
            Some(INDICATOR_LOST.into()),
        );
    }

    fn capture(&self, graph: u32, serial: u64, tx: mpsc::SyncSender<QueuedTurn>) {
        while self.keep_running(false) {
            if self.indicator.marked() {
                let mut vad = TurnDetector::default();
                // The first valid buffer confirms startup. Subsequent buffers
                // are only copied when this session's mode admits input.
                self.copy_samples.store(true, Ordering::Release);
                let result = audio::capture_voice(
                    graph,
                    serial,
                    &|| self.keep_running(true),
                    self.copy_samples.clone(),
                    |_, samples| {
                        let mut state = self.state();
                        if state.closing {
                            return;
                        }
                        if !state.microphone_open {
                            state.microphone_open = true;
                            state.activity.phase = VoicePhase::Listening;
                            state.activity.heard_speech(Instant::now());
                        }
                        if !state.pending && state.activity.listens() {
                            vad.push(samples, |event| {
                                if event.started {
                                    state.activity.heard_speech(Instant::now());
                                    self.interrupt(&mut state, true);
                                }
                                if let Some(turn) = event.turn
                                    && !state.pending
                                    && state.activity.listens()
                                {
                                    state.pending = tx
                                        .try_send(QueuedTurn {
                                            #[cfg(test)]
                                            endpoint_ms: epoch_ms().saturating_sub(
                                                turn.trailing_silence.as_millis() as u64,
                                            ),
                                            audio: turn,
                                        })
                                        .is_ok();
                                }
                            });
                        }
                        self.allow_samples(&state);
                    },
                );
                if let Err(failure) = result {
                    let (reason, source) = capture_end(failure);
                    self.stop(reason, source, Some(capture_error(failure).message));
                }
                self.state().microphone_open = false;
                break;
            }
            std::thread::sleep(POLL);
        }
    }

    fn interrupt(&self, state: &mut Session, by_voice: bool) {
        if let Some(turn) = &state.turn
            && !turn.is_cancelled()
            && state.activity.interrupt(by_voice)
        {
            state.interruptions += 1;
            #[cfg(test)]
            {
                state.metrics.interrupt_ms = Some(epoch_ms());
                state.metrics.decode_active_at_interrupt = Some(!state.metrics.decode_done);
            }
            turn.cancel();
            self.allow_samples(state);
        }
    }

    fn start_turn(&self) -> Option<Cancellation> {
        let mut state = self.state();
        if state.closing || !self.lease.control().is_active() {
            return None;
        }
        let cancel = Cancellation::default();
        state.pending = false;
        state.turn = Some(cancel.clone());
        state.activity.phase = VoicePhase::Thinking;
        state.turns += 1;
        state.transcript.clear();
        state.answer.clear();
        state.partly_unread = false;
        state.screen.in_turn = state.screen.include;
        state.screen.notice = None;
        self.allow_samples(&state);
        Some(cancel)
    }

    fn finish_turn(&self, live: bool) {
        let mut state = self.state();
        state.turn = None;
        // A screen turn saves nothing, so there is nothing for Chat to reload.
        if !state.screen.in_turn {
            state.settled += 1;
        }
        if live && !state.closing {
            state.activity.turn_ended();
            state.activity.heard_speech(Instant::now());
            self.allow_samples(&state);
        }
    }

    /// Turn the switch on, unless `block` says why the screen can't be
    /// included now. It applies from the next turn.
    fn include_screen(&self, block: Option<&str>) -> Result<()> {
        if let Some(reason) = block {
            return Err(InferenceError::new(ErrorCode::PolicyDenied, reason));
        }
        let mut state = self.state();
        if !state.closing && self.lease.control().is_active() {
            state.screen.include = true;
        }
        Ok(())
    }

    /// Always possible, whatever became of watching.
    fn exclude_screen(&self) {
        self.state().screen.include = false;
    }

    /// Show a question that is about to be put to the screen. Looking at it
    /// takes long enough that in headphones speech may interrupt it.
    fn screen_asked(&self, question: &str) -> u32 {
        let mut state = self.state();
        state.screen.asked += 1;
        let key = state.screen.asked;
        if state.screen.turns.len() == MAX_SCREEN_TURNS {
            state.screen.turns.remove(0);
        }
        state.screen.turns.push(ScreenTurn {
            key,
            question: question.to_owned(),
            text: String::new(),
            state: ScreenTurnState::Asking,
            cut: false,
            image_only: false,
            changing: false,
            note: None,
        });
        #[cfg(test)]
        {
            state.metrics.transcript_ms = Some(epoch_ms());
        }
        state.activity.look();
        self.allow_samples(&state);
        key
    }

    fn screen_piece(&self, key: u32, piece: &str) {
        let mut state = self.state();
        #[cfg(test)]
        {
            state.metrics.first_token_ms.get_or_insert_with(epoch_ms);
        }
        if let Some(turn) = state.screen.find(key) {
            turn.text.push_str(piece);
        }
    }

    fn screen_answered(&self, key: u32, text: &str, cut: bool, image_only: bool, changing: bool) {
        let mut state = self.state();
        #[cfg(test)]
        {
            state.metrics.screen_answer_ms = Some(epoch_ms());
        }
        if let Some(turn) = state.screen.find(key) {
            turn.text.zeroize();
            turn.text.push_str(text);
            turn.state = ScreenTurnState::Answered;
            turn.cut = cut;
            turn.image_only = image_only;
            turn.changing = changing;
        }
    }

    /// A question without an answer. One that was refused was never taken up:
    /// it leaves the panel and the reason is shown.
    fn screen_unanswered(
        &self,
        key: Option<u32>,
        refused: bool,
        interrupted: bool,
        changing: bool,
        message: String,
    ) {
        let mut state = self.state();
        if refused {
            state.screen.turns.retain(|turn| Some(turn.key) != key);
            state.screen.notice = Some(message);
        } else if let Some(turn) = key.and_then(|key| state.screen.find(key)) {
            turn.state = ScreenTurnState::Failed;
            turn.changing = changing;
            turn.note = Some(if interrupted {
                "Stopped. The answer is incomplete.".into()
            } else {
                message
            });
        }
    }

    /// Count a reply segment that stays visible but was not read aloud.
    fn skip_segment(&self) {
        let mut state = self.state();
        state.skipped_segments += 1;
        state.partly_unread = true;
    }

    /// A failed turn ends the session with its truthful message, unless the
    /// failure is only the echo of an interruption.
    fn fail_turn(&self, error: InferenceError, cancel: &Cancellation) {
        if self.lease.control().is_active()
            && !(error.code == ErrorCode::Cancelled && cancel.is_cancelled())
        {
            let reason = if error.code == ErrorCode::Busy {
                TerminalReason::ResourceBusy
            } else {
                TerminalReason::ProviderError
            };
            self.end(reason, Some(error.message));
        }
    }

    fn snapshot(&self) -> Snapshot {
        let state = self.state();
        Snapshot {
            phase: state.activity.phase,
            microphone_open: state.microphone_open,
            listening: self.copy_samples.load(Ordering::Acquire) && state.microphone_open,
            conversation_id: state.conversation_id,
            transcript: state.transcript.clone(),
            answer: state.answer.clone(),
            settled: state.settled,
            notice: state.notice.clone(),
            reading_notice: state.partly_unread.then_some(UNREAD_NOTICE),
            include_screen: state.screen.include,
            turn_includes_screen: state.turn.is_some() && state.screen.in_turn,
            screen_turns: state.screen.turns.clone(),
            screen_notice: state.screen.notice.clone(),
            #[cfg(test)]
            metrics: state.metrics.clone(),
            receipt: state.closed.map(|receipt| Receipt {
                mode: self.mode,
                start_reason: StartReason::UserGesture,
                stop_reason: receipt.reason,
                revocation: state.revocation,
                turns: state.turns,
                interruptions: state.interruptions,
                skipped_segments: state.skipped_segments,
                elapsed_ms: receipt.elapsed_ms,
                on_device: true,
                transmitted_groups: receipt.usage.transmitted_groups,
            }),
        }
    }

    fn finish_session(&self, receipt: agent_core::live::LiveReceipt) {
        let mut state = self.state();
        state.microphone_open = false;
        state.activity.phase = VoicePhase::Stopped;
        state.closed = Some(receipt);
        if receipt.reason == TerminalReason::Revoked && state.revocation.is_none() {
            state.revocation = Some(RevocationSource::Other);
            RevocationSource::Other.log();
        }
        state.transcript.clear();
        state.answer.clear();
        state.partly_unread = false;
        state.screen = ScreenPanel::default();
        if state.notice.is_none() {
            state.notice = match receipt.reason {
                TerminalReason::UserStopped => None,
                TerminalReason::IdleTimeout => {
                    Some("No speech for two minutes. Press Start to listen again.")
                }
                TerminalReason::LeaseExpired => {
                    Some("The microphone session expired. Press Start to listen again.")
                }
                TerminalReason::Revoked => {
                    Some("Microphone access was revoked. Press Start to try again.")
                }
                TerminalReason::SourceEnded => Some("The selected microphone disconnected."),
                TerminalReason::ResourcePreempted => {
                    Some("Another operation needed the voice resource.")
                }
                TerminalReason::ResourceBusy => {
                    Some("Another operation is using the local engine.")
                }
                TerminalReason::ProviderError => Some("Local voice conversation failed."),
                _ => Some("Voice conversation ended. Press Start to listen again."),
            }
            .map(str::to_string);
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Setup {
    graph: u32,
    devices: Vec<Device>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Start {
    graph: u32,
    device: String,
    mode: VoiceMode,
    conversation_id: Option<ConversationId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Control {
    Stop,
    Interrupt,
    /// Answer the turns that follow from the watched screen.
    IncludeScreen,
    ExcludeScreen,
}

fn check_window(window: &WebviewWindow) -> Result<()> {
    if window.label() != "main" {
        return Err(InferenceError::new(
            ErrorCode::PolicyDenied,
            "Voice controls belong to the main window.",
        ));
    }
    Ok(())
}

pub(crate) fn focused(window: &WebviewWindow) -> bool {
    indicator_window_visible(window) && window.is_focused().unwrap_or(false)
}

/// Why the window can't show the indicator, or `None` when it can. Later
/// checks run only after the earlier ones pass.
pub(crate) fn window_loss(
    visible: bool,
    focused: impl FnOnce() -> bool,
    uncovered: impl FnOnce() -> bool,
) -> Option<RevocationSource> {
    if !visible {
        Some(RevocationSource::WindowHidden)
    } else if !focused() {
        Some(RevocationSource::WindowUnfocused)
    } else if !uncovered() {
        Some(RevocationSource::WindowHidden)
    } else {
        None
    }
}

/// The main-window events that revoke voice.
pub(crate) fn window_event_loss(event: &tauri::WindowEvent) -> Option<RevocationSource> {
    match event {
        tauri::WindowEvent::Focused(false) => Some(RevocationSource::WindowUnfocused),
        tauri::WindowEvent::Destroyed | tauri::WindowEvent::CloseRequested { .. } => {
            Some(RevocationSource::WindowClosed)
        }
        _ => None,
    }
}

pub(crate) fn capture_end(failure: AudioFailure) -> (TerminalReason, Option<RevocationSource>) {
    match failure {
        AudioFailure::Disconnected => (TerminalReason::SourceEnded, None),
        AudioFailure::RouteUnverified => {
            (TerminalReason::Revoked, Some(RevocationSource::SourceLost))
        }
        AudioFailure::Cancelled => (TerminalReason::Cancelled, None),
        _ => (TerminalReason::ProviderError, None),
    }
}

impl VoiceDesk {
    fn current(&self) -> MutexGuard<'_, Option<Arc<Run>>> {
        self.current.lock().expect("voice desktop owner")
    }

    /// Whether a voice conversation has not yet finished.
    pub(crate) fn is_active(&self) -> bool {
        self.current()
            .as_ref()
            .is_some_and(|run| run.state().closed.is_none())
    }

    fn find(&self, id: LiveSessionId) -> Option<Arc<Run>> {
        self.current()
            .as_ref()
            .filter(|run| run.lease.status().id == id)
            .cloned()
    }

    fn indicator_loss(&self, window: &WebviewWindow) -> Option<RevocationSource> {
        window_loss(
            indicator_window_visible(window),
            || window.is_focused().unwrap_or(false),
            || {
                !self.x11.load(Ordering::Acquire)
                    || (self.unobscured.load(Ordering::Acquire)
                        && indicator_window_uncovered(window))
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn fixture_snapshot(&self) -> Option<serde_json::Value> {
        self.current()
            .as_ref()
            .map(|run| serde_json::to_value(run.snapshot()).unwrap())
    }

    pub(crate) fn lose_indicator(&self, source: RevocationSource) {
        if let Some(run) = self.current().as_ref() {
            run.lose_indicator(source);
        }
    }
}

pub(crate) fn observe_window(window: &WebviewWindow) -> tauri::Result<()> {
    let gtk = window.gtk_window()?;
    let desk = window.state::<VoiceDesk>();
    let x11 = uses_native_x11(&gtk);
    desk.x11.store(x11, Ordering::Release);
    if x11 {
        gtk.add_events(gdk::EventMask::VISIBILITY_NOTIFY_MASK);
        let app = window.app_handle().clone();
        gtk.connect_event(move |_, event| {
            if let Some(event) = event.downcast_ref::<gdk::EventVisibility>() {
                let desk = app.state::<VoiceDesk>();
                let visible = event.state() == gdk::VisibilityState::Unobscured;
                desk.unobscured.store(visible, Ordering::Release);
                if !visible {
                    desk.lose_indicator(RevocationSource::WindowHidden);
                }
            }
            gtk::glib::Propagation::Proceed
        });
    }
    let app = window.app_handle().clone();
    gtk.connect_unmap(move |_| {
        let desk = app.state::<VoiceDesk>();
        desk.unobscured.store(false, Ordering::Release);
        desk.lose_indicator(RevocationSource::WindowHidden);
    });
    Ok(())
}

#[tauri::command]
pub(crate) async fn voice_conversation_setup(window: WebviewWindow) -> Result<Setup> {
    check_window(&window)?;
    let (graph, mut devices) = tauri::async_runtime::spawn_blocking(audio::inputs)
        .await
        .map_err(|_| capture_error(AudioFailure::Unavailable))?
        .map_err(capture_error)?;
    devices.retain(|device| device.kind == LiveAudioKind::Microphone);
    Ok(Setup { graph, devices })
}

#[tauri::command]
pub(crate) async fn voice_conversation_start(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
    desk: State<'_, VoiceDesk>,
    speech: State<'_, SpeechDesk>,
    request: Start,
) -> Result<LiveSessionId> {
    check_window(&window)?;
    let _prompt = desk.prompt.try_lock().map_err(|_| {
        InferenceError::new(ErrorCode::Busy, "A microphone confirmation is pending.")
    })?;
    if !focused(&window) {
        return Err(InferenceError::new(
            ErrorCode::PolicyDenied,
            "Keep this window visible to use the microphone.",
        ));
    }
    if desk.is_active() {
        return Err(InferenceError::new(
            ErrorCode::Busy,
            "Wait for the current voice session to stop.",
        ));
    }
    speech.cloud_free()?;
    let serial = request
        .device
        .parse()
        .ok()
        .filter(|_| request.device.len() <= 20)
        .ok_or_else(|| {
            InferenceError::new(ErrorCode::InvalidConfig, "Choose an available microphone.")
        })?;
    let engine = &desktop.engine;
    engine.check_voice_model()?;
    speech_process::executable()?;
    kokoro_process::executable()?;
    if !engine.speech_model_installed()? {
        return Err(InferenceError::new(
            ErrorCode::NoModel,
            "Install Whisper Base in Models to use voice conversation.",
        ));
    }
    if !speech.voice_assets_available(engine)? {
        return Err(InferenceError::new(
            ErrorCode::NoModel,
            "Install Kokoro in Models to use voice conversation.",
        ));
    }
    if let Some(id) = request.conversation_id {
        engine.get_conversation(id)?;
    }
    let gesture = confirm(
        &window, "Start voice conversation?",
        "Use your selected microphone while this window is focused. Voice processing runs on this device. Turns are saved in Chat, except turns that include your screen, which are not saved.",
    ).await.map_err(|message| InferenceError::new(ErrorCode::PolicyDenied, message))?;
    let capture = speech.capture()?;
    let run = open_run(engine, request.mode, request.conversation_id, gesture)?;
    let id = run.lease.status().id;
    *desk.current() = Some(run.clone());
    let (engine, speech, graph) = (engine.clone(), speech.inner().clone(), request.graph);
    let app = window.app_handle().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let screen = || app.state::<LiveDesk>().shared_screen();
        run_session(&run, &engine, &speech, capture, graph, serial, &screen);
    });
    Ok(id)
}

fn open_run(
    engine: &Engine,
    mode: VoiceMode,
    conversation_id: Option<ConversationId>,
    gesture: UserGesture,
) -> Result<Arc<Run>> {
    let suspend = SuspendGuard::new().ok_or_else(|| {
        InferenceError::new(
            ErrorCode::UnsupportedCapability,
            "The desktop could not verify sleep protection.",
        )
    })?;
    let lease = engine
        .open_voice_session(gesture, LEASE, move || suspend.awake())
        .map_err(|error| {
            let code = match error {
                LiveOpenError::Busy => ErrorCode::Busy,
                LiveOpenError::Denied(_) => ErrorCode::PolicyDenied,
                _ => ErrorCode::WorkerStopped,
            };
            InferenceError::new(code, "The microphone session could not be authorized.")
        })?;
    Ok(Arc::new(Run::new(lease, mode, conversation_id)))
}

fn run_session(
    run: &Arc<Run>,
    engine: &Engine,
    speech: &SpeechDesk,
    capture: AudioCaptureGuard,
    graph: u32,
    serial: u64,
    screen: &dyn Fn() -> Option<SharedScreen>,
) {
    std::thread::scope(|scope| {
        let (send, receive) = mpsc::sync_channel(1);
        let source = scope.spawn(|| run.capture(graph, serial, send));
        while run.lease.control().is_active() {
            let utterance = match receive.recv_timeout(POLL) {
                Ok(utterance) => utterance,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let Some(cancel) = run.start_turn() else {
                break;
            };
            #[cfg(test)]
            {
                run.state().metrics = Metrics {
                    endpoint_ms: utterance.endpoint_ms,
                    ..Metrics::default()
                };
            }
            if let Err(error) = turn::process(run, engine, speech, utterance.audio, &cancel, screen)
            {
                run.fail_turn(error, &cancel);
            }
            run.finish_turn(run.lease.control().is_active());
        }
        if source.join().is_err() {
            run.end(
                TerminalReason::ProviderError,
                Some("Microphone capture stopped unexpectedly.".into()),
            );
        }
    });
    drop(capture);
    if let Some(agent_core::live::LiveEvent::SessionClosed { receipt }) =
        tauri::async_runtime::block_on(run.lease.next_event())
    {
        run.finish_session(receipt);
    }
}

#[tauri::command]
pub(crate) fn voice_conversation_update(
    window: WebviewWindow,
    desk: State<'_, VoiceDesk>,
    id: LiveSessionId,
    indicator: bool,
) -> Result<Option<Snapshot>> {
    check_window(&window)?;
    let Some(run) = desk.find(id) else {
        return Ok(None);
    };
    let loss = desk.indicator_loss(&window);
    if loss.is_none() && indicator && run.lease.control().is_active() {
        if !run.indicator.renew_if_current() {
            run.lose_indicator(RevocationSource::IndicatorUnavailable);
        }
    } else if run.indicator.marked() || run.state().microphone_open {
        run.lose_indicator(loss.unwrap_or(RevocationSource::IndicatorUnavailable));
    }
    Ok(Some(run.snapshot()))
}

#[tauri::command]
pub(crate) fn voice_conversation_control(
    window: WebviewWindow,
    desk: State<'_, VoiceDesk>,
    live: State<'_, LiveDesk>,
    id: LiveSessionId,
    control: Control,
) -> Result<()> {
    check_window(&window)?;
    if let Some(run) = desk.find(id) {
        match control {
            Control::Stop => run.end(TerminalReason::UserStopped, None),
            Control::Interrupt if run.lease.control().is_active() => {
                run.interrupt(&mut run.state(), false);
            }
            Control::Interrupt => {}
            Control::IncludeScreen => run.include_screen(live.voice_screen_block())?,
            Control::ExcludeScreen => run.exclude_screen(),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::{
        capability::Invocation,
        classification::{Labels, SYSTEM_TEXT},
        live::LiveEvent,
        synthesis::{KOKORO_PCM, Pcm, SynthesisOffer, Synthesize, Synthesizer},
    };
    use engine::{
        BackgroundTask, BlockingTask, Platform,
        synthesis::{kokoro_offer, segments, speech_input},
    };
    use zeroize::Zeroizing;

    #[test]
    fn receipt_serializes_only_the_session_metadata() {
        let receipt = Receipt {
            mode: VoiceMode::Headphones,
            start_reason: StartReason::UserGesture,
            stop_reason: TerminalReason::Revoked,
            revocation: Some(RevocationSource::WindowUnfocused),
            turns: 2,
            interruptions: 1,
            skipped_segments: 3,
            elapsed_ms: 1250,
            on_device: true,
            transmitted_groups: 0,
        };
        assert_eq!(
            serde_json::to_value(receipt).unwrap(),
            serde_json::json!({
                "mode": "headphones", "startReason": "user_gesture", "stopReason": "revoked",
                "revocation": "window_unfocused",
                "turns": 2, "interruptions": 1, "skippedSegments": 3, "elapsedMs": 1250,
                "onDevice": true, "transmittedGroups": 0
            })
        );
    }

    struct TestHost;

    impl Platform for TestHost {
        fn spawn_blocking(&self, task: BlockingTask) {
            drop(std::thread::spawn(task));
        }

        fn spawn(&self, task: BackgroundTask) {
            drop(tauri::async_runtime::spawn(task));
        }

        fn available_memory(&self) -> Option<u64> {
            None
        }
    }

    pub(super) fn engine() -> Engine {
        Engine::new(
            Arc::new(TestHost),
            Arc::new(inference::InferenceWorker::spawn(inference::LlamaProvider::default).unwrap()),
            storage::SqliteStore::open_test_fixture(std::path::Path::new(":memory:")).unwrap(),
            ":memory:".into(),
        )
        .unwrap()
    }

    pub(super) fn session(engine: &Engine) -> Arc<Run> {
        open_run(engine, VoiceMode::Speakers, None, UserGesture::confirmed()).unwrap()
    }

    fn close(run: &Run) -> Snapshot {
        let Some(LiveEvent::SessionClosed { receipt }) =
            tauri::async_runtime::block_on(run.lease.next_event())
        else {
            panic!("missing terminal event");
        };
        run.finish_session(receipt);
        run.snapshot()
    }

    /// Reads what the English voice can, or fails every request when told to.
    struct FixtureVoice {
        offer: SynthesisOffer,
        failure: Option<(ErrorCode, &'static str)>,
        spoken: Vec<String>,
    }

    impl FixtureVoice {
        fn new(failure: Option<(ErrorCode, &'static str)>) -> Self {
            Self {
                offer: kokoro_offer(),
                failure,
                spoken: Vec::new(),
            }
        }
    }

    impl Synthesizer for FixtureVoice {
        fn offer(&self) -> &SynthesisOffer {
            &self.offer
        }

        fn can_pronounce(&self, text: &str) -> bool {
            kokoro_process::pronounceable(text, &Default::default())
        }

        fn synthesize(&mut self, request: Invocation<Synthesize>) -> Result<Pcm> {
            if let Some((code, message)) = self.failure {
                return Err(InferenceError::new(code, message));
            }
            self.spoken.push(request.input.text.value().to_string());
            Ok(Pcm {
                samples: Zeroizing::new(vec![1; 2_400]),
                format: KOKORO_PCM,
            })
        }
    }

    /// Run one reply through the voice segment step. `true` marks audio.
    fn read_reply(
        engine: &Engine,
        run: &Run,
        cancel: &Cancellation,
        voice: &mut FixtureVoice,
        reply: &str,
    ) -> Result<Vec<bool>> {
        let labels = Labels::from_source(SYSTEM_TEXT);
        let text = engine.spoken_voice_sentence(reply, 1, &labels)?;
        let mut synthesis = engine.local_synthesis(text.source.clone(), cancel.clone());
        segments(text.text.value())
            .map(|segment| {
                let input = speech_input(segment, &text, "en", "af_maple", 1.0);
                turn::voice_segment(run, &mut synthesis, voice, input).map(|audio| audio.is_some())
            })
            .collect()
    }

    const MIXED_REPLY: &str = "The first part. 你好世界。 Then visit the Île.";

    #[test]
    fn an_unreadable_segment_is_skipped_and_later_segments_are_still_spoken() {
        let engine = engine();
        let run = session(&engine);
        let cancel = run.start_turn().unwrap();
        let mut voice = FixtureVoice::new(None);
        let heard = read_reply(&engine, &run, &cancel, &mut voice, MIXED_REPLY).unwrap();
        assert_eq!(heard, [true, false, true]);
        assert_eq!(voice.spoken, ["The first part.", "Then visit the Île."]);
        assert!(run.lease.control().is_active() && !cancel.is_cancelled());
        let snapshot = run.snapshot();
        assert_eq!(snapshot.reading_notice, Some(UNREAD_NOTICE));
        assert!(snapshot.notice.is_none() && snapshot.receipt.is_none());
    }

    #[test]
    fn a_synthesis_failure_still_ends_the_session_with_its_message() {
        for failure in [
            (ErrorCode::TimedOut, "Local speech synthesis took too long."),
            (
                ErrorCode::GenerationFailed,
                "Kokoro could not produce audio for this text.",
            ),
        ] {
            let engine = engine();
            let run = session(&engine);
            let cancel = run.start_turn().unwrap();
            let mut voice = FixtureVoice::new(Some(failure));
            let error = read_reply(&engine, &run, &cancel, &mut voice, MIXED_REPLY).unwrap_err();
            assert_eq!(error.code, failure.0);
            run.fail_turn(error, &cancel);
            assert!(!run.lease.control().is_active());
            let closed = close(&run);
            assert_eq!(closed.notice.as_deref(), Some(failure.1));
            let receipt = closed.receipt.unwrap();
            assert!(matches!(receipt.stop_reason, TerminalReason::ProviderError));
            assert_eq!(receipt.skipped_segments, 0);
        }
    }

    #[test]
    fn a_revoked_session_records_the_first_source_that_fired() {
        for (source, name) in [
            (
                RevocationSource::IndicatorUnavailable,
                "indicator_unavailable",
            ),
            (RevocationSource::WindowUnfocused, "window_unfocused"),
            (RevocationSource::WindowHidden, "window_hidden"),
            (RevocationSource::WindowClosed, "window_closed"),
            (RevocationSource::SourceLost, "source_lost"),
        ] {
            let engine = engine();
            let run = session(&engine);
            run.lose_indicator(source);
            // A later check doesn't replace the source that ended the session.
            run.lose_indicator(RevocationSource::Other);
            let closed = close(&run);
            assert_eq!(closed.notice.as_deref(), Some(INDICATOR_LOST));
            let receipt = serde_json::to_value(closed.receipt.unwrap()).unwrap();
            assert_eq!(receipt["stopReason"], "revoked");
            assert_eq!(receipt["revocation"], name);
        }
    }

    #[test]
    fn only_a_revoked_session_records_a_revocation_source() {
        let engine = engine();
        let run = session(&engine);
        run.end(TerminalReason::UserStopped, None);
        run.lose_indicator(RevocationSource::WindowUnfocused);
        let receipt = serde_json::to_value(close(&run).receipt.unwrap()).unwrap();
        assert_eq!(receipt["stopReason"], "user_stopped");
        assert!(receipt.get("revocation").is_none());
    }

    #[test]
    fn a_revocation_from_outside_the_desktop_checks_is_recorded_as_other() {
        let engine = engine();
        let run = session(&engine);
        assert!(run.lease.control().revoke());
        run.lose_indicator(RevocationSource::WindowHidden);
        let receipt = close(&run).receipt.unwrap();
        assert_eq!(receipt.revocation, Some(RevocationSource::Other));
    }

    #[test]
    fn a_stale_indicator_heartbeat_is_recorded_as_an_unavailable_indicator() {
        let engine = engine();
        let run = session(&engine);
        assert!(!run.keep_running(true));
        let receipt = close(&run).receipt.unwrap();
        assert_eq!(
            receipt.revocation,
            Some(RevocationSource::IndicatorUnavailable)
        );
    }

    #[test]
    fn window_events_and_checks_map_to_their_revocation_source() {
        use tauri::WindowEvent;
        assert_eq!(
            window_event_loss(&WindowEvent::Focused(false)),
            Some(RevocationSource::WindowUnfocused)
        );
        assert_eq!(
            window_event_loss(&WindowEvent::Destroyed),
            Some(RevocationSource::WindowClosed)
        );
        assert_eq!(window_event_loss(&WindowEvent::Focused(true)), None);

        let hidden = Some(RevocationSource::WindowHidden);
        let unfocused = Some(RevocationSource::WindowUnfocused);
        assert_eq!(window_loss(false, || false, || false), hidden);
        assert_eq!(window_loss(true, || false, || false), unfocused);
        assert_eq!(window_loss(true, || true, || false), hidden);
        assert_eq!(window_loss(true, || true, || true), None);
    }

    #[test]
    fn only_an_unverified_audio_route_ends_capture_as_a_revocation() {
        let ended = |failure| {
            let (reason, source) = capture_end(failure);
            (serde_json::to_value(reason).unwrap(), source)
        };
        assert_eq!(
            ended(AudioFailure::RouteUnverified),
            ("revoked".into(), Some(RevocationSource::SourceLost))
        );
        for (failure, reason) in [
            (AudioFailure::Disconnected, "source_ended"),
            (AudioFailure::Cancelled, "cancelled"),
            (AudioFailure::MissingSamples, "provider_error"),
        ] {
            assert_eq!(ended(failure), (reason.into(), None));
        }
    }

    #[test]
    fn the_receipt_counts_skipped_segments_across_turns() {
        let engine = engine();
        let run = session(&engine);
        let cancel = run.start_turn().unwrap();
        let mut voice = FixtureVoice::new(None);
        read_reply(&engine, &run, &cancel, &mut voice, "你好。 Done. Москва.").unwrap();
        // The reply text stays on screen while listening, and so does the notice.
        run.finish_turn(true);
        assert_eq!(run.snapshot().reading_notice, Some(UNREAD_NOTICE));
        let cancel = run.start_turn().unwrap();
        assert_eq!(run.snapshot().reading_notice, None);
        read_reply(&engine, &run, &cancel, &mut voice, "All readable.").unwrap();
        assert_eq!(run.snapshot().reading_notice, None);
        read_reply(&engine, &run, &cancel, &mut voice, "Αθήνα.").unwrap();
        run.finish_turn(true);
        run.end(TerminalReason::UserStopped, None);
        let closed = close(&run);
        assert!(closed.notice.is_none() && closed.reading_notice.is_none());
        let receipt = closed.receipt.unwrap();
        assert_eq!((receipt.turns, receipt.skipped_segments), (2, 3));
    }
}
