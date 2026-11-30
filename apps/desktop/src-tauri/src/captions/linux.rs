use std::{
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError, TryRecvError, TrySendError},
    },
    time::{Duration, Instant},
};

use agent_core::{
    audio::{LiveAudioKind, WindowSpeech},
    capability::{Locality, Retention},
    inference::{Cancellation, ErrorCode, InferenceError, Result},
    translation::{Language, TranslationSelection},
};
use engine::{
    Engine,
    captions::{CaptionPreview, CaptionSegment, CaptionSource, MAX_SESSION, RETENTION, Transcript},
};
use gtk::{gdk, glib::translate::ToGlibPtr, prelude::*};
use serde::{Deserialize, Serialize};
use tauri::{Manager, State, WebviewWindow};

use super::{
    LABEL, error,
    translation::{self, CaptionTranslations},
    x11,
};
use crate::{
    caption_windows::{Window, Windows, ms},
    capture::pipewire::audio::{self, AudioFailure, Device},
    commands::Desktop,
    speech_output::{AudioCaptureGuard, SpeechDesk},
    speech_process::{self, WhisperSession},
};

const INDICATOR: Duration = Duration::from_millis(195);
pub(crate) const ARM_TIMEOUT: Duration = Duration::from_secs(2);
const PREVIEW_INTERVAL_MS: u64 = 800;

#[derive(Default)]
pub(crate) struct IndicatorHeartbeat(Mutex<Option<Instant>>);

impl IndicatorHeartbeat {
    pub(crate) fn marked(&self) -> bool {
        self.0
            .lock()
            .is_ok_and(|at| at.is_some_and(|at| at.elapsed() < INDICATOR))
    }

    pub(crate) fn mark(&self) {
        if let Ok(mut at) = self.0.lock() {
            *at = Some(Instant::now());
        }
    }
    pub(crate) fn renew_if_current(&self) -> bool {
        let Ok(mut stamp) = self.0.lock() else {
            return false;
        };
        let now = Instant::now();
        if stamp.is_some_and(|then| now - then >= INDICATOR) {
            return false;
        }
        *stamp = Some(now);
        true
    }
}

pub(crate) fn uses_native_x11(window: &gtk::ApplicationWindow) -> bool {
    gtk::prelude::WidgetExt::display(window).type_().name() == "GdkX11Display"
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
        && std::env::var("XDG_SESSION_TYPE").as_deref() != Ok("wayland")
}

pub(crate) fn indicator_window_uncovered(window: &WebviewWindow) -> bool {
    window.gtk_window().is_ok_and(|gtk| x11::uncovered(&gtk))
}

pub(crate) fn indicator_window_visible(window: &WebviewWindow) -> bool {
    window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(true)
}

#[derive(Clone, Default)]
pub(crate) struct CaptionsDesk(Arc<Desk>);

#[derive(Default)]
struct Desk {
    current: Mutex<Option<Session>>,
    #[cfg(test)]
    fixture_delay_ms: AtomicU64,
    #[cfg(test)]
    fixture_translation_delay_ms: AtomicU64,
    sequence: AtomicU64,
    x11: AtomicBool,
    can_pin: AtomicBool,
    unobscured: AtomicBool,
}

pub(super) struct Session {
    id: u64,
    source: CaptionSource,
    language: Option<String>,
    started: Instant,
    pub(super) phase: Phase,
    epoch: u32,
    run: Option<Arc<Run>>,
    transcript: Transcript,
    pub(super) translations: CaptionTranslations,
    receipt: Receipt,
    notice: Option<String>,
    expires: Option<Instant>,
}

struct Run {
    session_id: u64,
    session_start: Instant,
    source: CaptionSource,
    language: Option<String>,
    cancel: Cancellation,
    indicator: IndicatorHeartbeat,
    requested: Mutex<Option<Instant>>,
    started: Instant,
    captured: AtomicU64,
    waiting: AtomicU64,
    preview_interval: AtomicU64,
}

impl Run {
    fn new(
        session_id: u64,
        session_start: Instant,
        source: CaptionSource,
        language: Option<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            session_id,
            session_start,
            source,
            language,
            cancel: Cancellation::default(),
            indicator: IndicatorHeartbeat::default(),
            requested: Mutex::new(None),
            started: Instant::now(),
            captured: AtomicU64::new(0),
            waiting: AtomicU64::new(0),
            preview_interval: AtomicU64::new(PREVIEW_INTERVAL_MS),
        })
    }

    fn marked(&self) -> bool {
        self.indicator.marked()
    }

    fn cancel(&self) {
        if let Ok(mut requested) = self.requested.lock() {
            requested.get_or_insert_with(Instant::now);
        }
        self.cancel.cancel();
    }

    fn stop_latency(&self) -> Option<u64> {
        self.requested
            .lock()
            .ok()?
            .map(|at| elapsed_ms(at.elapsed()))
    }
}

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    Starting,
    Listening,
    Pausing,
    Paused,
    Stopping,
    Stopped,
}

impl Phase {
    pub(super) fn observing(self) -> bool {
        matches!(self, Self::Starting | Self::Listening)
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    source: LiveAudioKind,
    source_serial: String,
    source_name: Option<String>,
    provider: &'static str,
    locality: Locality,
    retention: Retention,
    duration_ms: u64,
    captured_ms: u64,
    processed_ms: u64,
    attempted_ms: u64,
    skipped_ms: u64,
    discarded_ms: u64,
    recognition_ms: u64,
    windows: u64,
    partial_updates: u64,
    partial_recognition_ms: u64,
    first_partial_ms: Option<u64>,
    interruptions: u32,
    ready_ms: Option<u64>,
    first_caption_ms: Option<u64>,
    last_finalization_ms: Option<u64>,
    capture_stop_ms: Option<u64>,
    cleanup_ms: Option<u64>,
}

impl Receipt {
    fn new(source: &CaptionSource) -> Self {
        Self {
            source: source.kind,
            source_serial: source.serial().to_string(),
            source_name: None,
            provider: "Whisper Base Multilingual",
            locality: Locality::OnDevice,
            retention: Retention::Session,
            duration_ms: 0,
            captured_ms: 0,
            processed_ms: 0,
            attempted_ms: 0,
            skipped_ms: 0,
            discarded_ms: 0,
            recognition_ms: 0,
            windows: 0,
            partial_updates: 0,
            partial_recognition_ms: 0,
            first_partial_ms: None,
            interruptions: 0,
            ready_ms: None,
            first_caption_ms: None,
            last_finalization_ms: None,
            capture_stop_ms: None,
            cleanup_ms: None,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Setup {
    graph: u32,
    devices: Vec<Device>,
    model_available: bool,
    can_background: bool,
    can_pin: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Start {
    graph: u32,
    kind: LiveAudioKind,
    device: String,
    language: Option<String>,
    translation: Option<TranslationSelection>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    phase: Phase,
    delayed: bool,
    segments: Vec<CaptionSegment>,
    provisional: Option<CaptionPreview>,
    notice: Option<String>,
    receipt: Receipt,
    retention_ms: Option<u64>,
    translation: translation::Snapshot,
}

pub(super) fn elapsed_ms(duration: Duration) -> u64 {
    duration.as_millis() as u64
}

fn ensure_window(window: &WebviewWindow) -> Result<()> {
    if window.label() != LABEL {
        return Err(error(
            ErrorCode::PolicyDenied,
            "Caption controls belong to the Live captions window.",
        ));
    }
    Ok(())
}

fn invalid() -> InferenceError {
    error(
        ErrorCode::InvalidConfig,
        "The caption session or selected source is unavailable.",
    )
}

fn indicator_lost() -> InferenceError {
    error(
        ErrorCode::PolicyDenied,
        "Listening ended because the caption indicator was unavailable.",
    )
}

pub(crate) fn capture_error(failure: AudioFailure) -> InferenceError {
    let (code, message) = match failure {
        AudioFailure::Unavailable => (
            ErrorCode::UnsupportedCapability,
            "PipeWire capture is unavailable. Check desktop audio access.",
        ),
        AudioFailure::Disconnected => (
            ErrorCode::WorkerStopped,
            "The selected audio device disconnected.",
        ),
        AudioFailure::RouteUnverified => (
            ErrorCode::PolicyDenied,
            "PipeWire could not verify the selected audio route.",
        ),
        AudioFailure::NoSamples => (
            ErrorCode::WorkerStopped,
            "The selected audio route delivered no audio. Check desktop permissions and device settings.",
        ),
        AudioFailure::Unsupported => (
            ErrorCode::UnsupportedCapability,
            "The selected device could not supply supported PCM audio.",
        ),
        AudioFailure::MissingSamples => (
            ErrorCode::WorkerStopped,
            "Audio delivery from the selected device was interrupted.",
        ),
        AudioFailure::Cancelled => (ErrorCode::Cancelled, "Listening ended."),
    };
    error(code, message)
}

impl CaptionsDesk {
    fn lock(&self) -> Result<MutexGuard<'_, Option<Session>>> {
        self.0.current.lock().map_err(|_| {
            error(
                ErrorCode::WorkerStopped,
                "Live captions stopped unexpectedly.",
            )
        })
    }

    pub(super) fn update(&self, id: u64, f: impl FnOnce(&mut Session)) {
        if let Ok(mut current) = self.lock()
            && let Some(session) = current.as_mut().filter(|session| session.id == id)
        {
            f(session);
        }
    }

    fn can_observe(&self, window: &WebviewWindow) -> bool {
        if !indicator_window_visible(window) {
            return false;
        }
        if self.0.x11.load(Ordering::Acquire) {
            return self.0.unobscured.load(Ordering::Acquire) && indicator_window_uncovered(window);
        }
        // Ordinary Wayland surfaces have no compositor visibility report.
        window.is_focused().unwrap_or(false)
    }

    fn lose_indicator(&self, reason: InferenceError) {
        if let Ok(mut current) = self.lock()
            && let Some(session) = current.as_mut().filter(|session| session.phase.observing())
        {
            session.end(reason.message);
        }
    }

    pub(crate) fn close(&self) {
        if let Ok(mut state) = self.lock()
            && let Some(mut session) = state.take()
        {
            session.translations.cancel();
            if let Some(run) = session.run {
                run.cancel();
            }
        }
    }
}

impl Session {
    fn end(&mut self, reason: String) {
        self.transcript.clear_preview();
        self.translations.cancel();
        self.notice = Some(reason);
        self.receipt.interruptions += 1;
        if let Some(run) = &self.run {
            self.phase = Phase::Stopping;
            run.cancel();
        } else {
            self.stop();
        }
    }

    fn current_receipt(&self) -> Receipt {
        let mut receipt = self.receipt.clone();
        if self.phase != Phase::Stopped {
            receipt.duration_ms = elapsed_ms(self.started.elapsed());
        }
        if let Some(run) = &self.run {
            receipt.captured_ms += ms(run.captured.load(Ordering::Relaxed));
        }
        receipt
    }

    fn stop(&mut self) {
        self.transcript.clear_preview();
        self.translations.cancel();
        self.phase = Phase::Stopped;
        self.receipt.duration_ms = elapsed_ms(self.started.elapsed());
        self.expires = Some(Instant::now() + RETENTION);
    }
}

pub(crate) fn observe_window(window: &WebviewWindow) -> tauri::Result<()> {
    let desk = window.state::<CaptionsDesk>().inner().clone();
    let gtk_window = window.gtk_window()?;
    let x11 = uses_native_x11(&gtk_window);
    desk.0.x11.store(x11, Ordering::Release);
    desk.0
        .can_pin
        .store(x11 && x11::supports_pin(&gtk_window), Ordering::Release);
    desk.0.unobscured.store(false, Ordering::Release);
    if x11 {
        gtk_window.add_events(gdk::EventMask::VISIBILITY_NOTIFY_MASK);
        let visibility_desk = desk.clone();
        gtk_window.connect_event(move |_, event| {
            if let Some(event) = event.downcast_ref::<gdk::EventVisibility>() {
                let visible = event.state() == gdk::VisibilityState::Unobscured;
                visibility_desk
                    .0
                    .unobscured
                    .store(visible, Ordering::Release);
                if !visible {
                    visibility_desk.lose_indicator(indicator_lost());
                }
            }
            gtk::glib::Propagation::Proceed
        });
    }
    let state_desk = desk.clone();
    gtk_window.connect_window_state_event(move |_, event| {
        if event
            .new_window_state()
            .intersects(gdk::WindowState::ICONIFIED | gdk::WindowState::WITHDRAWN)
        {
            state_desk.lose_indicator(indicator_lost());
        }
        gtk::glib::Propagation::Proceed
    });
    let event_desk = desk.clone();
    window.on_window_event(move |event| match event {
        tauri::WindowEvent::Focused(false) if !x11 => {
            event_desk.lose_indicator(error(
                ErrorCode::PolicyDenied,
                "Listening stopped because this window lost focus. Press Start to begin a new session.",
            ));
        }
        tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Destroyed => {
            event_desk.close()
        }
        _ => {}
    });
    gtk_window.connect_unmap(move |_| {
        desk.0.unobscured.store(false, Ordering::Release);
        desk.lose_indicator(indicator_lost());
    });
    Ok(())
}

fn x11_above(window: &gtk::ApplicationWindow) -> bool {
    let Some(surface) = window.window() else {
        return false;
    };
    let property = gdk::Atom::intern("_NET_WM_STATE");
    let atom_type = gdk::Atom::intern("ATOM");
    let Some((_, 32, atoms)) = gdk::property_get(&surface, &property, &atom_type, 0, 256, 0) else {
        return false;
    };
    // GTK may omit ABOVE from WindowState even after the WM acknowledges
    // it. On X11 the property returns an array of native-width GdkAtoms.
    let above = gdk::Atom::intern("_NET_WM_STATE_ABOVE");
    let above_bytes = (above.to_glib_none().0 as usize).to_ne_bytes();
    atoms
        .chunks_exact(above_bytes.len())
        .any(|atom| atom == above_bytes)
}

#[tauri::command]
pub(crate) async fn captions_setup(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
) -> Result<Setup> {
    ensure_window(&window)?;
    speech_process::executable()?;
    let desk = window.state::<CaptionsDesk>();
    let model_available = desktop.engine.speech_model_installed()?;
    let (graph, devices) = tauri::async_runtime::spawn_blocking(audio::inputs)
        .await
        .map_err(|_| capture_error(AudioFailure::Unavailable))?
        .map_err(capture_error)?;
    Ok(Setup {
        graph,
        devices,
        model_available,
        can_background: desk.0.x11.load(Ordering::Acquire),
        can_pin: desk.0.can_pin.load(Ordering::Acquire),
    })
}

#[tauri::command]
pub(crate) async fn captions_pin(window: WebviewWindow, pinned: bool) -> Result<bool> {
    ensure_window(&window)?;
    let desk = window.state::<CaptionsDesk>();
    if !desk.0.can_pin.load(Ordering::Acquire) {
        return Err(error(
            ErrorCode::UnsupportedCapability,
            "This display uses an ordinary caption window.",
        ));
    }
    let failed = || {
        error(
            ErrorCode::UnsupportedCapability,
            "The window manager did not confirm the pin request.",
        )
    };
    window.set_always_on_top(pinned).map_err(|_| failed())?;
    let deadline = Instant::now() + Duration::from_millis(600);
    loop {
        let pane = window.clone();
        let (send, receive) = tokio::sync::oneshot::channel();
        window
            .run_on_main_thread(move || {
                let _ = send.send(pane.gtk_window().is_ok_and(|gtk| x11_above(&gtk)));
            })
            .map_err(|_| failed())?;
        let above = receive.await.map_err(|_| failed())?;
        if above == pinned {
            return Ok(pinned);
        }
        if Instant::now() >= deadline {
            return Err(failed());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tauri::command]
pub(crate) fn captions_start(
    window: WebviewWindow,
    desk: State<'_, CaptionsDesk>,
    desktop: State<'_, Desktop>,
    request: Start,
) -> Result<u64> {
    ensure_window(&window)?;
    if !desk.can_observe(&window) {
        return Err(indicator_lost());
    }
    let serial = request.device.parse::<u64>().map_err(|_| invalid())?;
    if request.device.len() > 20
        || request.language.as_deref().is_some_and(|value| {
            !(2..=3).contains(&value.len()) || !value.bytes().all(|b| b.is_ascii_lowercase())
        })
    {
        return Err(invalid());
    }
    let mut translations = CaptionTranslations::default();
    match validate_translation(
        &desktop.engine,
        request.language.as_deref(),
        request.translation.as_ref(),
    ) {
        Ok(()) => translations.configure(request.translation),
        Err(error) => translations.reject(error),
    }
    let mut current = desk.lock()?;
    if current
        .as_ref()
        .is_some_and(|session| session.phase != Phase::Stopped)
    {
        return Err(error(
            ErrorCode::Busy,
            "Stop the existing caption session first.",
        ));
    }
    let audio = window.state::<SpeechDesk>().capture()?;
    let id = desk.0.sequence.fetch_add(1, Ordering::Relaxed) + 1;
    let started = Instant::now();
    let source = CaptionSource::new(request.kind, request.graph, serial);
    let run = Run::new(id, started, source.clone(), request.language.clone());
    *current = Some(Session {
        id,
        source: source.clone(),
        language: request.language.clone(),
        started,
        phase: Phase::Starting,
        epoch: 1,
        run: Some(Arc::clone(&run)),
        transcript: Transcript::default(),
        translations,
        receipt: Receipt::new(&source),
        notice: None,
        expires: None,
    });
    drop(current);
    watch_expiry(desk.inner().clone(), id);
    spawn(
        desk.inner().clone(),
        Arc::clone(&desktop.engine),
        audio,
        run,
    );
    Ok(id)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Control {
    Pause,
    Resume,
    Stop,
}

#[tauri::command]
pub(crate) fn captions_control(
    window: WebviewWindow,
    desk: State<'_, CaptionsDesk>,
    desktop: State<'_, Desktop>,
    id: u64,
    control: Control,
) -> Result<u32> {
    ensure_window(&window)?;
    let visible = desk.can_observe(&window);
    let mut current = desk.lock()?;
    let session = current
        .as_mut()
        .filter(|session| session.id == id)
        .ok_or_else(invalid)?;
    match control {
        Control::Pause if session.phase.observing() => {
            session.transcript.clear_preview();
            session.translations.cancel();
            session.phase = Phase::Pausing;
            session.receipt.interruptions += 1;
            session.run.as_ref().ok_or_else(invalid)?.cancel();
        }
        Control::Stop if session.phase != Phase::Stopped => {
            session.transcript.clear_preview();
            session.translations.cancel();
            if let Some(run) = &session.run {
                session.phase = Phase::Stopping;
                run.cancel();
            } else {
                session.stop();
            }
        }
        Control::Resume
            if session.phase == Phase::Paused && session.started.elapsed() < MAX_SESSION =>
        {
            if !visible {
                return Err(indicator_lost());
            }
            let audio = window.state::<SpeechDesk>().capture()?;
            let run = Run::new(
                id,
                session.started,
                session.source.clone(),
                session.language.clone(),
            );
            session.epoch += 1;
            session.phase = Phase::Starting;
            session.run = Some(Arc::clone(&run));
            spawn(
                desk.inner().clone(),
                Arc::clone(&desktop.engine),
                audio,
                run,
            );
        }
        _ => return Err(invalid()),
    }
    Ok(session.epoch)
}

#[tauri::command]
pub(crate) fn captions_update(
    window: WebviewWindow,
    desk: State<'_, CaptionsDesk>,
    id: u64,
    after: u64,
    epoch: u32,
    indicator: bool,
    translation_revision: Option<u64>,
) -> Result<Option<Snapshot>> {
    ensure_window(&window)?;
    let visible = desk.can_observe(&window);
    let mut current = desk.lock()?;
    if current.as_ref().is_some_and(|session| {
        session
            .expires
            .is_some_and(|expiry| Instant::now() >= expiry)
    }) {
        *current = None;
    }
    let Some(session) = current.as_mut().filter(|session| session.id == id) else {
        return Ok(None);
    };
    if session.phase.observing()
        && let Some(run) = &session.run
    {
        if !visible || (epoch == session.epoch && !indicator && run.marked()) {
            session.end(indicator_lost().message);
        } else if epoch == session.epoch && indicator {
            run.indicator.mark();
        }
    }

    Ok(Some(Snapshot {
        phase: session.phase,
        delayed: session
            .run
            .as_ref()
            .is_some_and(|run| run.waiting.load(Ordering::Relaxed) > 0),
        segments: session
            .transcript
            .segments()
            .iter()
            .filter(|segment| segment.id > after)
            .cloned()
            .collect(),
        provisional: session.transcript.provisional().cloned(),
        notice: session.notice.clone(),
        translation: session.translations.snapshot(translation_revision),
        receipt: session.current_receipt(),
        retention_ms: session
            .expires
            .map(|expires| elapsed_ms(expires.saturating_duration_since(Instant::now()))),
    }))
}

fn validate_translation(
    engine: &Engine,
    language: Option<&str>,
    selection: Option<&TranslationSelection>,
) -> Result<()> {
    if let Some(selection) = selection {
        let source = language
            .map(|code| Language::find(code).ok_or_else(engine::translation::unsupported))
            .transpose()?;
        let (_, target) = engine.translation_direction(source, selection)?;
        if source == Some(target) {
            return Err(engine::translation::unsupported());
        }
    }
    Ok(())
}

#[tauri::command]
pub(crate) fn captions_translation(
    window: WebviewWindow,
    desk: State<'_, CaptionsDesk>,
    desktop: State<'_, Desktop>,
    id: u64,
    selection: Option<TranslationSelection>,
) -> Result<()> {
    ensure_window(&window)?;
    let mut state = desk.lock()?;
    let session = state
        .as_mut()
        .filter(|session| session.id == id)
        .ok_or_else(invalid)?;
    validate_translation(
        &desktop.engine,
        session.language.as_deref(),
        selection.as_ref(),
    )?;
    session.translations.configure(selection);
    Ok(())
}

fn watch_expiry(desk: CaptionsDesk, id: u64) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let Ok(mut current) = desk.lock() else { break };
            let Some(session) = current.as_mut().filter(|session| session.id == id) else {
                break;
            };
            if session
                .expires
                .is_some_and(|expires| Instant::now() >= expires)
            {
                *current = None;
                break;
            }
            if !matches!(session.phase, Phase::Stopped | Phase::Stopping)
                && session.started.elapsed() >= MAX_SESSION
            {
                session.end("The 30-minute caption limit was reached.".to_owned());
            }
        }
    });
}

fn spawn(desk: CaptionsDesk, engine: Arc<Engine>, audio: AudioCaptureGuard, run: Arc<Run>) {
    tauri::async_runtime::spawn_blocking(move || {
        let id = run.session_id;
        let result = run_caption(&desk, &engine, &run);
        drop(audio);
        #[cfg(test)]
        if std::env::var_os("AGENT_CAPTION_FIXTURE_METRICS").is_some() {
            eprintln!(
                "caption cleanup: id={id} requested_ms={:?}",
                run.stop_latency()
            );
        }
        desk.update(id, |session| {
            session.run = None;
            session.receipt.captured_ms += ms(run.captured.load(Ordering::Relaxed));
            session.receipt.cleanup_ms = run.stop_latency();
            match session.phase {
                Phase::Pausing => session.phase = Phase::Paused,
                Phase::Stopping => session.stop(),
                _ => {
                    if let Err(failure) = result {
                        session.notice = Some(if session.started.elapsed() >= MAX_SESSION {
                            "The 30-minute caption limit was reached.".to_owned()
                        } else {
                            failure.message
                        });
                        session.receipt.interruptions += 1;
                    }
                    session.stop();
                }
            }
        });
    });
}

fn run_caption(desk: &CaptionsDesk, engine: &Arc<Engine>, run: &Run) -> Result<()> {
    let id = run.session_id;
    let started = run.session_start;
    while !run.marked() {
        if run.cancel.is_cancelled() || run.started.elapsed() >= ARM_TIMEOUT {
            return Err(indicator_lost());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let remaining = MAX_SESSION.saturating_sub(started.elapsed());
    let lease = engine.authorize_captions(run.source.clone(), remaining, run.cancel.clone())?;
    let file = engine.open_caption_model(&lease)?;
    let mut worker = WhisperSession::open_live(&file, run.language.as_deref(), &run.cancel)?;
    let live = || !run.cancel.is_cancelled() && run.marked() && lease.is_live();

    let (send, receive) = mpsc::sync_channel::<Window>(1);
    let latest_preview = Mutex::new(None::<Window>);
    // A close watermark prevents a slow preview from publishing after the
    // capture thread has already queued or dropped its final window.
    let closed_window = AtomicU64::new(0);
    std::thread::scope(|scope| {
        let capture = scope.spawn(|| {
            let mut windowing = None;
            let capture_end = audio::capture_live(
                lease.source().kind,
                lease.source().graph(),
                lease.source().serial(),
                &live,
                |device, samples| {
                    run.captured
                        .fetch_add(samples.len() as u64, Ordering::Relaxed);
                    let windows = windowing.get_or_insert_with(|| {
                        desk.update(id, |session| {
                            if session.phase == Phase::Starting {
                                session.phase = Phase::Listening;
                                session.receipt.source_name = Some(device.name.clone());
                                session.receipt.ready_ms = Some(elapsed_ms(run.started.elapsed()));
                            }
                        });
                        let offset =
                            elapsed_ms(started.elapsed()).saturating_sub(ms(samples.len() as u64));
                        Windows::new(device.kind, offset, run.language.is_none())
                    });
                    windows.push(
                        samples,
                        run.preview_interval.load(Ordering::Relaxed),
                        |window| {
                            if !window.finalized {
                                if run.waiting.load(Ordering::Relaxed) == 0
                                    && let Ok(mut latest) = latest_preview.try_lock()
                                {
                                    *latest = Some(window);
                                }
                                return;
                            }
                            closed_window.store(window.offset_ms + 1, Ordering::Release);
                            let unique_ms = window.duration_ms - window.overlap_ms;
                            run.waiting.fetch_add(1, Ordering::Relaxed);
                            if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) =
                                send.try_send(window)
                            {
                                run.waiting.fetch_sub(1, Ordering::Relaxed);
                                desk.update(id, |session| session.receipt.skipped_ms += unique_ms);
                            }
                        },
                    );
                },
            );
            // The PipeWire handle and its callback buffers have already dropped.
            #[cfg(test)]
            if std::env::var_os("AGENT_CAPTION_FIXTURE_METRICS").is_some() {
                eprintln!(
                    "caption capture stopped: id={id} requested_ms={:?} result={capture_end:?}",
                    run.stop_latency()
                );
            }
            desk.update(id, |session| {
                session.receipt.capture_stop_ms = run.stop_latency();
                session.receipt.discarded_ms +=
                    windowing.as_ref().map_or(0, Windows::unfinished_ms);
            });
            run.cancel.cancel();
            capture_end
        });

        let result = loop {
            if !live() {
                break Ok(());
            }
            let window = match receive.try_recv() {
                Ok(window) => window,
                Err(TryRecvError::Disconnected) => break Ok(()),
                Err(TryRecvError::Empty) => {
                    let pending = latest_preview
                        .lock()
                        .ok()
                        .and_then(|mut latest| latest.take());
                    if let Some(window) = pending {
                        window
                    } else {
                        match receive.recv_timeout(Duration::from_millis(15)) {
                            Ok(window) => window,
                            Err(RecvTimeoutError::Timeout) => continue,
                            Err(RecvTimeoutError::Disconnected) => break Ok(()),
                        }
                    }
                }
            };
            if window.finalized {
                run.waiting.fetch_sub(1, Ordering::Relaxed);
            } else if run.waiting.load(Ordering::Relaxed) > 0
                || closed_window.load(Ordering::Acquire) > window.offset_ms
            {
                continue;
            }
            if !live() {
                if window.finalized {
                    desk.update(id, |session| {
                        session.receipt.discarded_ms += window.duration_ms - window.overlap_ms
                    });
                }
                break Ok(());
            }
            #[cfg(test)]
            {
                let delay = Duration::from_millis(desk.0.fixture_delay_ms.load(Ordering::Relaxed));
                let delayed_since = Instant::now();
                while delayed_since.elapsed() < delay && live() {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            let Window {
                audio,
                offset_ms,
                speech_start_ms,
                speech_end_ms,
                overlap_ms,
                duration_ms,
                finalized,
                submitted,
            } = window;
            let mut elapsed = None;
            let recognized = engine.recognize_caption_window(&lease, audio, |audio, cancel| {
                let decode = Instant::now();
                let response = worker.recognize(audio, cancel, !finalized);
                elapsed = Some(elapsed_ms(decode.elapsed()));
                response
            });
            if !finalized {
                #[cfg(test)]
                if std::env::var_os("AGENT_CAPTION_FIXTURE_METRICS").is_some() {
                    eprintln!(
                        "caption preview request: id={id} audio_ms={duration_ms} decode_ms={elapsed:?} reply_segments={:?}",
                        recognized
                            .as_ref()
                            .ok()
                            .and_then(|result| result.as_ref())
                            .map(|reply| reply.segments.len())
                    );
                }
                if let Some(elapsed) = elapsed {
                    let interval = (elapsed * 2 + 120).clamp(PREVIEW_INTERVAL_MS, 2_400);
                    let previous = run.preview_interval.load(Ordering::Relaxed);
                    run.preview_interval
                        .store((interval + previous) / 2, Ordering::Relaxed);
                    desk.update(id, |session| {
                        session.receipt.partial_recognition_ms += elapsed
                    });
                } else if recognized
                    .as_ref()
                    .is_err_and(|failure| failure.code == ErrorCode::Busy)
                {
                    run.preview_interval.fetch_max(1_600, Ordering::Relaxed);
                }
                // Recheck in the session lock before publishing.
                match recognized {
                    Ok(Some(result)) => publish(
                        desk,
                        engine,
                        run,
                        result,
                        CaptionWindow {
                            offset_ms,
                            duration_ms,
                            overlap_ms,
                            speech_start_ms,
                            speech_end_ms,
                            submitted,
                        },
                        Some(&closed_window),
                    ),
                    Ok(None)
                    | Err(InferenceError {
                        code: ErrorCode::Busy | ErrorCode::Cancelled,
                        ..
                    }) => {}
                    Err(error) => break Err(error),
                }
                continue;
            }
            desk.update(id, |session| {
                if let Some(elapsed) = elapsed {
                    session.receipt.attempted_ms += duration_ms;
                    session.receipt.recognition_ms += elapsed;
                }
                if matches!(recognized, Ok(Some(_))) {
                    session.receipt.processed_ms += duration_ms;
                    session.receipt.windows += 1;
                }
                if !session.phase.observing() || !live() {
                    session.receipt.discarded_ms += duration_ms - overlap_ms;
                } else if recognized
                    .as_ref()
                    .is_err_and(|error| error.code == ErrorCode::Busy)
                {
                    session.receipt.skipped_ms += duration_ms - overlap_ms;
                }
            });
            match recognized {
                Ok(Some(result)) => publish(
                    desk,
                    engine,
                    run,
                    result,
                    CaptionWindow {
                        offset_ms,
                        duration_ms,
                        overlap_ms,
                        speech_start_ms,
                        speech_end_ms,
                        submitted,
                    },
                    None,
                ),
                Ok(None)
                | Err(InferenceError {
                    code: ErrorCode::Busy | ErrorCode::Cancelled,
                    ..
                }) => {
                    desk.update(id, |session| session.transcript.clear_preview());
                }
                Err(error) => break Err(error),
            }
        };
        drop(worker);
        run.cancel.cancel();
        let capture_result = capture.join().unwrap_or(Err(AudioFailure::Unavailable));
        for window in receive.try_iter() {
            desk.update(id, |session| {
                session.receipt.discarded_ms += window.duration_ms - window.overlap_ms
            });
        }
        result?;
        match capture_result {
            Ok(()) | Err(AudioFailure::Cancelled) => Err(indicator_lost()),
            Err(error) => Err(capture_error(error)),
        }
    })
}

struct CaptionWindow {
    offset_ms: u64,
    duration_ms: u64,
    overlap_ms: u64,
    speech_start_ms: u64,
    speech_end_ms: u64,
    submitted: Instant,
}

fn publish(
    desk: &CaptionsDesk,
    engine: &Arc<Engine>,
    run: &Run,
    result: WindowSpeech,
    window: CaptionWindow,
    preview_watermark: Option<&AtomicU64>,
) {
    desk.update(run.session_id, |session| {
        if !session.phase.observing() || run.cancel.is_cancelled() || !run.marked()
            || preview_watermark.is_some_and(|closed| closed.load(Ordering::Acquire) > window.offset_ms)
        {
            return;
        }
        let CaptionWindow {offset_ms, duration_ms, overlap_ms, speech_start_ms, speech_end_ms, submitted} = window;
        let before = session.transcript.provisional().cloned();
        let mut new = 0;
        let mut schedule = false;
        let mut accept = |segment: &CaptionSegment| {
            new += 1;
            schedule |= session.translations.submit(segment);
        };
        if preview_watermark.is_some() {
            session.transcript.preview(offset_ms, duration_ms, overlap_ms, result, session.source.kind).for_each(&mut accept);
        } else {
            session.transcript.append(offset_ms, duration_ms, overlap_ms, result, session.source.kind).for_each(&mut accept);
        }
        if schedule {
            translation::spawn(desk.clone(), Arc::clone(engine), run.session_id);
        }
        let elapsed = elapsed_ms(run.session_start.elapsed());
        if let Some(provisional) = session.transcript.provisional()
            && before.as_ref() != Some(provisional)
        {
            session.receipt.partial_updates += 1;
            session.receipt.first_partial_ms.get_or_insert(elapsed);
            #[cfg(test)]
            if std::env::var_os("AGENT_CAPTION_FIXTURE_METRICS").is_some() {
                eprintln!("caption partial: id={} at_ms={elapsed} onset_to_preview_ms={} decode_queue_ms={} language={}",
                    run.session_id, elapsed.saturating_sub(speech_start_ms), elapsed_ms(submitted.elapsed()), provisional.language);
            }
        }
        if new > 0 {
            session.receipt.first_caption_ms.get_or_insert(elapsed);
            session.receipt.last_finalization_ms = Some(elapsed.saturating_sub(speech_end_ms));
        }
        #[cfg(test)]
        if preview_watermark.is_none() && std::env::var_os("AGENT_CAPTION_FIXTURE_METRICS").is_some() {
            eprintln!("caption window: audio_ms={duration_ms} end_to_final_ms={} queued_and_decode_ms={} segments={new}",
                elapsed.saturating_sub(speech_end_ms), elapsed_ms(submitted.elapsed()));
        }
        let _ = (speech_start_ms, submitted);
    });
}

#[cfg(test)]
impl CaptionsDesk {
    pub(crate) fn fixture_delay(&self, milliseconds: u64) {
        self.0
            .fixture_delay_ms
            .store(milliseconds, Ordering::Relaxed);
    }

    pub(crate) fn fixture_translation_delay(&self, milliseconds: u64) {
        self.0
            .fixture_translation_delay_ms
            .store(milliseconds, Ordering::Relaxed);
    }

    pub(super) fn translation_delay(&self) -> u64 {
        self.0.fixture_translation_delay_ms.load(Ordering::Relaxed)
    }

    pub(crate) fn fixture_stats(&self) -> serde_json::Value {
        self.lock()
            .unwrap()
            .as_ref()
            .map_or(serde_json::Value::Null, |session| {
                serde_json::json!({
                    "phase": session.phase,
                    "receipt": session.current_receipt(),
                    "segments": session.transcript.segments().len(),
                    "transcript": session.transcript.segments(),
                    "provisional": session.transcript.provisional(),
                    "translation": session.translations.snapshot(None),
                    "waiting": session.run.as_ref().map(|run| run.waiting.load(Ordering::Relaxed)),
                })
            })
    }
}
