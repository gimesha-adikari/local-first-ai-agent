//! Explicit Chat playback and fixed synthetic previews. IPC carries only
//! identifiers, controls, state, and receipt metadata.

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use agent_core::{
    chat::{ConversationId, MessageId},
    inference::{Cancellation, ErrorCode, InferenceError, Result},
    intelligence::{Receipt, SessionState},
    synthesis::{KOKORO_PCM, SynthesisOffer},
};
use engine::{
    Engine,
    synthesis::{KOKORO_VOICES, SpokenText, kokoro_offer, segments, speech_input},
};
use serde::{Deserialize, Serialize};
use tauri::{State, WebviewWindow, ipc::Channel};

use crate::{
    capture::pipewire::playback::{Playback, PlaybackStatus},
    commands::Desktop,
    kokoro_process::{self, KokoroAssets, KokoroProcess, cancelled},
};

#[derive(Clone, Default)]
pub(crate) struct SpeechDesk(Arc<Desk>);

#[derive(Default)]
struct Desk {
    state: Mutex<Admission>,
    worker: Mutex<()>,
    assets: Mutex<Option<Arc<KokoroAssets>>>,
    #[cfg(test)]
    voice_fixture_assets: Mutex<Option<Arc<KokoroAssets>>>,
}

#[derive(Default)]
struct Admission {
    current: Option<Arc<Job>>,
    running: usize,
    capture: Option<Microphone>,
    revoked: VecDeque<(&'static str, String)>,
}

/// What holds the microphone.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Microphone {
    /// Captions, dictation, interpretation or local voice.
    Local,
    CloudVoice,
}

struct Job {
    owner: &'static str,
    id: String,
    stopped: Cancellation,
    paused: AtomicBool,
}

struct PlayGuard {
    desk: Arc<Desk>,
    job: Arc<Job>,
}

impl Drop for PlayGuard {
    fn drop(&mut self) {
        if let Ok(mut state) = self.desk.state.lock() {
            state.running -= 1;
            if state
                .current
                .as_ref()
                .is_some_and(|job| Arc::ptr_eq(job, &self.job))
            {
                state.current = None;
            }
        }
    }
}

pub(crate) struct AudioCaptureGuard(Arc<Desk>);

impl Drop for AudioCaptureGuard {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.state.lock() {
            state.capture = None;
        }
    }
}

fn unavailable() -> InferenceError {
    InferenceError::new(ErrorCode::WorkerStopped, "Read aloud stopped unexpectedly.")
}

fn capture_busy() -> InferenceError {
    InferenceError::new(
        ErrorCode::Busy,
        "Stop captions, finish dictation, or stop playback before starting another speech operation.",
    )
}

fn cloud_busy() -> InferenceError {
    InferenceError::new(
        ErrorCode::Busy,
        "A cloud voice session is using the microphone. Stop it first.",
    )
}

/// Why a microphone held by `holder` refuses another use.
fn held(holder: Microphone) -> InferenceError {
    match holder {
        Microphone::Local => capture_busy(),
        Microphone::CloudVoice => cloud_busy(),
    }
}

impl SpeechDesk {
    fn register(
        &self,
        owner: &'static str,
        id: String,
        stopped: Cancellation,
    ) -> Result<PlayGuard> {
        let mut state = self.0.state.lock().map_err(|_| unavailable())?;
        if state
            .revoked
            .iter()
            .any(|entry| entry.0 == owner && entry.1 == id)
        {
            return Err(cancelled());
        }
        if let Some(holder) = state.capture {
            return Err(held(holder));
        }
        if state.running >= 2 || state.current.as_ref().is_some_and(|job| job.id == id) {
            return Err(InferenceError::new(
                ErrorCode::Busy,
                "Wait for the current playback to finish stopping.",
            ));
        }
        let job = Arc::new(Job {
            owner,
            id,
            stopped,
            paused: AtomicBool::new(false),
        });
        if let Some(previous) = state.current.replace(Arc::clone(&job)) {
            previous.stopped.cancel();
        }
        state.running += 1;
        Ok(PlayGuard {
            desk: Arc::clone(&self.0),
            job,
        })
    }

    pub(crate) fn capture(&self) -> Result<AudioCaptureGuard> {
        self.hold(Microphone::Local)
    }

    /// The microphone for a cloud voice session, so that whatever is refused
    /// meanwhile says why.
    pub(crate) fn capture_cloud(&self) -> Result<AudioCaptureGuard> {
        self.hold(Microphone::CloudVoice)
    }

    fn hold(&self, holder: Microphone) -> Result<AudioCaptureGuard> {
        let mut state = self.0.state.lock().map_err(|_| unavailable())?;
        if let Some(current) = state.capture {
            return Err(held(current));
        }
        if state.running != 0 {
            return Err(capture_busy());
        }
        state.capture = Some(holder);
        Ok(AudioCaptureGuard(Arc::clone(&self.0)))
    }

    /// Refused while a cloud voice session runs. For what must not even open a
    /// dialog or window then, since taking the focus would end that session.
    pub(crate) fn cloud_free(&self) -> Result<()> {
        let state = self.0.state.lock().map_err(|_| unavailable())?;
        if state.capture == Some(Microphone::CloudVoice) {
            return Err(cloud_busy());
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_voice_fixture_assets(&self, assets: KokoroAssets) {
        *self.0.voice_fixture_assets.lock().unwrap() = Some(Arc::new(assets));
    }

    #[cfg(test)]
    pub(crate) fn voice_fixture_assets(&self) -> Option<Arc<KokoroAssets>> {
        self.0.voice_fixture_assets.lock().unwrap().clone()
    }

    pub(crate) fn voice_assets_available(&self, engine: &Engine) -> Result<bool> {
        #[cfg(test)]
        if self.voice_fixture_assets().is_some() {
            return Ok(true);
        }
        engine.synthesis_model_installed()
    }

    pub(crate) fn voice_assets(
        &self,
        turn: &engine::live::voice::VoiceTurn<'_>,
        cancel: &Cancellation,
    ) -> Result<Arc<KokoroAssets>> {
        #[cfg(test)]
        if let Some(assets) = self.voice_fixture_assets() {
            return Ok(assets);
        }
        let archive = turn.synthesis_archive(cancel)?;
        cached_assets(&self.0, archive, cancel)
    }

    pub(crate) fn clear_assets(&self) {
        if let Ok(mut assets) = self.0.assets.lock() {
            assets.take();
        }
    }

    pub(crate) fn cancel_owner(&self, owner: &str) {
        if let Ok(state) = self.0.state.lock()
            && let Some(job) = state.current.as_ref().filter(|job| job.owner == owner)
        {
            job.stopped.cancel();
        }
    }
}

#[derive(Serialize)]
pub(crate) struct SpeechSettings {
    installed: bool,
    available: bool,
    offer: SynthesisOffer,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Play {
    id: String,
    conversation_id: Option<ConversationId>,
    message_id: Option<MessageId>,
    voice: String,
    rate: f32,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Control {
    Pause,
    Resume,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Event {
    Preparing,
    Playing,
    Paused,
    Completed,
    Stopped,
}

fn main_only(window: &WebviewWindow) -> Result<()> {
    if window.label() == "main" {
        Ok(())
    } else {
        Err(InferenceError::new(
            ErrorCode::PolicyDenied,
            "Read aloud is available in the main window.",
        ))
    }
}

fn speech_owner(window: &WebviewWindow) -> Result<&'static str> {
    match window.label() {
        "main" => Ok("main"),
        "interpreter" => Ok("interpreter"),
        _ => Err(InferenceError::new(
            ErrorCode::PolicyDenied,
            "Speech output is unavailable in this window.",
        )),
    }
}

fn validate_id(id: &str) -> Result<()> {
    if id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        Ok(())
    } else {
        Err(InferenceError::new(
            ErrorCode::InvalidConfig,
            "Invalid speech playback identifier.",
        ))
    }
}

#[tauri::command]
pub(crate) fn speech_settings(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
) -> Result<SpeechSettings> {
    speech_owner(&window)?;
    Ok(SpeechSettings {
        installed: desktop.engine.synthesis_model_installed()?,
        available: kokoro_process::executable().is_ok(),
        offer: kokoro_offer(),
    })
}

#[tauri::command]
pub(crate) fn speech_control(
    window: WebviewWindow,
    desk: State<'_, SpeechDesk>,
    id: String,
    action: Control,
) -> Result<bool> {
    let owner = speech_owner(&window)?;
    validate_id(&id)?;
    let mut state = desk.0.state.lock().map_err(|_| unavailable())?;
    if let Some(job) = state
        .current
        .as_ref()
        .filter(|job| job.id == id && job.owner == owner)
    {
        match action {
            Control::Pause => job.paused.store(true, Ordering::Release),
            Control::Resume => job.paused.store(false, Ordering::Release),
            Control::Stop => job.stopped.cancel(),
        }
    } else if !matches!(action, Control::Stop) {
        return Ok(false);
    }
    if matches!(action, Control::Stop)
        && !state
            .revoked
            .iter()
            .any(|entry| entry.0 == owner && entry.1 == id)
    {
        if state.revoked.len() == 64 {
            state.revoked.pop_front();
        }
        state.revoked.push_back((owner, id));
    }
    Ok(true)
}

#[tauri::command]
pub(crate) async fn speech_play(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
    desk: State<'_, SpeechDesk>,
    request: Play,
    events: Channel<Event>,
) -> Result<Receipt> {
    main_only(&window)?;
    validate_id(&request.id)?;
    let voice = supported_voice(&request.voice)?;
    if !(0.75..=1.5).contains(&request.rate)
        || request.conversation_id.is_some() != request.message_id.is_some()
        || request.conversation_id.is_some_and(|id| id <= 0)
        || request.message_id.is_some_and(|id| id <= 0)
    {
        return Err(InferenceError::new(
            ErrorCode::InvalidConfig,
            "Invalid source or speech rate.",
        ));
    }
    kokoro_process::executable()?;
    let guard = desk.register("main", request.id, Cancellation::default())?;
    let engine = Arc::clone(&desktop.engine);
    tauri::async_runtime::spawn_blocking(move || {
        play(&engine, &guard, voice, request.rate, &events, || {
            match (request.conversation_id, request.message_id) {
                (Some(conversation), Some(message)) => {
                    engine.spoken_chat_answer(conversation, message)
                }
                _ => Ok(engine.speech_preview()),
            }
        })
    })
    .await
    .map_err(|_| unavailable())?
}

fn supported_voice(id: &str) -> Result<&'static agent_core::synthesis::Voice> {
    KOKORO_VOICES
        .iter()
        .map(|(voice, _)| voice)
        .find(|voice| voice.id == id)
        .ok_or_else(|| {
            InferenceError::new(
                ErrorCode::InvalidConfig,
                "Choose a supported voice in Speech settings.",
            )
        })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InterpreterPlay {
    id: String,
    turn_id: u64,
    voice: String,
}

#[tauri::command]
pub(crate) async fn interpreter_play(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
    desk: State<'_, SpeechDesk>,
    interpreter: State<'_, crate::interpreter::InterpreterDesk>,
    request: InterpreterPlay,
    events: Channel<Event>,
) -> Result<Receipt> {
    validate_id(&request.id)?;
    let voice = supported_voice(&request.voice)?;
    kokoro_process::executable()?;
    let engine = Arc::clone(&desktop.engine);
    let (guard, text) = interpreter.with_spoken_turn(
        &window,
        request.turn_id,
        voice.language,
        |result, remaining| {
            let text = engine.spoken_translation(&result.text, &result.receipt.labels)?;
            let stop = Cancellation::default().with_timeout(remaining);
            Ok((desk.register("interpreter", request.id, stop)?, text))
        },
    )?;
    tauri::async_runtime::spawn_blocking(move || {
        play(&engine, &guard, voice, 1.0, &events, || Ok(text))
    })
    .await
    .map_err(|_| unavailable())?
}

fn cached_assets(
    desk: &Desk,
    archive: std::fs::File,
    cancel: &Cancellation,
) -> Result<Arc<KokoroAssets>> {
    let mut cache = desk.assets.lock().map_err(|_| unavailable())?;
    if let Some(assets) = cache.as_ref() {
        return Ok(Arc::clone(assets));
    }
    let assets = Arc::new(KokoroAssets::prepare(archive, cancel)?);
    *cache = Some(Arc::clone(&assets));
    Ok(assets)
}

fn play(
    engine: &Engine,
    guard: &PlayGuard,
    voice: &agent_core::synthesis::Voice,
    rate: f32,
    events: &Channel<Event>,
    source: impl FnOnce() -> Result<SpokenText>,
) -> Result<Receipt> {
    let _worker = guard.desk.worker.lock().map_err(|_| unavailable())?;
    let job = &guard.job;
    let cancel = &job.stopped;
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    let text = source()?;
    send(events, Event::Preparing)?;
    let mut synthesis = engine.local_synthesis(text.source.clone(), cancel.clone());
    let result = (|| {
        let model = match engine.open_synthesis_model(cancel) {
            Ok(model) => model,
            Err(error) => {
                if matches!(error.code, ErrorCode::InvalidModel | ErrorCode::NoModel)
                    && let Ok(mut assets) = guard.desk.assets.lock()
                {
                    assets.take();
                }
                return Err(error);
            }
        };
        // Keep only sealed public model assets between requests. Each
        // operation still re-verifies its selected installed archive.
        let assets = cached_assets(&guard.desk, model.archive, cancel)?;
        let playback = RefCell::new(None::<Playback>);
        let last = Cell::new(Event::Preparing);
        let poll = || -> Result<Option<PlaybackStatus>> {
            let mut output = playback.borrow_mut();
            let Some(output) = output.as_mut() else {
                return Ok(None);
            };
            let paused = job.paused.load(Ordering::Acquire);
            let status = output.poll(cancel, paused)?;
            let actual = if paused && status.paused {
                Event::Paused
            } else if status.started {
                Event::Playing
            } else {
                Event::Preparing
            };
            if actual != last.get() {
                send(events, actual)?;
                last.set(actual);
            }
            Ok(Some(status))
        };
        let mut tick = || poll().map(|_| ());
        let mut provider = KokoroProcess::start(&assets, cancel, &mut tick)?;
        for segment in segments(text.text.value()) {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            let audio = synthesis.segment(
                &mut provider,
                speech_input(segment, &text, voice.language, voice.id, rate),
            )?;
            if playback.borrow().is_none() {
                *playback.borrow_mut() = Some(Playback::open(KOKORO_PCM, cancel.clone())?);
            }
            loop {
                if poll()?.is_some_and(|status| status.ready_for_segment) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            playback
                .borrow_mut()
                .as_mut()
                .ok_or_else(unavailable)?
                .enqueue(audio.pcm)?;
        }
        drop(provider);
        playback
            .borrow_mut()
            .as_mut()
            .ok_or_else(unavailable)?
            .finish()?;
        while !poll()?.is_some_and(|status| status.drained) {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    })();

    match result {
        Ok(()) => {
            send(events, Event::Completed)?;
            Ok(synthesis.finish(SessionState::Completed))
        }
        Err(error) if cancel.is_cancelled() || error.code == ErrorCode::Cancelled => {
            let _ = send(events, Event::Stopped);
            Ok(synthesis.finish(SessionState::Cancelled))
        }
        Err(error) => Err(error),
    }
}

fn send(events: &Channel<Event>, event: Event) -> Result<()> {
    events.send(event).map_err(|_| cancelled())
}

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[test]
    fn a_cloud_voice_session_is_named_as_why_other_speech_is_refused() {
        const REASON: &str = "A cloud voice session is using the microphone. Stop it first.";
        let desk = SpeechDesk::default();
        assert!(desk.cloud_free().is_ok());
        let cloud = desk.capture_cloud().unwrap();
        let playback = desk
            .register("main", "one".into(), Cancellation::default())
            .map(drop);
        for refused in [
            desk.capture().map(drop),
            desk.capture_cloud().map(drop),
            desk.cloud_free(),
            playback,
        ] {
            let error = refused.unwrap_err();
            assert_eq!(error.code, ErrorCode::Busy);
            assert_eq!(error.message, REASON);
        }
        drop(cloud);
        let local = desk.capture().unwrap();
        assert!(desk.cloud_free().is_ok());
        let error = desk.capture_cloud().map(drop).unwrap_err();
        assert_eq!(error.message, capture_busy().message);
        drop(local);
        assert!(desk.capture_cloud().is_ok());
    }

    #[test]
    fn capture_and_read_aloud_share_one_admission_slot() {
        let desk = SpeechDesk::default();
        let capture = desk.capture().unwrap();
        assert!(matches!(desk.capture(), Err(error) if error.code == ErrorCode::Busy));
        assert!(
            matches!(desk.register("main", "one".into(), Cancellation::default()), Err(error) if error.code == ErrorCode::Busy)
        );
        drop(capture);

        let playback = desk
            .register("main", "one".into(), Cancellation::default())
            .unwrap();
        assert!(matches!(desk.capture(), Err(error) if error.code == ErrorCode::Busy));
        drop(playback);
        assert!(desk.capture().is_ok());
    }
}
