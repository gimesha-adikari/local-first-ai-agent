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

use agent_core::live::{
    ChannelBounds, LivePhase, LiveSessionId, LiveSessionKind, LiveSessionOffer, LiveSource,
    LiveStatus,
};
use engine::live::{LiveOpenError, LiveRequest, LiveSession, MAX_SCREEN_LEASE, UserGesture};
use rfd::{AsyncMessageDialog, MessageButtons, MessageDialogResult};
use serde::Serialize;
use tauri::{State, WebviewWindow};

use crate::{capture, commands::Desktop};

const SYNTHETIC_LIFETIME: Duration = Duration::from_secs(60);

struct Active {
    session: LiveSession,
    source_ready: AtomicBool,
    source_released: AtomicBool,
}

impl Active {
    fn status(&self) -> DesktopLiveStatus {
        let status = self.session.status();
        DesktopLiveStatus {
            source_ready: self.source_ready.load(Ordering::Acquire)
                && matches!(status.phase, LivePhase::Running),
            source_released: self.source_released.load(Ordering::Acquire),
            status,
        }
    }

    fn replaceable(&self) -> bool {
        self.source_released.load(Ordering::Acquire)
            && matches!(self.session.status().phase, LivePhase::Closed { .. })
    }
}

#[derive(Default)]
struct Owner {
    gone: bool,
    session: Option<Arc<Active>>,
}

#[derive(Default)]
pub(crate) struct LiveDesk {
    owner: Mutex<Owner>,
    prompt: tokio::sync::Mutex<()>,
}

impl LiveDesk {
    fn owner(&self) -> MutexGuard<'_, Owner> {
        self.owner.lock().expect("live desktop owner")
    }

    pub(crate) fn cancel_owner(&self) {
        let mut owner = self.owner();
        owner.gone = true;
        if let Some(active) = &owner.session {
            active.session.control().cancel();
        }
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
            "Open live screen session?",
            "GNOME will ask you to choose a screen to share for up to 10 minutes. Its sharing indicator may be hidden in fullscreen. This test holds the share without reading screen pixels.",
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
        let active = Arc::new(Active {
            session,
            source_ready: AtomicBool::new(!screen),
            source_released: AtomicBool::new(!screen),
        });
        owner.session = Some(Arc::clone(&active));
        active
    };

    if let Some(permit) = permit {
        let control = active.session.control();
        let held = match capture::live::hold(control.clone(), permit) {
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
        ready
            .await
            .map_err(|_| "Screen monitoring stopped.")?
            .map_err(capture::CaptureError::message)?;
        active.source_ready.store(true, Ordering::Release);
    }
    Ok(active.status())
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
        "Renew live screen session?",
        "Allow this screen share to stay open for up to 10 more minutes. GNOME may hide its sharing indicator in fullscreen.",
    ).await?;
    active
        .session
        .renew_screen(gesture, MAX_SCREEN_LEASE)
        .map_err(|_| "The screen lease could not be renewed. Start a new share to continue.")?;
    Ok(active.status())
}

#[tauri::command]
pub(crate) fn live_session_status(
    window: WebviewWindow,
    desk: State<'_, LiveDesk>,
) -> Result<Option<DesktopLiveStatus>, &'static str> {
    main_window(&window)?;
    Ok(desk.owner().session.as_ref().map(|active| active.status()))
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
