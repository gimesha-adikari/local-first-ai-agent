//! Main-window commands for the local live foundation. Native confirmation
//! is the authority for gesture tokens. IPC sees only metadata and cannot
//! submit input, consume native output, or select a provider.

use std::{
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use agent_core::inference::{Cancellation, InferenceError};
use agent_core::live::{
    ChannelBounds, LivePhase, LiveSessionId, LiveSessionKind, LiveSessionOffer, LiveSource,
    LiveStatus,
};
use engine::live::{
    LiveOpenError, LiveRequest, LiveSession, MAX_SCREEN_LEASE, UserGesture,
    watch::{AskOrigin, ModelState, ScreenAsk, ScreenAskReceipt, ScreenWatch, WatchStatus},
};
use rfd::{AsyncMessageDialog, MessageButtons, MessageDialogResult};
use serde::Serialize;
use tauri::{AppHandle, State, WebviewWindow, ipc::Channel};
use zeroize::Zeroizing;

use crate::{capture, commands::Desktop, screen_watch};

const SYNTHETIC_LIFETIME: Duration = Duration::from_secs(60);
/// How long a closing window waits for the screen model to be released.
const RELEASE: Duration = Duration::from_secs(2);

struct Active {
    session: LiveSession,
    source_ready: AtomicBool,
    source_released: AtomicBool,
    /// The screen model of a screen share, for exactly as long as the lease.
    watch: Option<ScreenWatch>,
}

impl Active {
    fn status(&self) -> DesktopLiveStatus {
        let status = self.session.status();
        DesktopLiveStatus {
            source_ready: self.source_ready.load(Ordering::Acquire)
                && matches!(status.phase, LivePhase::Running),
            source_released: self.source_released.load(Ordering::Acquire),
            status,
            screen: self.watch.as_ref().map(ScreenWatch::status),
            voice_active: false,
        }
    }

    fn replaceable(&self) -> bool {
        self.source_released.load(Ordering::Acquire)
            && matches!(self.session.status().phase, LivePhase::Closed { .. })
            && self
                .watch
                .as_ref()
                .is_none_or(|watch| watch.wait_stopped(Duration::ZERO))
    }
}

#[derive(Default)]
struct Owner {
    gone: bool,
    session: Option<Arc<Active>>,
}

/// The screen session there is, held for one question of a voice turn.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) struct SharedScreen(Arc<Active>);

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl SharedScreen {
    /// Its screen model, if it is a screen share. The engine decides whether
    /// it can still be asked.
    pub(crate) fn watch(&self) -> Option<&ScreenWatch> {
        self.0.watch.as_ref()
    }
}

/// A share a measurement set up itself, held as the desk holds one.
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
impl SharedScreen {
    pub(crate) fn measured(session: LiveSession, watch: ScreenWatch) -> Self {
        Self(Arc::new(Active {
            session,
            source_ready: AtomicBool::new(true),
            source_released: AtomicBool::new(false),
            watch: Some(watch),
        }))
    }

    pub(crate) fn held_again(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

#[derive(Default)]
pub(crate) struct LiveDesk {
    owner: Mutex<Owner>,
    prompt: tokio::sync::Mutex<()>,
    /// What stops the screen question being answered.
    asking: Mutex<Option<Cancellation>>,
}

impl LiveDesk {
    fn owner(&self) -> MutexGuard<'_, Owner> {
        self.owner.lock().expect("live desktop owner")
    }

    /// The window is gone: end its session and wait briefly for the screen
    /// model to be released.
    pub(crate) fn cancel_owner(&self) {
        let active = {
            let mut owner = self.owner();
            owner.gone = true;
            owner.session.clone()
        };
        self.stop_asking();
        if let Some(active) = active {
            active.session.control().cancel();
            if let Some(watch) = &active.watch {
                watch.stop();
                watch.wait_stopped(RELEASE);
            }
        }
    }

    fn asking(&self) -> MutexGuard<'_, Option<Cancellation>> {
        self.asking.lock().expect("screen question")
    }

    fn stop_asking(&self) {
        if let Some(cancellation) = &*self.asking() {
            cancellation.cancel();
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn shared_screen(&self) -> Option<SharedScreen> {
        self.owner().session.clone().map(SharedScreen)
    }

    /// Why a voice conversation can't start including the screen now, or
    /// `None` when it can: the screen is shared and its model has not failed.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn voice_screen_block(&self) -> Option<&'static str> {
        let status = self.owner().session.as_ref().map(|active| active.status());
        let sharing = status.as_ref().is_some_and(|status| {
            status.status.source == LiveSource::PortalScreen
                && matches!(status.status.phase, LivePhase::Running)
        });
        voice_screen_block(
            sharing,
            status.as_ref().is_some_and(|status| status.source_ready),
            status
                .as_ref()
                .and_then(|status| status.screen.as_ref())
                .map(|screen| &screen.model),
        )
    }

    fn find(&self, id: LiveSessionId) -> Result<Arc<Active>, &'static str> {
        self.owner()
            .session
            .as_ref()
            .filter(|active| active.session.status().id == id)
            .cloned()
            .ok_or("The live session could not be found.")
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DesktopLiveStatus {
    status: LiveStatus,
    source_ready: bool,
    source_released: bool,
    /// The screen model, for a screen share.
    screen: Option<WatchStatus>,
    /// A voice conversation or turn is going on, during which the screen
    /// cannot be asked about.
    voice_active: bool,
}

/// `sharing` is that a screen share's lease is running, `ready` that the
/// screen has been chosen, and `model` where its screen model stands.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn voice_screen_block(
    sharing: bool,
    ready: bool,
    model: Option<&ModelState>,
) -> Option<&'static str> {
    const START: &str = "Start screen watching to use this.";
    if !sharing {
        return Some(START);
    }
    if !ready {
        return Some("Choose a screen to share first.");
    }
    match model {
        Some(ModelState::Failed { .. }) => Some("The screen model couldn't load."),
        Some(ModelState::Ended) | None => Some(START),
        Some(_) => None,
    }
}

fn main_window(window: &WebviewWindow) -> Result<(), &'static str> {
    if window.label() != "main" {
        return Err("Live session commands are restricted to the main window.");
    }
    Ok(())
}

pub(crate) async fn confirm(
    window: &WebviewWindow,
    title: &str,
    description: &str,
) -> Result<UserGesture, &'static str> {
    let result = AsyncMessageDialog::new()
        .set_parent(window)
        .set_title(title)
        .set_description(description)
        .set_buttons(MessageButtons::YesNo)
        .show()
        .await;
    if result != MessageDialogResult::Yes {
        return Err("Live session approval was declined.");
    }
    Ok(UserGesture::confirmed())
}

fn open_error(error: LiveOpenError) -> &'static str {
    match error {
        LiveOpenError::Busy => "The live resource is in use.",
        LiveOpenError::Denied(_) => "The live lease could not be authorized.",
        LiveOpenError::InvalidOffer => "The live session offer is invalid.",
        LiveOpenError::Unavailable => "The live session worker is unavailable.",
    }
}

#[tauri::command]
pub(crate) async fn live_session_open(
    app: AppHandle,
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
    desk: State<'_, LiveDesk>,
    kind: LiveSessionKind,
) -> Result<DesktopLiveStatus, &'static str> {
    main_window(&window)?;
    let _prompt = desk
        .prompt
        .try_lock()
        .map_err(|_| "A live approval is pending.")?;
    let screen = kind == LiveSessionKind::Screen;
    if screen && !gnome_wayland() {
        return Err("Live screen sessions require GNOME Wayland and its screen sharing indicator.");
    }
    if desk
        .owner()
        .session
        .as_ref()
        .is_some_and(|active| !active.replaceable())
    {
        return Err("The current live session is still open or releasing its source.");
    }
    let gesture = if screen {
        confirm(
            &window,
            "Watch your screen?",
            "GNOME will ask you to choose a screen to share for up to 10 minutes. While you share it, the latest picture of it is held in memory and the screen model on this computer is loaded. The picture is read only when you send a question with Include my screen, typed in Chat or spoken in a voice conversation. Nothing of it is saved or sent to another computer. Fullscreen apps can hide GNOME's sharing indicator. The microphone and camera are not used.",
        ).await?
    } else {
        confirm(
            &window,
            "Open synthetic live session?",
            "Run a local loopback session for up to one minute without activating a microphone or camera.",
        ).await?
    };

    let sleep = SuspendGuard::new().ok_or("System suspend monitoring is unavailable.")?;
    let permit = if screen {
        Some(capture::Permit::acquire().map_err(capture::CaptureError::message)?)
    } else {
        None
    };
    let active = {
        let mut owner = desk.owner();
        if owner.gone {
            return Err("The main window was closed.");
        }
        let session = desktop
            .engine
            .open_session(
                LiveRequest {
                    offer: LiveSessionOffer {
                        kind,
                        bounds: ChannelBounds::LOOPBACK,
                    },
                    source: if screen {
                        LiveSource::PortalScreen
                    } else {
                        LiveSource::Synthetic
                    },
                    lifetime: if screen {
                        MAX_SCREEN_LEASE
                    } else {
                        SYNTHETIC_LIFETIME
                    },
                },
                gesture,
                move || sleep.awake(),
            )
            .map_err(open_error)?;
        // Watching is the lease: the model waits for the share to be granted
        // and running, and a session that cannot have one is dropped, which
        // ends it.
        let watch = screen
            .then(|| {
                desktop
                    .engine
                    .watch_screen(&session, screen_watch::loader(Arc::clone(&desktop.engine)))
            })
            .transpose()
            .map_err(|_| "Screen watching could not start.")?;
        let active = Arc::new(Active {
            session,
            source_ready: AtomicBool::new(!screen),
            source_released: AtomicBool::new(!screen),
            watch,
        });
        owner.session = Some(Arc::clone(&active));
        active
    };

    if let Some(permit) = permit {
        let control = active.session.control();
        let frames = active
            .watch
            .as_ref()
            .map(ScreenWatch::frames)
            .unwrap_or_default();
        let held = match capture::live::hold(control.clone(), frames, permit) {
            Ok(held) => held,
            Err(error) => {
                control.source_ended();
                active.source_released.store(true, Ordering::Release);
                return Err(error.message());
            }
        };
        let capture::live::HeldScreen { ready, released } = held;
        let lifecycle = Arc::clone(&active);
        drop(tauri::async_runtime::spawn(async move {
            let _ = released.await;
            lifecycle.source_released.store(true, Ordering::Release);
        }));
        let watch = active
            .watch
            .as_ref()
            .ok_or("Screen watching could not start.")?;
        capture::live::start_when_ready(ready, watch).await?;
        active.source_ready.store(true, Ordering::Release);
    }
    Ok(with_voice(&app, &desktop, active.status()))
}

#[tauri::command]
pub(crate) fn live_session_close(
    window: WebviewWindow,
    desk: State<'_, LiveDesk>,
    id: LiveSessionId,
) -> Result<DesktopLiveStatus, &'static str> {
    main_window(&window)?;
    let active = desk.find(id)?;
    active.session.close();
    Ok(active.status())
}

#[tauri::command]
pub(crate) async fn live_session_renew_screen(
    window: WebviewWindow,
    desk: State<'_, LiveDesk>,
    id: LiveSessionId,
) -> Result<DesktopLiveStatus, &'static str> {
    main_window(&window)?;
    let _prompt = desk
        .prompt
        .try_lock()
        .map_err(|_| "A live approval is pending.")?;
    let active = desk.find(id)?;
    let status = active.status();
    if status.status.source != LiveSource::PortalScreen || !status.source_ready {
        return Err("There is no active screen share to renew.");
    }
    let gesture = confirm(
        &window,
        "Allow 10 more minutes of screen watching?",
        "The screen you are sharing can be watched for up to 10 more minutes from now. Fullscreen apps can hide GNOME's sharing indicator.",
    ).await?;
    active
        .session
        .renew_screen(gesture, MAX_SCREEN_LEASE)
        .map_err(|_| "The screen lease could not be renewed. Start a new share to continue.")?;
    Ok(active.status())
}

#[tauri::command]
pub(crate) fn live_session_status(
    app: AppHandle,
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
    desk: State<'_, LiveDesk>,
) -> Result<Option<DesktopLiveStatus>, &'static str> {
    main_window(&window)?;
    let status = desk.owner().session.as_ref().map(|active| active.status());
    Ok(status.map(|status| with_voice(&app, &desktop, status)))
}

fn with_voice(app: &AppHandle, desktop: &Desktop, status: DesktopLiveStatus) -> DesktopLiveStatus {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let conversing = {
        use tauri::Manager;
        app.state::<crate::live_voice::VoiceDesk>().is_active()
    };
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let conversing = {
        let _ = app;
        false
    };
    DesktopLiveStatus {
        voice_active: conversing || desktop.engine.voice_turn_active(),
        ..status
    }
}

/// A piece of the answer to a screen question, as it arrives.
#[derive(Clone, Serialize)]
pub(crate) struct ScreenPiece {
    text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScreenAnswerView {
    text: String,
    cut: bool,
    image_only: bool,
}

/// What became of one screen question. Nothing of it is saved.
#[derive(Serialize)]
pub(crate) struct ScreenAskView {
    receipt: ScreenAskReceipt,
    answer: Option<ScreenAnswerView>,
    error: Option<InferenceError>,
}

/// Ask about the watched screen. The question is the user's typed Chat
/// message; one that holds dictation is refused. Neither it nor the answer is
/// stored.
#[tauri::command]
pub(crate) async fn screen_ask(
    window: WebviewWindow,
    desktop: State<'_, Desktop>,
    desk: State<'_, LiveDesk>,
    question: String,
    dictation: Option<String>,
    events: Channel<ScreenPiece>,
) -> Result<ScreenAskView, &'static str> {
    main_window(&window)?;
    let question = Zeroizing::new(question);
    let active = desk.owner().session.clone();
    let cancellation = Cancellation::default();
    // Only the first question can be stopped; another is refused by the
    // engine and must not take its place.
    let first = {
        let mut asking = desk.asking();
        let first = asking.is_none();
        if first {
            *asking = Some(cancellation.clone());
        }
        first
    };
    let engine = Arc::clone(&desktop.engine);
    let ask = ScreenAsk {
        question,
        origin: if dictation.is_some() {
            AskOrigin::Dictated
        } else {
            AskOrigin::Typed
        },
        cancellation,
    };
    let reply = tauri::async_runtime::spawn_blocking(move || {
        engine.ask_screen(
            active.as_ref().and_then(|active| active.watch.as_ref()),
            // Sending the question is the user's gesture.
            UserGesture::confirmed(),
            ask,
            &mut |piece| {
                events
                    .send(ScreenPiece {
                        text: piece.value().to_string(),
                    })
                    .map_err(|_| {
                        InferenceError::new(
                            agent_core::inference::ErrorCode::StreamClosed,
                            "The window stopped listening.",
                        )
                    })
            },
        )
    })
    .await;
    if first {
        *desk.asking() = None;
    }
    let reply = reply.map_err(|_| "The screen question could not be run.")?;
    let (answer, error) = match reply.answer {
        Ok(answer) => (
            Some(ScreenAnswerView {
                text: answer.text.value().to_string(),
                cut: answer.cut,
                image_only: answer.image_only,
            }),
            None,
        ),
        Err(error) => (None, Some(error)),
    };
    Ok(ScreenAskView {
        receipt: reply.receipt,
        answer,
        error,
    })
}

/// Stop the screen question being answered. Watching goes on.
#[tauri::command]
pub(crate) fn screen_ask_cancel(
    window: WebviewWindow,
    desk: State<'_, LiveDesk>,
) -> Result<(), &'static str> {
    main_window(&window)?;
    desk.stop_asking();
    Ok(())
}

pub(crate) fn gnome_wayland() -> bool {
    std::env::var("XDG_SESSION_TYPE").is_ok_and(|kind| kind == "wayland")
        && std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
            desktop
                .split(':')
                .any(|part| part.eq_ignore_ascii_case("gnome"))
        })
}

pub(crate) struct SuspendGuard(i128);

impl SuspendGuard {
    pub(crate) fn new() -> Option<Self> {
        // Keep the tightest usable upper bound sampled around the gesture.
        (0..3)
            .filter_map(|_| Self::offset())
            .filter(|(lower, upper)| upper - lower <= 1_000_000)
            .map(|(_, upper)| upper)
            .min()
            .map(Self)
    }

    pub(crate) fn awake(&self) -> bool {
        Self::offset().is_some_and(|(lower, _)| lower <= self.0)
    }

    fn offset() -> Option<(i128, i128)> {
        // BOOTTIME advances through suspend and MONOTONIC does not. Bracket
        // the sample so ordinary time between syscalls isn't read as sleep.
        let before = Self::clock(libc::CLOCK_MONOTONIC)?;
        let boot = Self::clock(libc::CLOCK_BOOTTIME)?;
        let after = Self::clock(libc::CLOCK_MONOTONIC)?;
        (after >= before).then_some((boot - after, boot - before))
    }

    fn clock(id: libc::clockid_t) -> Option<i128> {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` points to writable storage for the entire call.
        (unsafe { libc::clock_gettime(id, &mut time) } == 0)
            .then(|| i128::from(time.tv_sec) * 1_000_000_000 + i128::from(time.tv_nsec))
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use agent_core::inference::ErrorCode;

    use super::*;

    #[test]
    fn voice_can_include_the_screen_only_while_it_is_watched_with_a_usable_model() {
        let start = Some("Start screen watching to use this.");
        for model in [
            ModelState::AwaitingScreen,
            ModelState::WaitingForVoice,
            ModelState::Loading,
            ModelState::Ready,
        ] {
            assert_eq!(voice_screen_block(true, true, Some(&model)), None);
            assert_eq!(voice_screen_block(false, true, Some(&model)), start);
            assert_eq!(
                voice_screen_block(true, false, Some(&model)),
                Some("Choose a screen to share first.")
            );
        }
        let failed = ModelState::Failed {
            code: ErrorCode::LoadFailed,
            message: "no model".into(),
        };
        assert_eq!(
            voice_screen_block(true, true, Some(&failed)),
            Some("The screen model couldn't load.")
        );
        assert_eq!(
            voice_screen_block(true, true, Some(&ModelState::Ended)),
            start
        );
        // A live session that is no screen share has no model.
        assert_eq!(voice_screen_block(true, true, None), start);
        // With nothing open there is nothing to include.
        let desk = LiveDesk::default();
        assert_eq!(desk.voice_screen_block(), start);
        assert!(desk.shared_screen().is_none());
    }
}
