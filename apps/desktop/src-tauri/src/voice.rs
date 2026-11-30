//! Main-window dictation. Recordings never enter webview IPC. A completed
//! transcription carries a Rust-owned draft ticket so edits retain provenance.

use agent_core::{
    audio::{CAPTURE_RATE, Microphone, SpeechText},
    chat::ConversationId,
    classification::{Classified, Labels, USER_INPUT},
    inference::{Cancellation, ErrorCode, InferenceError, Result},
};
use engine::{Engine, audio::SpeechPurpose};
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tauri::{Manager, State, WebviewWindow, ipc::Channel};

use crate::{
    capture::pipewire::audio::{self, AudioFailure, Device},
    commands::Desktop,
    speech_process::{self, WhisperProcess},
};

const INDICATOR_TIMEOUT: Duration = Duration::from_millis(700);

#[derive(Default)]
pub(crate) struct VoiceDesk(Mutex<Desk>);

#[derive(Default)]
struct Desk {
    job: Option<Arc<Job>>,
    drafts: Vec<Draft>,
    revoked: Vec<String>,
}

pub(crate) struct Job {
    id: String,
    pub(crate) cancel: Cancellation,
    pub(crate) stop: AtomicBool,
    pub(crate) heartbeat: Mutex<Option<Instant>>,
}

impl Job {
    pub(crate) fn new(id: String) -> Self {
        Self {
            id,
            cancel: Cancellation::default(),
            stop: AtomicBool::new(false),
            heartbeat: Mutex::new(None),
        }
    }
}

#[derive(PartialEq, Eq)]
struct Draft {
    id: String,
    conversation: Option<ConversationId>,
    labels: Labels,
}

impl VoiceDesk {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Desk>> {
        self.0
            .lock()
            .map_err(|_| error(ErrorCode::WorkerStopped, "Voice input is unavailable."))
    }

    pub(crate) fn cancel_active(&self) {
        if let Ok(desk) = self.lock()
            && let Some(job) = &desk.job
        {
            job.cancel.cancel();
        }
    }

    pub(crate) fn submitted_draft(
        &self,
        token: &str,
        conversation: ConversationId,
        content: String,
    ) -> Result<Classified<String>> {
        let desk = self.lock()?;
        let draft = desk
            .drafts
            .iter()
            .find(|draft| draft.id == token && draft.conversation == Some(conversation))
            .ok_or_else(draft_mismatch)?;
        Ok(Classified::derived(content, [&draft.labels], USER_INPUT))
    }

    pub(crate) fn create_for_draft(
        &self,
        token: &str,
        engine: &engine::Engine,
    ) -> Result<agent_core::chat::Conversation> {
        let mut desk = self.lock()?;
        let draft = desk
            .drafts
            .iter_mut()
            .find(|draft| draft.id == token && draft.conversation.is_none())
            .ok_or_else(draft_mismatch)?;
        let conversation = engine.create_conversation()?;
        draft.conversation = Some(conversation.id);
        Ok(conversation)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VoiceSetup {
    model_available: bool,
    devices: Vec<Device>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Start {
    id: String,
    conversation_id: Option<ConversationId>,
    device: String,
    language: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub(crate) enum Event {
    Recording { seconds: f32, level: f32 },
    Recognizing,
}

fn error(code: ErrorCode, message: &str) -> InferenceError {
    InferenceError::new(code, message)
}

fn capture_error(failure: AudioFailure) -> InferenceError {
    match failure {
        AudioFailure::Unavailable => error(
            ErrorCode::UnsupportedCapability,
            "PipeWire microphone access is unavailable. Check your desktop audio permissions.",
        ),
        AudioFailure::Disconnected => error(
            ErrorCode::NotFound,
            "The selected microphone disconnected. No audio was kept.",
        ),
        AudioFailure::NoSamples => error(
            ErrorCode::TimedOut,
            "The microphone delivered no audio. Check access and try again.",
        ),
        AudioFailure::RouteUnverified | AudioFailure::Unsupported => error(
            ErrorCode::UnsupportedCapability,
            "The microphone returned an unsupported format.",
        ),
        AudioFailure::MissingSamples => error(
            ErrorCode::GenerationFailed,
            "Microphone audio was interrupted. Record the phrase again.",
        ),
        AudioFailure::Cancelled => cancelled(),
    }
}

fn draft_mismatch() -> InferenceError {
    error(
        ErrorCode::PolicyDenied,
        "This dictation belongs to a different Chat draft.",
    )
}

fn cancelled() -> InferenceError {
    error(ErrorCode::Cancelled, "Dictation was cancelled.")
}

fn main_only(window: &WebviewWindow) -> Result<()> {
    if window.label() == "main" {
        Ok(())
    } else {
        Err(error(
            ErrorCode::PolicyDenied,
            "Voice input is available in the main Chat window.",
        ))
    }
}

fn validate_id(id: &str) -> Result<()> {
    if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(error(
            ErrorCode::InvalidConfig,
            "The voice-input session is invalid.",
        ))
    }
}

#[tauri::command]
pub(crate) async fn voice_setup(
    window: WebviewWindow,
    state: State<'_, Desktop>,
) -> Result<VoiceSetup> {
    main_only(&window)?;
    setup(&state.engine).await
}

pub(crate) async fn setup(engine: &Engine) -> Result<VoiceSetup> {
    speech_process::executable()?;

    let model_available = engine.speech_model_installed()?;
    let devices = if model_available {
        tauri::async_runtime::spawn_blocking(audio::microphones)
            .await
            .map_err(|_| capture_error(AudioFailure::Unavailable))?
            .map_err(capture_error)?
    } else {
        Vec::new()
    };
    Ok(VoiceSetup {
        model_available,
        devices,
    })
}

#[tauri::command]
pub(crate) async fn voice_start(
    window: WebviewWindow,
    state: State<'_, Desktop>,
    desk: State<'_, VoiceDesk>,
    request: Start,
    events: Channel<Event>,
) -> Result<SpeechText> {
    main_only(&window)?;
    validate_id(&request.id)?;
    if !window.is_visible().unwrap_or(false)
        || !window.is_focused().unwrap_or(false)
        || window.is_minimized().unwrap_or(true)
    {
        return Err(error(
            ErrorCode::PolicyDenied,
            "Keep Chat visible and focused while recording.",
        ));
    }
    if request.device.len() > 20
        || request.device.parse::<u64>().is_err()
        || request.language.as_deref().is_some_and(|value| {
            !(2..=3).contains(&value.len()) || !value.bytes().all(|b| b.is_ascii_lowercase())
        })
    {
        return Err(error(
            ErrorCode::InvalidConfig,
            "The microphone or recognition language is invalid.",
        ));
    }
    if let Some(id) = request.conversation_id {
        state.engine.get_conversation(id)?;
    }
    speech_process::executable()?;
    #[cfg(target_arch = "x86_64")]
    let capture = window
        .state::<crate::speech_output::SpeechDesk>()
        .capture()?;
    let job = Arc::new(Job::new(request.id.clone()));
    // Register before rechecking focus, so a focus event during admission
    // either cancels this job or leaves the subsequent focus check false.
    {
        let mut current = desk.lock()?;
        if current.revoked.contains(&request.id) {
            return Err(cancelled());
        }
        if current.job.is_some() || current.drafts.iter().any(|draft| draft.id == request.id) {
            return Err(error(
                ErrorCode::Busy,
                "Wait for the current dictation to finish.",
            ));
        }
        current.job = Some(Arc::clone(&job));
    }
    if !window.is_focused().unwrap_or(false) {
        job.cancel.cancel();
    }
    let engine = Arc::clone(&state.engine);
    let app = window.app_handle().clone();
    // The worker owns cleanup even if the caller's IPC future is dropped.
    let worker_job = Arc::clone(&job);
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(target_arch = "x86_64")]
        let _capture = capture;
        let result = record_turn(
            &engine,
            &worker_job,
            &request.device,
            request.language.as_deref(),
            SpeechPurpose::Dictation,
            |event| events.send(event).map_err(|_| cancelled()),
        );
        let desk = app.state::<VoiceDesk>();
        let mut current = desk.lock()?;
        current.job = None;
        if worker_job.cancel.is_cancelled() {
            return Err(cancelled());
        }
        let (result, labels) = result?;
        // Keep only a small bounded set of metadata for editable drafts.
        // Neither transcript nor audio is kept by this registry.
        if current.drafts.len() == 32 {
            current.drafts.remove(0);
        }
        current.drafts.push(Draft {
            id: request.id,
            conversation: request.conversation_id,
            labels,
        });
        Ok(result)
    })
    .await
    .map_err(|_| {
        error(
            ErrorCode::WorkerStopped,
            "Voice input stopped unexpectedly.",
        )
    })?
}

pub(crate) fn record_turn(
    engine: &Engine,
    job: &Job,
    device: &str,
    language: Option<&str>,
    purpose: SpeechPurpose,
    mut notify: impl FnMut(Event) -> Result<()>,
) -> Result<(SpeechText, Labels)> {
    let model = engine.open_speech_model(&job.cancel)?;
    let indicator = || {
        job.heartbeat
            .lock()
            .is_ok_and(|last| last.is_some_and(|last| last.elapsed() < INDICATOR_TIMEOUT))
    };
    let deadline = Instant::now() + INDICATOR_TIMEOUT;
    while !indicator() {
        if job.cancel.is_cancelled() || Instant::now() >= deadline {
            return Err(cancelled());
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let observation = engine.authorize_microphone_for(job.cancel.clone(), purpose)?;
    let live = || observation.is_live() && indicator();
    let mut last_update = Instant::now() - Duration::from_secs(1);
    let recording = audio::record(
        Microphone { device_id: device },
        &live,
        &|| job.stop.load(Ordering::Acquire),
        &mut |samples, level| {
            if samples > 0 && last_update.elapsed() >= Duration::from_millis(100) {
                last_update = Instant::now();
                if notify(Event::Recording {
                    seconds: samples as f32 / CAPTURE_RATE as f32,
                    level,
                })
                .is_err()
                {
                    job.cancel.cancel();
                }
            }
        },
    )
    .map_err(capture_error)?;
    drop(observation);
    notify(Event::Recognizing)?;
    engine.transcribe_for(
        recording,
        &WhisperProcess::Dictation(&model.file),
        language,
        job.cancel.clone(),
        purpose,
    )
}

#[tauri::command]
pub(crate) fn voice_heartbeat(
    window: WebviewWindow,
    desk: State<'_, VoiceDesk>,
    id: String,
) -> Result<()> {
    main_only(&window)?;
    let visible = window.is_focused().unwrap_or(false)
        && window.is_visible().unwrap_or(false)
        && !window.is_minimized().unwrap_or(true);
    let current = desk.lock()?;
    if let Some(job) = current.job.as_ref().filter(|job| job.id == id) {
        if !visible {
            job.cancel.cancel();
        } else if let Ok(mut heartbeat) = job.heartbeat.lock() {
            *heartbeat = Some(Instant::now());
        }
    }
    Ok(())
}

#[tauri::command]
pub(crate) fn voice_stop(
    window: WebviewWindow,
    desk: State<'_, VoiceDesk>,
    id: String,
) -> Result<()> {
    main_only(&window)?;
    let current = desk.lock()?;
    if let Some(job) = current.job.as_ref().filter(|job| job.id == id) {
        job.stop.store(true, Ordering::Release);
    }
    Ok(())
}

#[tauri::command]
pub(crate) fn voice_cancel(
    window: WebviewWindow,
    desk: State<'_, VoiceDesk>,
    id: String,
) -> Result<()> {
    main_only(&window)?;
    let mut current = desk.lock()?;
    if let Some(job) = current.job.as_ref().filter(|job| job.id == id) {
        job.cancel.cancel();
    }
    current.drafts.retain(|draft| draft.id != id);
    validate_id(&id)?;
    if !current.revoked.contains(&id) {
        if current.revoked.len() == 32 {
            current.revoked.remove(0);
        }
        current.revoked.push(id);
    }
    Ok(())
}
