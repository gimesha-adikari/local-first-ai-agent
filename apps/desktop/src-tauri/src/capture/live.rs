//! A held ScreenCast session and two independent native revocation paths.
//! A private GLib context keeps portal dispatch and teardown off the UI loop.

use std::time::Duration;

use engine::live::{
    LiveControl,
    watch::{ScreenFrames, ScreenWatch},
};
use gtk::glib;
use tokio::sync::oneshot;

use super::{CaptureError, Permit, open_error, pipewire, portal};

/// Wait for [`hold`] to report the share. Only a granted, running share starts
/// the screen model; anything else ends watching with nothing opened or loaded.
pub(crate) async fn start_when_ready(
    ready: oneshot::Receiver<Result<(), CaptureError>>,
    watch: &ScreenWatch,
) -> Result<(), &'static str> {
    let shared = match ready.await {
        Ok(shared) => shared.map_err(CaptureError::message),
        Err(_) => Err("Screen monitoring stopped."),
    };
    match shared {
        Ok(()) => watch.screen_shared(),
        Err(_) => watch.stop(),
    }
    shared
}

pub(crate) struct HeldScreen {
    pub ready: oneshot::Receiver<Result<(), CaptureError>>,
    pub released: oneshot::Receiver<()>,
}

/// Hold the screen share the user approves for as long as the lease lasts,
/// putting its latest picture in `frames`.
pub(crate) fn hold(
    control: LiveControl,
    frames: ScreenFrames,
    permit: Permit,
) -> Result<HeldScreen, CaptureError> {
    let (notify_ready, ready) = oneshot::channel();
    let (notify_released, released) = oneshot::channel();
    std::thread::Builder::new()
        .name("agent-live-portal".into())
        .spawn(move || {
            let context = glib::MainContext::new();
            let result = context
                .with_thread_default(|| context.block_on(watch(&control, frames, notify_ready)));
            if result.is_err() {
                control.source_ended();
            }
            drop(permit);
            let _ = notify_released.send(());
        })
        .map_err(|_| CaptureError::Unavailable)?;
    Ok(HeldScreen { ready, released })
}

async fn watch(
    control: &LiveControl,
    frames: ScreenFrames,
    ready: oneshot::Sender<Result<(), CaptureError>>,
) {
    let opened = match portal::open_live(control).await {
        Ok(opened) => opened,
        Err(error) => {
            let error = open_error(error);
            if matches!(error, CaptureError::Cancelled | CaptureError::Denied) {
                control.cancel();
            } else {
                control.source_ended();
            }
            let _ = ready.send(Err(error));
            return;
        }
    };
    let portal::Opened {
        bus,
        session,
        node,
        remote,
        ..
    } = opened;
    let (notify_listed, listed) = oneshot::channel();
    let monitoring = control.clone();
    let worker = std::thread::Builder::new()
        .name("agent-live-pipewire".into())
        .spawn(move || {
            let watch = pipewire::ScreenNodeWatch {
                node,
                control: monitoring.clone(),
                frames,
            };
            if pipewire::monitor_screen(remote, watch, notify_listed).is_err() {
                monitoring.source_ended();
            }
        });
    let available = worker.is_ok() && listed.await.is_ok() && control.is_active();
    if available {
        let _ = ready.send(Ok(()));
        while control.is_active() && !bus.is_closed() {
            glib::timeout_future(Duration::from_millis(25)).await;
        }
    } else {
        let _ = ready.send(Err(CaptureError::Interrupted));
    }
    control.source_ended();
    portal::close_live(&bus, &session).await;
    if let Ok(worker) = worker {
        let _ = worker.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::live::{
        ChannelBounds, LiveEvent, LiveReceipt, LiveSessionKind, LiveSessionOffer, LiveSource,
        TerminalReason,
    };
    use engine::{
        BackgroundTask, BlockingTask, Engine, Platform,
        live::{LiveRequest, LiveSession, UserGesture},
    };
    use std::{
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        },
    };

    use engine::live::watch::{ModelState, VisionLoader};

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

    fn engine() -> Engine {
        Engine::new(
            Arc::new(TestHost),
            Arc::new(inference::InferenceWorker::spawn(inference::LlamaProvider::default).unwrap()),
            storage::SqliteStore::open_test_fixture(Path::new(":memory:")).unwrap(),
            ":memory:".into(),
        )
        .unwrap()
    }

    fn open(
        engine: &Engine,
        lifetime: Duration,
        awake: impl Fn() -> bool + Send + Sync + 'static,
    ) -> LiveSession {
        engine
            .open_session(
                LiveRequest {
                    offer: LiveSessionOffer {
                        kind: LiveSessionKind::Screen,
                        bounds: ChannelBounds::LOOPBACK,
                    },
                    source: LiveSource::PortalScreen,
                    lifetime,
                },
                UserGesture::confirmed(),
                awake,
            )
            .unwrap()
    }

    async fn terminal(session: &LiveSession) -> LiveReceipt {
        while let Some(event) = session.next_event().await {
            if let LiveEvent::SessionClosed { receipt } = event {
                return receipt;
            }
        }
        panic!("missing terminal event");
    }

    fn assert_revoked(session: &LiveSession) {
        tauri::async_runtime::block_on(async {
            let receipt = tokio::time::timeout(Duration::from_secs(5), terminal(session))
                .await
                .unwrap();
            assert_eq!(receipt.reason, TerminalReason::Revoked);
            assert!(session.next_event().await.is_none());
        });
    }

    /// A loader that counts how often anything was opened for the model.
    fn counting() -> (VisionLoader, Arc<AtomicU32>) {
        let opened = Arc::new(AtomicU32::new(0));
        let counted = Arc::clone(&opened);
        let loader: VisionLoader = Box::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            Err(agent_core::inference::InferenceError::new(
                agent_core::inference::ErrorCode::LoadFailed,
                "stand-in loader",
            ))
        });
        (loader, opened)
    }

    #[test]
    fn consent_that_is_denied_cancelled_or_fails_starts_no_screen_model() {
        use CaptureError as E;
        // `None` is a portal worker that went away without answering.
        for outcome in [
            Some(E::Denied),
            Some(E::Cancelled),
            Some(E::Unavailable),
            Some(E::Unsupported),
            Some(E::Timeout),
            Some(E::Failed),
            Some(E::Interrupted),
            None,
        ] {
            let engine = Arc::new(engine());
            let live = open(&engine, Duration::from_secs(30), || true);
            let (loader, opened) = counting();
            let watch = engine.watch_screen(&live, loader).unwrap();
            let (notify, ready) = oneshot::channel();
            match outcome {
                Some(error) => assert!(notify.send(Err(error)).is_ok()),
                None => drop(notify),
            }
            let message = tauri::async_runtime::block_on(start_when_ready(ready, &watch))
                .expect_err("no share");
            assert_eq!(
                message,
                outcome.map_or("Screen monitoring stopped.", CaptureError::message),
                "{outcome:?}"
            );
            assert!(watch.wait_stopped(Duration::from_secs(5)), "{outcome:?}");
            assert_eq!(watch.status().model, ModelState::Ended, "{outcome:?}");
            assert!(!live.control().is_active(), "{outcome:?}");
            assert_eq!(opened.load(Ordering::SeqCst), 0, "{outcome:?}");
        }
    }

    #[test]
    fn the_screen_model_starts_once_the_share_is_running() {
        let engine = Arc::new(engine());
        let live = open(&engine, Duration::from_secs(30), || true);
        let (loader, opened) = counting();
        let watch = engine.watch_screen(&live, loader).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(watch.status().model, ModelState::AwaitingScreen);
        assert_eq!(opened.load(Ordering::SeqCst), 0);
        let (notify, ready) = oneshot::channel();
        notify.send(Ok(())).unwrap();
        tauri::async_runtime::block_on(start_when_ready(ready, &watch)).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while opened.load(Ordering::SeqCst) == 0 {
            assert!(std::time::Instant::now() < deadline, "never started");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(live.control().is_active());
    }

    #[test]
    fn fake_portal_closed_revokes_without_waiting_for_pipewire() {
        let engine = engine();
        let live = open(&engine, Duration::from_secs(5), || true);
        let fake_closed = crate::portal_bus::session_closed_callback(live.control());
        fake_closed();
        fake_closed();
        assert_revoked(&live);
    }

    #[test]
    fn fake_pipewire_node_removal_revokes_only_the_held_node() {
        let engine = engine();
        let live = open(&engine, Duration::from_secs(5), || true);
        let watch = pipewire::ScreenNodeWatch {
            node: 17,
            control: live.control(),
            frames: ScreenFrames::default(),
        };
        watch.removed(18);
        assert!(live.control().is_active());
        watch.removed(17);
        let fake_closed = crate::portal_bus::session_closed_callback(live.control());
        fake_closed();
        assert_revoked(&live);
    }

    #[test]
    #[ignore = "manual GNOME Wayland test: approve the portal picker and stop sharing from GNOME"]
    fn real_portal_revokes_held_screen_session() {
        assert!(
            crate::live::gnome_wayland(),
            "run from a GNOME Wayland terminal"
        );
        let engine = engine();
        let suspend = crate::live::SuspendGuard::new().expect("suspend clock");
        let live = open(&engine, Duration::from_secs(120), move || suspend.awake());
        let held = hold(
            live.control(),
            ScreenFrames::default(),
            Permit::acquire().expect("capture slot"),
        )
        .expect("start monitor");
        tauri::async_runtime::block_on(async {
            held.ready
                .await
                .expect("portal worker")
                .expect("approve one monitor in the portal picker");
            println!("Screen share ready. Confirm GNOME's indicator, then stop sharing from it.");
            let receipt = terminal(&live).await;
            assert_eq!(receipt.reason, TerminalReason::Revoked);
            assert_eq!(receipt.usage.accepted_input, 0);
            assert_eq!(receipt.usage.transmitted_groups, 0);
            tokio::time::timeout(Duration::from_secs(5), held.released)
                .await
                .unwrap()
                .unwrap();
            assert!(live.next_event().await.is_none());
        });
    }
}
