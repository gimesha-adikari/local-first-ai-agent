//! Temporary two-way interpretation, with one explicit microphone turn at a time.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use agent_core::{
    classification::{Classified, TRANSCRIPT},
    inference::{ErrorCode, InferenceError, Result},
    translation::{Language, TranslationPurpose, TranslationRequest, TranslationSelection},
};
use engine::{Engine, audio::SpeechPurpose, captions::RETENTION};
use serde::{Deserialize, Serialize};
use tauri::{Manager, State, WebviewWindow};

use crate::{
    commands::Desktop,
    speech_output::SpeechDesk,
    speech_process,
    translation::TranslationView,
    voice::{self, VoiceSetup},
};

const LABEL: &str = "interpreter";
const HISTORY_LIMIT: usize = 6;

#[derive(Clone, Default)]
pub(crate) struct InterpreterDesk(Arc<Desk>);

#[derive(Default)]
struct Desk {
    state: Mutex<Session>,
    sequence: AtomicU64,
}

#[derive(Default)]
struct Session {
    open: bool,
    active: Option<Active>,
    turns: VecDeque<Turn>,
    notice: Option<InferenceError>,
    revision: u64,
}

struct Active {
    id: u64,
    job: Arc<voice::Job>,
    phase: Phase,
    seconds: f32,
    finished: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Connecting,
    Recording,
    Transcribing,
    Translating,
    TranslationDelayed,
    Cancelling,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Turn {
    id: u64,
    source: Language,
    target: Language,
    original: String,
    translation: Option<TranslationView>,
    error: Option<InferenceError>,
    #[serde(skip)]
    expires_from: Option<Instant>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    id: Option<u64>,
    phase: Option<Phase>,
    seconds: f32,
    notice: Option<InferenceError>,
    turns: Option<VecDeque<Turn>>,
    revision: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Start {
    device: String,
    source_language: String,
    selection: TranslationSelection,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Control {
    Finish,
    Cancel,
}

fn unavailable() -> InferenceError {
    InferenceError::new(
        ErrorCode::WorkerStopped,
        "The interpreter stopped unexpectedly.",
    )
}

fn denied() -> InferenceError {
    InferenceError::new(
        ErrorCode::PolicyDenied,
        "Keep the Interpreter visible and focused while recording.",
    )
}

fn ensure_window(window: &WebviewWindow) -> Result<()> {
    (window.label() == LABEL).then_some(()).ok_or_else(denied)
}

fn focused(window: &WebviewWindow) -> bool {
    window.is_focused().unwrap_or(false)
        && window.is_visible().unwrap_or(false)
        && !window.is_minimized().unwrap_or(true)
}

impl InterpreterDesk {
    fn lock(&self) -> Result<MutexGuard<'_, Session>> {
        self.0.state.lock().map_err(|_| unavailable())
    }

    pub(crate) fn open(&self) {
        if let Ok(mut state) = self.lock() {
            state.open = true;
        }
    }

    pub(crate) fn close(&self, speech: &SpeechDesk) {
        if let Ok(mut state) = self.lock() {
            state.cancel();
            *state = Session::default();
            speech.cancel_owner(LABEL);
        }
    }

    pub(crate) fn lose_focus(&self) {
        if let Ok(mut state) = self.lock() {
            state.cancel();
        }
    }

    fn update(&self, id: u64, update: impl FnOnce(&mut Session)) {
        if let Ok(mut state) = self.lock()
            && state.active.as_ref().is_some_and(|active| active.id == id)
        {
            update(&mut state);
        }
    }

    pub(crate) fn with_spoken_turn<T>(
        &self,
        window: &WebviewWindow,
        id: u64,
        language: &str,
        play: impl FnOnce(&TranslationView, Duration) -> Result<T>,
    ) -> Result<T> {
        ensure_window(window)?;
        if !focused(window) {
            return Err(denied());
        }
        let mut state = self.lock()?;
        state.expire();
        let (result, expires_from) = state
            .turns
            .iter()
            .find(|turn| turn.id == id)
            .and_then(|turn| turn.translation.as_ref().zip(turn.expires_from))
            .filter(|(result, _)| result.receipt.target_language.code == language)
            .ok_or_else(|| {
                InferenceError::new(
                    ErrorCode::UnsupportedCapability,
                    "A compatible voice is required to play this translation.",
                )
            })?;
        play(result, RETENTION.saturating_sub(expires_from.elapsed()))
    }
}

impl Session {
    fn cancel(&mut self) {
        if let Some(active) = self.active.as_mut() {
            active.job.cancel.cancel();
            active.phase = Phase::Cancelling;
            let previous = self.turns.len();
            self.turns.retain(|turn| turn.id != active.id);
            if self.turns.len() != previous {
                self.revision += 1;
            }
        }
    }

    fn expire(&mut self) {
        let previous = self.turns.len();
        self.turns.retain(|turn| {
            turn.expires_from
                .is_none_or(|time| time.elapsed() < RETENTION)
        });
        if self.turns.len() != previous {
            self.revision += 1;
        }
    }
}

#[tauri::command]
pub(crate) async fn interpreter_setup(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
) -> Result<VoiceSetup> {
    ensure_window(&window)?;
    voice::setup(&desktop.engine).await
}

#[tauri::command]
pub(crate) fn interpreter_start(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
    desk: State<'_, InterpreterDesk>,
    request: Start,
) -> Result<u64> {
    ensure_window(&window)?;
    if !focused(&window) {
        return Err(denied());
    }
    if !matches!(request.device.len(), 1..=20) || request.device.parse::<u64>().is_err() {
        return Err(InferenceError::new(
            ErrorCode::InvalidConfig,
            "Choose an available microphone.",
        ));
    }
    let source =
        Language::find(&request.source_language).ok_or_else(engine::translation::unsupported)?;
    let (_, target) = desktop
        .engine
        .translation_direction(Some(source), &request.selection)?;
    if source == target {
        return Err(engine::translation::unsupported());
    }
    speech_process::executable()?;
    let mut state = desk.lock()?;
    if !state.open || !focused(&window) {
        return Err(denied());
    }
    if state.active.is_some() {
        return Err(InferenceError::new(
            ErrorCode::Busy,
            "Finish the current speaking turn first.",
        ));
    }
    let capture = window.state::<SpeechDesk>().capture()?;
    let id = desk.0.sequence.fetch_add(1, Ordering::Relaxed) + 1;
    let job = Arc::new(voice::Job::new(id.to_string()));
    state.active = Some(Active {
        id,
        job: job.clone(),
        phase: Phase::Connecting,
        seconds: 0.0,
        finished: None,
    });
    state.notice = None;
    drop(state);

    let desk = desk.inner().clone();
    let engine = Arc::clone(&desktop.engine);
    tauri::async_runtime::spawn(async move {
        let recorder = desk.clone();
        let capture_engine = engine.clone();
        let capture_job = job.clone();
        let device = request.device;
        let recognized = tauri::async_runtime::spawn_blocking(move || {
            let _capture = capture;
            voice::record_turn(
                &capture_engine,
                &capture_job,
                &device,
                Some(source.code),
                SpeechPurpose::Interpreter,
                |event| {
                    recorder.update(id, |state| {
                        let Some(active) = state
                            .active
                            .as_mut()
                            .filter(|active| !active.job.cancel.is_cancelled())
                        else {
                            return;
                        };
                        match event {
                            voice::Event::Recording { seconds, .. } => {
                                active.seconds = seconds;
                                active.phase = Phase::Recording;
                            }
                            voice::Event::Recognizing => {
                                active.finished.get_or_insert_with(Instant::now);
                                active.phase = Phase::Transcribing;
                            }
                        }
                    });
                    Ok(())
                },
            )
        })
        .await
        .map_err(|_| unavailable())
        .and_then(|result| result);
        let recognized = match recognized {
            Ok(recognized) if !job.cancel.is_cancelled() => recognized,
            other => {
                desk.update(id, |state| {
                    state.active = None;
                    state.notice = other
                        .err()
                        .filter(|error| error.code != ErrorCode::Cancelled);
                });
                return;
            }
        };

        let (original, labels) = recognized;
        let mut finish = Instant::now();
        desk.update(id, |state| {
            let Some(active) = state
                .active
                .as_mut()
                .filter(|active| !active.job.cancel.is_cancelled())
            else {
                return;
            };
            finish = active.finished.unwrap_or(finish);
            active.phase = Phase::Translating;
            state.expire();
            if state.turns.len() >= HISTORY_LIMIT {
                state.turns.pop_front();
            }
            state.turns.push_back(Turn {
                id,
                source,
                target,
                original: original.text.clone(),
                translation: None,
                error: None,
                expires_from: None,
            });
            state.revision += 1;
        });
        let input = TranslationRequest {
            text: Classified::derived(original.text, [&labels], TRANSCRIPT),
            source_language: source,
            selection: request.selection,
            purpose: TranslationPurpose::Interpreter,
            cancellation: job.cancel.clone(),
        };
        let result = translate_turn(&engine, &input, || {
            desk.update(id, |state| {
                if let Some(active) = state.active.as_mut()
                    && !active.job.cancel.is_cancelled()
                {
                    active.phase = Phase::TranslationDelayed;
                }
            });
        })
        .await;
        drop(input);
        desk.update(id, |state| {
            state.active = None;
            if !job.cancel.is_cancelled()
                && let Some(turn) = state.turns.iter_mut().find(|turn| turn.id == id)
            {
                match result {
                    Ok(result) => {
                        turn.translation = Some(TranslationView::new(
                            result,
                            finish.elapsed().as_millis() as u64,
                        ))
                    }
                    Err(error) => turn.error = Some(error),
                }
                turn.expires_from = Some(Instant::now());
                state.revision += 1;
            }
        });
        tokio::time::sleep(RETENTION).await;
        if let Ok(mut state) = desk.lock() {
            state.expire();
        }
    });
    Ok(id)
}

async fn translate_turn(
    engine: &Engine,
    input: &TranslationRequest,
    on_busy: impl Fn(),
) -> Result<agent_core::translation::TranslationResult> {
    let started = Instant::now();
    loop {
        match engine.translate_text(input).await {
            Err(error) if error.code == ErrorCode::Busy && started.elapsed().as_secs() < 12 => {
                on_busy();
                tokio::time::sleep(Duration::from_millis(125)).await;
            }
            result => return result,
        }
    }
}

#[tauri::command]
pub(crate) fn interpreter_update(
    window: WebviewWindow,
    desk: State<'_, InterpreterDesk>,
    indicator: bool,
    after: Option<u64>,
) -> Result<Snapshot> {
    ensure_window(&window)?;
    let mut state = desk.lock()?;
    state.expire();
    if let Some(active) = state.active.as_ref() {
        if !focused(&window) {
            state.cancel();
        } else if indicator && let Ok(mut last) = active.job.heartbeat.lock() {
            *last = Some(Instant::now());
        }
    }
    let active = state.active.as_ref();
    Ok(Snapshot {
        id: active.map(|active| active.id),
        phase: active.map(|active| active.phase),
        seconds: active.map_or(0.0, |active| active.seconds),
        notice: state.notice.clone(),
        turns: (after != Some(state.revision)).then(|| state.turns.clone()),
        revision: state.revision,
    })
}

#[tauri::command]
pub(crate) fn interpreter_control(
    window: WebviewWindow,
    desk: State<'_, InterpreterDesk>,
    id: u64,
    control: Control,
) -> Result<()> {
    ensure_window(&window)?;
    let mut state = desk.lock()?;
    if let Some(active) = state.active.as_mut().filter(|active| active.id == id) {
        match control {
            Control::Cancel => state.cancel(),
            Control::Finish if active.phase == Phase::Recording => {
                active.finished.get_or_insert_with(Instant::now);
                active.job.stop.store(true, Ordering::Release);
            }
            Control::Finish => {}
        }
    }
    Ok(())
}
