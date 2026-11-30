//! The main-window owner of a gesture-scoped microphone and local voice turns.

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

use crate::{
    captions::linux::{
        ARM_TIMEOUT, IndicatorHeartbeat, capture_error, indicator_window_uncovered,
        indicator_window_visible, uses_native_x11,
    },
    capture::pipewire::audio::{self, AudioFailure, Device},
    commands::Desktop,
    kokoro_process,
    live::{SuspendGuard, confirm},
    speech_output::{AudioCaptureGuard, SpeechDesk},
    speech_process,
};

const UNREAD_NOTICE: &str = "Part of this reply could not be read aloud.";
const LEASE: Duration = Duration::from_secs(600);
const POLL: Duration = Duration::from_millis(5);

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
    interrupt_ms: Option<u64>,
}

#[cfg(test)]
fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

struct Session {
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
    settled: u32,
    notice: Option<String>,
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
            self.lose_indicator();
            return false;
        }
        if self.state().activity.idle(Instant::now()) {
            self.end(TerminalReason::IdleTimeout, None);
            return false;
        }
        true
    }

    fn lose_indicator(&self) {
        self.end(
            TerminalReason::Revoked,
            Some(
                "The microphone indicator is no longer visible. Press Start to begin again.".into(),
            ),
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
                    let reason = match failure {
                        AudioFailure::Disconnected => TerminalReason::SourceEnded,
                        AudioFailure::RouteUnverified => TerminalReason::Revoked,
                        AudioFailure::Cancelled => TerminalReason::Cancelled,
                        _ => TerminalReason::ProviderError,
                    };
                    self.end(reason, Some(capture_error(failure).message));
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
        self.allow_samples(&state);
        Some(cancel)
    }

    fn finish_turn(&self, live: bool) {
        let mut state = self.state();
        state.turn = None;
        state.settled += 1;
        if live && !state.closing {
            state.activity.phase = VoicePhase::Listening;
            state.activity.heard_speech(Instant::now());
            self.allow_samples(&state);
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
            #[cfg(test)]
            metrics: state.metrics.clone(),
            receipt: state.closed.map(|receipt| Receipt {
                mode: self.mode,
                start_reason: StartReason::UserGesture,
                stop_reason: receipt.reason,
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
        state.transcript.clear();
        state.answer.clear();
        state.partly_unread = false;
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

fn focused(window: &WebviewWindow) -> bool {
    indicator_window_visible(window) && window.is_focused().unwrap_or(false)
}

impl VoiceDesk {
    fn current(&self) -> MutexGuard<'_, Option<Arc<Run>>> {
        self.current.lock().expect("voice desktop owner")
    }

    fn find(&self, id: LiveSessionId) -> Option<Arc<Run>> {
        self.current()
            .as_ref()
            .filter(|run| run.lease.status().id == id)
            .cloned()
    }

    fn indicator_visible(&self, window: &WebviewWindow) -> bool {
        focused(window)
            && (!self.x11.load(Ordering::Acquire)
                || (self.unobscured.load(Ordering::Acquire) && indicator_window_uncovered(window)))
    }

    #[cfg(test)]
    pub(crate) fn fixture_snapshot(&self) -> Option<serde_json::Value> {
        self.current()
            .as_ref()
            .map(|run| serde_json::to_value(run.snapshot()).unwrap())
    }

    pub(crate) fn lose_indicator(&self) {
        if let Some(run) = self.current().as_ref() {
            run.lose_indicator();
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
                    desk.lose_indicator();
                }
            }
            gtk::glib::Propagation::Proceed
        });
    }
    let app = window.app_handle().clone();
    gtk.connect_unmap(move |_| {
        let desk = app.state::<VoiceDesk>();
        desk.unobscured.store(false, Ordering::Release);
        desk.lose_indicator();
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
    if desk
        .current()
        .as_ref()
        .is_some_and(|run| run.state().closed.is_none())
    {
        return Err(InferenceError::new(
            ErrorCode::Busy,
            "Wait for the current voice session to stop.",
        ));
    }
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
        "Use your selected microphone while this window is focused. Voice processing runs on this device. Turns are saved in Chat.",
    ).await.map_err(|message| InferenceError::new(ErrorCode::PolicyDenied, message))?;
    let capture = speech.capture()?;
    let run = open_run(engine, request.mode, request.conversation_id, gesture)?;
    let id = run.lease.status().id;
    *desk.current() = Some(run.clone());
    let (engine, speech, graph) = (engine.clone(), speech.inner().clone(), request.graph);
    tauri::async_runtime::spawn_blocking(move || {
        run_session(&run, &engine, &speech, capture, graph, serial);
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
            if let Err(error) = turn::process(run, engine, speech, utterance.audio, &cancel) {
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
    if desk.indicator_visible(&window) && indicator && run.lease.control().is_active() {
        if !run.indicator.renew_if_current() {
            run.lose_indicator();
        }
    } else if run.indicator.marked() || run.state().microphone_open {
        run.lose_indicator();
    }
    Ok(Some(run.snapshot()))
}

#[tauri::command]
pub(crate) fn voice_conversation_control(
    window: WebviewWindow,
    desk: State<'_, VoiceDesk>,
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
