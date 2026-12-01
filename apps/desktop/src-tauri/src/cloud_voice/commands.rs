//! The main-window commands of cloud voice: the saved settings, the key, the
//! consent and at most one running session. The audio itself is carried by the
//! parent bridge.
//!
//! A session needs three things in turn: a proposal made from the saved
//! settings, an answer to a native question that shows its disclosure, and a
//! start within a short time of that answer. Nothing here starts a session on
//! its own, keeps one across a restart or turns to local voice.
//!
//! The key is typed into a native dialog. No command takes or returns it. The
//! reply text is held in memory while its session runs and is never saved.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use agent_core::inference::{ErrorCode, InferenceError, Result};
use engine::{
    Engine,
    credentials::{CredentialStatus, Secret},
    live::{
        UserGesture,
        cloud::{
            CloudVoiceConfig, CloudVoiceDestination, CloudVoiceDisclosure, CloudVoiceError,
            CloudVoiceEvent, CloudVoiceGrant, CloudVoiceKeyError, CloudVoicePhase,
            CloudVoiceProposal, CloudVoiceReceipt, CloudVoiceSession, CloudVoiceStop,
        },
    },
};
use gtk::{gdk, prelude::*};
use rfd::{AsyncMessageDialog, MessageButtons, MessageDialogResult};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State, WebviewWindow};
use zeroize::Zeroizing;

use super::Microphone;
use crate::{
    captions::linux::{
        IndicatorHeartbeat, indicator_window_uncovered, indicator_window_visible, uses_native_x11,
    },
    commands::Desktop,
    live_voice::{INDICATOR_LOST, RevocationSource, VoiceDesk, focused, window_loss},
    speech_output::{AudioCaptureGuard, SpeechDesk},
};

/// How long an accepted question may wait for the start that uses it.
const GRANT_LIFE: Duration = Duration::from_secs(30);
/// How long the window has to take the focus back after a native question, and
/// how long it must then keep it.
const REFOCUS: Duration = Duration::from_secs(2);
const SETTLED: Duration = Duration::from_millis(200);
const MAX_URL: usize = 2048;
/// The most reply text held for the window.
const MAX_REPLY: usize = 32 * 1024;

#[derive(Default)]
pub(crate) struct CloudDesk {
    current: Mutex<Option<Arc<Run>>>,
    consent: Mutex<Consent>,
    /// Held while a native dialog or a start is in progress.
    prompt: tokio::sync::Mutex<()>,
    x11: AtomicBool,
    unobscured: AtomicBool,
}

/// What a session was allowed for, from its disclosure.
struct Terms {
    host: String,
    model: String,
    cap: Duration,
}

impl Terms {
    fn of(disclosure: &CloudVoiceDisclosure) -> Self {
        Self {
            host: disclosure.host.clone(),
            model: disclosure.model.clone(),
            cap: Duration::from_secs(disclosure.cap_seconds),
        }
    }
}

/// The one consent in progress. It lives in memory only.
#[derive(Default)]
struct Consent {
    sequence: u64,
    stage: Stage,
}

#[derive(Default)]
enum Stage {
    #[default]
    Empty,
    Proposed(u64, Box<CloudVoiceProposal>),
    /// The native question is open.
    Asking(u64, Box<Terms>),
    Approved(u64, Box<(CloudVoiceGrant, Terms, Instant)>),
}

fn withdrawn() -> InferenceError {
    InferenceError::new(
        ErrorCode::PolicyDenied,
        "This approval is no longer valid. Review the session again.",
    )
}

impl Consent {
    fn propose(&mut self, proposal: CloudVoiceProposal) -> u64 {
        self.sequence += 1;
        self.stage = Stage::Proposed(self.sequence, Box::new(proposal));
        self.sequence
    }

    /// Take the proposal to ask the person about it. It is asked about once.
    fn review(&mut self, id: u64) -> Result<CloudVoiceProposal> {
        match std::mem::take(&mut self.stage) {
            Stage::Proposed(held, proposal) if held == id => {
                self.stage = Stage::Asking(id, Box::new(Terms::of(proposal.disclosure())));
                Ok(*proposal)
            }
            other => {
                self.stage = other;
                Err(withdrawn())
            }
        }
    }

    /// Keep the grant for an accepted question, unless it was withdrawn while
    /// it was open.
    fn approve(&mut self, id: u64, grant: CloudVoiceGrant, now: Instant) -> Result<()> {
        match std::mem::take(&mut self.stage) {
            Stage::Asking(held, terms) if held == id => {
                self.stage = Stage::Approved(id, Box::new((grant, *terms, now)));
                Ok(())
            }
            other => {
                self.stage = other;
                Err(withdrawn())
            }
        }
    }

    /// The grant for one start. It is gone afterwards, used or expired.
    fn take(&mut self, id: u64, now: Instant) -> Result<(CloudVoiceGrant, Terms)> {
        match std::mem::take(&mut self.stage) {
            Stage::Approved(held, approved) if held == id => {
                let (grant, terms, at) = *approved;
                if now.saturating_duration_since(at) >= GRANT_LIFE {
                    return Err(withdrawn());
                }
                Ok((grant, terms))
            }
            other => {
                self.stage = other;
                Err(withdrawn())
            }
        }
    }

    fn discard(&mut self, id: u64) {
        if matches!(&self.stage,
            Stage::Proposed(held, _) | Stage::Asking(held, _) | Stage::Approved(held, _)
                if *held == id)
        {
            self.stage = Stage::Empty;
        }
    }

    fn clear(&mut self) {
        self.stage = Stage::Empty;
    }
}

struct Run {
    session: CloudVoiceSession,
    terms: Terms,
    indicator: IndicatorHeartbeat,
    /// The indicator has been confirmed at least once.
    shown: AtomicBool,
    /// A renewal question is open: nothing is read from the microphone.
    renewing: AtomicBool,
    view: Mutex<View>,
}

/// What the window may see of one session. All of it stays in memory.
#[derive(Default)]
struct View {
    connected: bool,
    reply: Option<Reply>,
    notice: Option<String>,
    receipt: Option<Box<CloudVoiceReceipt>>,
    finished: bool,
}

struct Reply {
    generation: u64,
    text: Zeroizing<String>,
    interrupted: bool,
}

impl View {
    fn observe(&mut self, event: CloudVoiceEvent) {
        match event {
            CloudVoiceEvent::Connected => self.connected = true,
            CloudVoiceEvent::Text { generation, text } => {
                if self
                    .reply
                    .as_ref()
                    .is_none_or(|reply| reply.generation != generation)
                {
                    self.reply = Some(Reply {
                        generation,
                        // Never reallocates, so no uncleared copy is left.
                        text: Zeroizing::new(String::with_capacity(MAX_REPLY)),
                        interrupted: false,
                    });
                }
                if let Some(reply) = &mut self.reply {
                    let mut end = text.len().min(MAX_REPLY - reply.text.len());
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    // Once something is cut, nothing later is joined to it.
                    if reply.text.len() + 4 <= MAX_REPLY {
                        reply.text.push_str(&text[..end]);
                    }
                }
            }
            CloudVoiceEvent::Interrupted { generation } => {
                if let Some(reply) = &mut self.reply
                    && reply.generation == generation
                {
                    reply.interrupted = true;
                }
            }
            CloudVoiceEvent::Closed(receipt) => self.receipt = Some(receipt),
            // Played by the bridge.
            CloudVoiceEvent::Audio { .. } | CloudVoiceEvent::ResponseFinished { .. } => {}
        }
    }

    /// The session is over: the reply goes, the receipt and one message stay.
    fn finish(&mut self, receipt: Option<CloudVoiceReceipt>, failure: Option<InferenceError>) {
        if self.receipt.is_none() {
            self.receipt = receipt.map(Box::new);
        }
        self.reply = None;
        if self.notice.is_none() {
            let (stop, error) = self
                .receipt
                .as_ref()
                .map_or((CloudVoiceStop::Cancelled, None), |receipt| {
                    (receipt.stop_reason, receipt.error)
                });
            self.notice = ending(
                stop,
                error,
                failure.as_ref().map(|failure| failure.message.as_str()),
            );
        }
        self.finished = true;
    }
}

/// The one message an ended session shows. All of them are the application's
/// own.
fn ending(
    stop: CloudVoiceStop,
    error: Option<CloudVoiceError>,
    local: Option<&str>,
) -> Option<String> {
    use CloudVoiceStop as Stop;
    if stop == Stop::UserStopped {
        return None;
    }
    if let Some(message) = error.map(CloudVoiceError::message).or(local) {
        return Some(message.to_owned());
    }
    Some(
        match stop {
            Stop::LeaseCap => "The session's time ran out. Start again to continue.",
            Stop::IdleTimeout => "No speech for two minutes, so the session ended.",
            Stop::Revoked => "Microphone access was revoked.",
            Stop::SourceEnded => "The selected microphone disconnected.",
            Stop::ProviderClosed => "The server ended the session.",
            Stop::UserStopped | Stop::Cancelled | Stop::Error | Stop::NotOpened => {
                "Cloud voice ended."
            }
        }
        .to_owned(),
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Text {
    text: String,
    interrupted: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    id: u64,
    /// Always `cloud`.
    processing: &'static str,
    phase: CloudVoicePhase,
    /// Microphone audio is being sent now.
    sending: bool,
    paused: bool,
    connected: bool,
    remaining_ms: u64,
    host: String,
    model: String,
    reply: Option<Text>,
    notice: Option<String>,
    receipt: Option<CloudVoiceReceipt>,
}

impl Run {
    fn new(session: CloudVoiceSession, terms: Terms) -> Self {
        Self {
            session,
            terms,
            indicator: IndicatorHeartbeat::default(),
            shown: AtomicBool::new(false),
            renewing: AtomicBool::new(false),
            view: Mutex::new(View::default()),
        }
    }

    fn view(&self) -> MutexGuard<'_, View> {
        self.view.lock().expect("cloud voice view")
    }

    fn paused(&self) -> bool {
        self.renewing.load(Ordering::Acquire)
    }

    /// Revoke because the indicator cannot be relied on. Only the call that
    /// ends the session sets the message.
    fn lose(&self, source: RevocationSource) {
        let mut view = self.view();
        if self.session.control().revoke() {
            view.notice = Some(INDICATOR_LOST.to_owned());
            eprintln!("Cloud voice session revoked: {}", serde_json::json!(source));
        }
    }

    fn snapshot(&self) -> Snapshot {
        let status = self.session.status();
        let view = self.view();
        let paused = self.paused() && !view.finished;
        Snapshot {
            id: status.id,
            processing: status.processing,
            phase: if view.finished {
                CloudVoicePhase::Stopped
            } else {
                status.phase
            },
            sending: status.sending && !paused && !view.finished,
            paused,
            connected: view.connected,
            remaining_ms: if view.finished {
                0
            } else {
                status.remaining_ms
            },
            host: self.terms.host.clone(),
            model: self.terms.model.clone(),
            reply: view.reply.as_ref().map(|reply| Text {
                text: reply.text.to_string(),
                interrupted: reply.interrupted,
            }),
            notice: view.notice.clone(),
            receipt: view.receipt.as_deref().filter(|_| view.finished).cloned(),
        }
    }
}

/// Carry one session to its end on a thread that may block.
fn run_session(run: &Run, microphone: Microphone, capture: AudioCaptureGuard) {
    let failure = catch_unwind(AssertUnwindSafe(|| {
        super::run(
            &run.session,
            microphone,
            capture,
            &run.indicator,
            &|| run.paused(),
            |event| run.view().observe(event),
        )
    }))
    .unwrap_or_else(|_| {
        run.session.control().cancel();
        Some(InferenceError::new(
            ErrorCode::WorkerStopped,
            "Cloud voice stopped unexpectedly.",
        ))
    });
    let receipt = run.session.receipt();
    run.view().finish(receipt, failure);
}

/// Open while the renewal question is. It pauses the microphone, and excuses
/// the focus and cover that the question itself takes from the window.
struct Renewal<'a>(&'a Run);

impl<'a> Renewal<'a> {
    fn begin(run: &'a Run) -> Self {
        run.renewing.store(true, Ordering::Release);
        Self(run)
    }
}

impl Drop for Renewal<'_> {
    fn drop(&mut self) {
        self.0.renewing.store(false, Ordering::Release);
    }
}

/// What one report from the window's indicator does.
#[derive(Debug, PartialEq, Eq)]
enum Beat {
    Renew,
    Lose(RevocationSource),
    /// The indicator has not appeared yet. The bridge limits how long that may
    /// take.
    Wait,
}

fn beat(shown: bool, loss: Option<RevocationSource>, indicator: bool) -> Beat {
    match loss {
        None if indicator => Beat::Renew,
        _ if shown => Beat::Lose(loss.unwrap_or(RevocationSource::IndicatorUnavailable)),
        _ => Beat::Wait,
    }
}

impl CloudDesk {
    fn current(&self) -> MutexGuard<'_, Option<Arc<Run>>> {
        self.current.lock().expect("cloud voice desktop owner")
    }

    fn consent(&self) -> MutexGuard<'_, Consent> {
        self.consent.lock().expect("cloud voice consent")
    }

    fn set(&self, run: Arc<Run>) {
        *self.current() = Some(run);
    }

    /// The current session, while it has not finished.
    fn running(&self) -> Option<Arc<Run>> {
        self.current()
            .as_ref()
            .filter(|run| !run.view().finished)
            .cloned()
    }

    /// Whether a cloud voice session has not yet finished.
    pub(crate) fn is_active(&self) -> bool {
        self.running().is_some()
    }

    fn find(&self, id: u64) -> Option<Arc<Run>> {
        self.current()
            .as_ref()
            .filter(|run| run.session.id() == id)
            .cloned()
    }

    /// The main window can no longer be relied on to show the indicator.
    pub(crate) fn window_lost(&self, source: RevocationSource) {
        if let Some(run) = self.running()
            && !(run.paused() && source == RevocationSource::WindowUnfocused)
        {
            run.lose(source);
        }
    }

    /// Something else is drawn over the window.
    fn covered(&self) {
        if let Some(run) = self.running()
            && !run.paused()
        {
            run.lose(RevocationSource::WindowHidden);
        }
    }

    fn control(&self, id: u64, control: Control) {
        if let Some(run) = self.find(id) {
            match control {
                Control::Stop => {
                    run.session.stop();
                }
                Control::Interrupt => {
                    run.session.interrupt();
                }
            }
        }
    }

    /// Why the window cannot show the indicator now.
    fn indicator_loss(&self, window: &WebviewWindow, renewing: bool) -> Option<RevocationSource> {
        if renewing {
            return (!indicator_window_visible(window)).then_some(RevocationSource::WindowHidden);
        }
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
}

/// Watch the main window being covered or unmapped, as local voice does.
pub(crate) fn observe_window(window: &WebviewWindow) -> tauri::Result<()> {
    let gtk = window.gtk_window()?;
    let desk = window.state::<CloudDesk>();
    let x11 = uses_native_x11(&gtk);
    desk.x11.store(x11, Ordering::Release);
    if x11 {
        gtk.add_events(gdk::EventMask::VISIBILITY_NOTIFY_MASK);
        let app = window.app_handle().clone();
        gtk.connect_event(move |_, event| {
            if let Some(event) = event.downcast_ref::<gdk::EventVisibility>() {
                let desk = app.state::<CloudDesk>();
                let visible = event.state() == gdk::VisibilityState::Unobscured;
                desk.unobscured.store(visible, Ordering::Release);
                if !visible {
                    desk.covered();
                }
            }
            gtk::glib::Propagation::Proceed
        });
    }
    let app = window.app_handle().clone();
    gtk.connect_unmap(move |_| {
        let desk = app.state::<CloudDesk>();
        desk.unobscured.store(false, Ordering::Release);
        desk.window_lost(RevocationSource::WindowHidden);
    });
    Ok(())
}

fn main_window(label: &str) -> Result<()> {
    if label != "main" {
        return Err(InferenceError::new(
            ErrorCode::PolicyDenied,
            "Cloud voice controls belong to the main window.",
        ));
    }
    Ok(())
}

fn require_focus(window: &WebviewWindow) -> Result<()> {
    if !focused(window) {
        return Err(InferenceError::new(
            ErrorCode::PolicyDenied,
            "Keep this window visible to use the microphone.",
        ));
    }
    Ok(())
}

/// Whether the window takes the focus back and keeps it.
async fn refocused(window: &WebviewWindow) -> bool {
    let began = Instant::now();
    let mut since = None;
    while began.elapsed() < REFOCUS + SETTLED {
        if focused(window) {
            if since.get_or_insert_with(Instant::now).elapsed() >= SETTLED {
                return true;
            }
        } else {
            since = None;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// Text for a message dialog, whose body GTK reads as a format string.
fn plain(text: &str) -> String {
    text.replace('%', "%%")
}

/// A native question. Only choosing `yes` answers it so.
async fn ask(window: &WebviewWindow, title: &str, text: &str, yes: &str) -> bool {
    let answer = AsyncMessageDialog::new()
        .set_parent(window)
        .set_title(title)
        .set_description(plain(text))
        .set_buttons(MessageButtons::OkCancelCustom(
            yes.to_owned(),
            "Cancel".to_owned(),
        ))
        .show()
        .await;
    // The GTK backend reports the first custom button as `Ok`.
    answer == MessageDialogResult::Ok || answer == MessageDialogResult::Custom(yes.to_owned())
}

fn length(seconds: u64) -> String {
    let (count, unit) = if seconds >= 60 && seconds.is_multiple_of(60) {
        (seconds / 60, "minute")
    } else {
        (seconds, "second")
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural}")
}

/// The disclosure as the native question words it.
fn consent_text(disclosure: &CloudVoiceDisclosure) -> String {
    format!(
        "Destination: {}\nModel: {}\nData sent: {}\n\n{}\n\nThe session ends after {}, or after {} without speech. Only you can renew it, up to {} in all.",
        disclosure.destination,
        disclosure.model,
        disclosure.data,
        disclosure.retention_notice,
        length(disclosure.cap_seconds),
        length(disclosure.idle_seconds),
        length(disclosure.max_total_seconds),
    )
}

/// Refuse a new session while the microphone has another use.
fn free(desk: &CloudDesk, local: &VoiceDesk, speech: &SpeechDesk) -> Result<()> {
    if desk.is_active() {
        return Err(InferenceError::new(
            ErrorCode::Busy,
            "Wait for the current cloud voice session to stop.",
        ));
    }
    if local.is_active() {
        return Err(InferenceError::new(
            ErrorCode::Busy,
            "Stop the local voice conversation before starting cloud voice.",
        ));
    }
    // Taken and released at once: this only asks whether it is free.
    speech.capture().map(drop)
}

fn address(url: &str) -> Result<&str> {
    if url.len() > MAX_URL {
        return Err(InferenceError::new(
            ErrorCode::InvalidConfig,
            "The server address is too long.",
        ));
    }
    Ok(url)
}

fn present(status: CredentialStatus) -> Result<bool> {
    use engine::credentials::CredentialError;
    let error = match status {
        CredentialStatus::Stored => return Ok(true),
        CredentialStatus::Missing => return Ok(false),
        CredentialStatus::Locked => CredentialError::Locked,
        CredentialStatus::Unavailable => CredentialError::Unavailable,
    };
    Err(key_error(CloudVoiceKeyError::Storage(error)))
}

fn key_error(error: CloudVoiceKeyError) -> InferenceError {
    let code = match error {
        CloudVoiceKeyError::Settings(_) => ErrorCode::InvalidConfig,
        CloudVoiceKeyError::Storage(_) => ErrorCode::ProviderUnavailable,
    };
    InferenceError::new(code, error.message())
}

fn config_error(error: engine::live::cloud::CloudVoiceConfigError) -> InferenceError {
    use engine::live::cloud::CloudVoiceConfigError as E;
    let code = match error {
        E::Settings(_) | E::Missing => ErrorCode::InvalidConfig,
        E::Storage => ErrorCode::Storage,
    };
    InferenceError::new(code, error.message())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Start {
    grant: u64,
    graph: u32,
    device: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Control {
    Stop,
    Interrupt,
}

#[derive(Serialize)]
pub(crate) struct KeyStatus {
    present: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum KeyEntry {
    Stored,
    Cancelled,
}

#[derive(Serialize)]
pub(crate) struct Proposal {
    id: u64,
    disclosure: CloudVoiceDisclosure,
}

#[tauri::command]
pub(crate) fn cloud_voice_settings(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
) -> Result<CloudVoiceConfig> {
    main_window(window.label())?;
    desktop.engine.cloud_voice_config().map_err(config_error)
}

#[tauri::command]
pub(crate) fn cloud_voice_settings_save(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
    desk: State<'_, CloudDesk>,
    config: CloudVoiceConfig,
) -> Result<()> {
    main_window(window.label())?;
    if let Some(settings) = &config.settings {
        address(&settings.url)?;
    }
    desktop
        .engine
        .save_cloud_voice_config(&config)
        .map_err(config_error)?;
    // An approval was for the settings as they were.
    desk.consent().clear();
    Ok(())
}

#[tauri::command]
pub(crate) async fn cloud_voice_key_status(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
    url: String,
) -> Result<KeyStatus> {
    main_window(window.label())?;
    let status = desktop
        .engine
        .cloud_voice_key_status(address(&url)?)
        .await
        .map_err(key_error)?;
    Ok(KeyStatus {
        present: present(status)?,
    })
}

/// Ask for the key in a native dialog and keep it in the system keyring.
#[tauri::command]
pub(crate) async fn cloud_voice_key_enter(
    app: AppHandle,
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
    desk: State<'_, CloudDesk>,
    url: String,
) -> Result<KeyEntry> {
    main_window(window.label())?;
    let _prompt = desk.prompt.try_lock().map_err(|_| {
        InferenceError::new(ErrorCode::Busy, "A cloud voice confirmation is pending.")
    })?;
    // The dialog would take the focus the running session depends on.
    if desk.is_active() {
        return Err(InferenceError::new(
            ErrorCode::Busy,
            "Stop the cloud voice session before changing its key.",
        ));
    }
    let url = address(&url)?;
    let host = CloudVoiceDestination::parse(url)
        .map_err(|error| key_error(CloudVoiceKeyError::Settings(error)))?
        .host();
    let entered = crate::credentials::prompt(&app, format!("the cloud voice server {host}"))
        .await
        .map_err(|_| {
            InferenceError::new(
                ErrorCode::PickerFailed,
                "The key entry dialog could not open.",
            )
        })?;
    let Some(value) = entered else {
        return Ok(KeyEntry::Cancelled);
    };
    let secret = Secret::new(value).ok_or_else(|| {
        InferenceError::new(
            ErrorCode::InvalidConfig,
            "API keys contain visible characters only, without spaces or line breaks.",
        )
    })?;
    desktop
        .engine
        .store_cloud_voice_key(url, secret)
        .await
        .map_err(key_error)?;
    Ok(KeyEntry::Stored)
}

#[tauri::command]
pub(crate) async fn cloud_voice_key_delete(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
    url: String,
) -> Result<()> {
    main_window(window.label())?;
    desktop
        .engine
        .delete_cloud_voice_key(address(&url)?)
        .await
        .map_err(key_error)
}

/// Describe what starting with the saved settings would do. Nothing is read,
/// registered or contacted.
#[tauri::command]
pub(crate) fn cloud_voice_propose(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
    desk: State<'_, CloudDesk>,
) -> Result<Proposal> {
    main_window(window.label())?;
    let config = desktop.engine.cloud_voice_config().map_err(config_error)?;
    let settings = config.settings.filter(|_| config.enabled).ok_or_else(|| {
        InferenceError::new(
            ErrorCode::PolicyDenied,
            "Turn on cloud voice in Settings first.",
        )
    })?;
    let proposal = desktop
        .engine
        .propose_cloud_voice(settings)
        .map_err(|error| InferenceError::new(ErrorCode::InvalidConfig, error.message()))?;
    let disclosure = proposal.disclosure().clone();
    let id = desk.consent().propose(proposal);
    Ok(Proposal { id, disclosure })
}

#[tauri::command]
pub(crate) fn cloud_voice_discard(
    window: WebviewWindow,
    desk: State<'_, CloudDesk>,
    id: u64,
) -> Result<()> {
    main_window(window.label())?;
    desk.consent().discard(id);
    Ok(())
}

/// Ask the person, natively, about one proposal. Only their answer to that
/// question makes the gesture a grant needs; nothing the window sends can.
#[tauri::command]
pub(crate) async fn cloud_voice_approve(
    window: WebviewWindow,
    desk: State<'_, CloudDesk>,
    local: State<'_, VoiceDesk>,
    speech: State<'_, SpeechDesk>,
    id: u64,
) -> Result<u64> {
    main_window(window.label())?;
    let _prompt = desk.prompt.try_lock().map_err(|_| {
        InferenceError::new(ErrorCode::Busy, "A cloud voice confirmation is pending.")
    })?;
    require_focus(&window)?;
    // Before the question, which would take the focus a session depends on.
    free(&desk, &local, &speech)?;
    let proposal = desk.consent().review(id)?;
    let text = consent_text(proposal.disclosure());
    if !ask(&window, "Start cloud voice session?", &text, "Start").await {
        desk.consent().discard(id);
        return Err(InferenceError::new(
            ErrorCode::PolicyDenied,
            "The cloud voice session was not approved.",
        ));
    }
    let grant = proposal.approve(UserGesture::confirmed());
    if !refocused(&window).await {
        desk.consent().discard(id);
        return Err(InferenceError::new(
            ErrorCode::PolicyDenied,
            "Keep this window focused to use the microphone.",
        ));
    }
    desk.consent().approve(id, grant, Instant::now())?;
    Ok(id)
}

#[tauri::command]
pub(crate) async fn cloud_voice_start(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
    desk: State<'_, CloudDesk>,
    local: State<'_, VoiceDesk>,
    speech: State<'_, SpeechDesk>,
    request: Start,
) -> Result<u64> {
    main_window(window.label())?;
    let _prompt = desk.prompt.try_lock().map_err(|_| {
        InferenceError::new(ErrorCode::Busy, "A cloud voice confirmation is pending.")
    })?;
    require_focus(&window)?;
    let (grant, terms) = desk.consent().take(request.grant, Instant::now())?;
    let serial = request
        .device
        .parse()
        .ok()
        .filter(|_| request.device.len() <= 20)
        .ok_or_else(|| {
            InferenceError::new(ErrorCode::InvalidConfig, "Choose an available microphone.")
        })?;
    free(&desk, &local, &speech)?;
    let capture = speech.capture_cloud()?;
    let run = Arc::new(Run::new(super::open(&desktop.engine, grant)?, terms));
    desk.set(run.clone());
    let id = run.session.id();
    let microphone = Microphone {
        graph: request.graph,
        serial,
    };
    tauri::async_runtime::spawn_blocking(move || run_session(&run, microphone, capture));
    Ok(id)
}

/// The window reports whether the indicator is on screen and receives the
/// session as it stands.
#[tauri::command]
pub(crate) fn cloud_voice_update(
    window: WebviewWindow,
    desk: State<'_, CloudDesk>,
    id: u64,
    indicator: bool,
) -> Result<Option<Snapshot>> {
    main_window(window.label())?;
    let Some(run) = desk.find(id) else {
        return Ok(None);
    };
    if run.session.control().is_active() {
        let loss = desk.indicator_loss(&window, run.paused());
        match beat(run.shown.load(Ordering::Acquire), loss, indicator) {
            Beat::Renew if run.indicator.renew_if_current() => {
                run.shown.store(true, Ordering::Release);
            }
            Beat::Renew => run.lose(RevocationSource::IndicatorUnavailable),
            Beat::Lose(source) => run.lose(source),
            Beat::Wait => {}
        }
    }
    Ok(Some(run.snapshot()))
}

#[tauri::command]
pub(crate) fn cloud_voice_control(
    window: WebviewWindow,
    desk: State<'_, CloudDesk>,
    id: u64,
    control: Control,
) -> Result<()> {
    main_window(window.label())?;
    desk.control(id, control);
    Ok(())
}

/// Ask natively whether a connected session may go on longer. The microphone is
/// not read while the question is open.
#[tauri::command]
pub(crate) async fn cloud_voice_renew(
    window: WebviewWindow,
    desk: State<'_, CloudDesk>,
    id: u64,
) -> Result<()> {
    main_window(window.label())?;
    let _prompt = desk.prompt.try_lock().map_err(|_| {
        InferenceError::new(ErrorCode::Busy, "A cloud voice confirmation is pending.")
    })?;
    let run = desk
        .find(id)
        .filter(|run| run.session.control().is_active() && run.view().connected)
        .ok_or_else(|| {
            InferenceError::new(
                ErrorCode::PolicyDenied,
                "There is no connected cloud voice session to renew.",
            )
        })?;
    require_focus(&window)?;
    let accepted = {
        let question = Renewal::begin(&run);
        let text = format!(
            "Keep sending microphone audio to {} for up to {} more from now?",
            run.terms.host,
            length(run.terms.cap.as_secs()),
        );
        let accepted = ask(&window, "Renew cloud voice session?", &text, "Renew").await;
        if !refocused(&window).await {
            drop(question);
            run.lose(RevocationSource::WindowUnfocused);
            return Err(InferenceError::new(ErrorCode::PolicyDenied, INDICATOR_LOST));
        }
        accepted
    };
    if !accepted {
        return Err(InferenceError::new(
            ErrorCode::PolicyDenied,
            "The session was not renewed.",
        ));
    }
    run.session
        .renew(UserGesture::confirmed(), run.terms.cap)
        .map_err(|_| {
            InferenceError::new(
                ErrorCode::PolicyDenied,
                "The session could not be renewed. Start a new one to continue.",
            )
        })
}

/// What past sessions in this run of the app sent and received. Metadata only.
#[tauri::command]
pub(crate) fn cloud_voice_receipts(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
) -> Result<Vec<CloudVoiceReceipt>> {
    main_window(window.label())?;
    let engine: &Engine = &desktop.engine;
    Ok(engine.cloud_voice_receipts())
}

#[cfg(test)]
mod tests;
