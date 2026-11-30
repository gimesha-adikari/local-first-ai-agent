use super::*;
use agent_core::live::LiveText;
use std::sync::Barrier;

enum Step {
    ReceiveAndReply,
    Delay(Duration),
    Interrupted,
    Error,
    Disconnect,
    Complete,
    Hang,
}

struct Dropped(Arc<AtomicBool>);

impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
}

fn request(kind: LiveSessionKind, lifetime: Duration) -> LiveRequest {
    LiveRequest {
        offer: LiveSessionOffer {
            kind,
            bounds: ChannelBounds::LOOPBACK,
        },
        source: LiveSource::Synthetic,
        lifetime,
    }
}

fn scripted(
    engine: &Engine,
    lifetime: Duration,
    steps: impl IntoIterator<Item = Step>,
) -> (LiveSession, Arc<AtomicBool>, std::sync::mpsc::Receiver<()>) {
    let steps: Vec<_> = steps.into_iter().collect();
    let (started, ready) = std::sync::mpsc::sync_channel(1);
    let drop_marker = Arc::new(AtomicBool::new(false));
    let dropped = Dropped(Arc::clone(&drop_marker));
    let session = engine
        .start_live(
            request(LiveSessionKind::Audio, lifetime),
            UserGesture::confirmed(),
            || true,
            move |io| async move {
                let _dropped = dropped;
                let _ = started.send(());
                for step in steps {
                    match step {
                        Step::ReceiveAndReply => {
                            let group = io.input().await.unwrap();
                            io.emit(LiveEvent::TranscriptFinal {
                                provenance: group.provenance,
                                text: LiveText::new("scripted reply").unwrap(),
                            });
                        }
                        Step::Interrupted => io.emit(LiveEvent::Interrupted),
                        Step::Delay(duration) => tokio::time::sleep(duration).await,
                        Step::Error => return Err(LiveErrorKind::ProviderFailed),
                        Step::Disconnect => return Err(LiveErrorKind::ProviderDisconnected),
                        Step::Complete => return Ok(()),
                        Step::Hang => std::future::pending::<()>().await,
                    }
                }
                Ok(())
            },
        )
        .unwrap();
    (session, drop_marker, ready)
}

fn event(session: &LiveSession) -> Option<LiveEvent> {
    runtime().block_on(async {
        tokio::time::timeout(Duration::from_secs(5), session.next_event())
            .await
            .unwrap()
    })
}

fn terminal(session: &LiveSession) -> LiveReceipt {
    loop {
        match event(session).expect("missing terminal event") {
            LiveEvent::SessionClosed { receipt } => return receipt,
            _ => continue,
        }
    }
}

#[test]
fn screen_lease_is_capped_from_each_gesture() {
    let harness = crate::tests::harness();
    let engine = &harness.engine;
    let open = UserGesture::confirmed();
    let opened_at = open.0;
    let stale = UserGesture(opened_at - Duration::from_secs(1));
    let mut request = request(LiveSessionKind::Screen, Duration::from_secs(3600));
    request.source = LiveSource::PortalScreen;
    let session = engine.open_session(request, open, || true).unwrap();
    assert_eq!(
        session.0.lock().lease.deadline(),
        opened_at + Duration::from_secs(600)
    );
    assert_eq!(
        session.renew_screen(stale, Duration::from_secs(60)),
        Err(Denial::Scope)
    );
    let initial_grant = session.0.lock().observation.as_ref().unwrap().grant();

    let renewed = UserGesture::confirmed();
    let renewed_at = renewed.0;
    session.renew_screen(renewed, Duration::MAX).unwrap();
    assert_eq!(
        session.0.lock().lease.deadline(),
        renewed_at + Duration::from_secs(600)
    );
    assert!(!engine.policy.revoke(initial_grant).unwrap());
    assert_eq!(
        session.try_send(LiveBytes::new(&[1]).unwrap()),
        Err(InputError::DisallowedSource)
    );

    assert!(session.control().revoke());
    assert_eq!(
        session.renew_screen(UserGesture::confirmed(), Duration::from_secs(5)),
        Err(Denial::Revoked)
    );
    assert_eq!(terminal(&session).reason, TerminalReason::Revoked);
}

#[test]
fn hung_provider_is_dropped_on_expiry_and_input_queue_is_purged() {
    let h = crate::tests::harness();
    let (session, dropped, ready) = scripted(&h.engine, Duration::from_millis(300), [Step::Hang]);
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    for _ in 0..4 {
        session.try_send(LiveBytes::new(&[1, 2]).unwrap()).unwrap();
    }
    assert_eq!(
        session.try_send(LiveBytes::new(&[3]).unwrap()),
        Err(InputError::Full)
    );
    let receipt = terminal(&session);
    assert_eq!(receipt.reason, TerminalReason::LeaseExpired);
    assert_eq!(receipt.usage.discarded_input, 4);
    assert_eq!(receipt.usage.input_gaps, 1);
    assert_eq!(receipt.usage.delivered_to_loopback, 0);
    assert!(dropped.load(Ordering::Acquire));
    assert!(event(&session).is_none());
    assert_eq!(
        session.try_send(LiveBytes::new(&[1]).unwrap()),
        Err(InputError::Closed)
    );
}

#[test]
fn revocation_discards_queued_output_and_is_idempotent() {
    let h = crate::tests::harness();
    let (session, dropped, _) = scripted(
        &h.engine,
        Duration::from_secs(5),
        [
            Step::Interrupted,
            Step::Interrupted,
            Step::Interrupted,
            Step::Hang,
        ],
    );
    assert!(matches!(
        event(&session),
        Some(LiveEvent::SessionCreated { .. })
    ));
    assert!(matches!(event(&session), Some(LiveEvent::Interrupted)));
    assert!(matches!(event(&session), Some(LiveEvent::Interrupted)));
    // The last event may still be getting emitted. Synchronize on the queue.
    let timeout = Instant::now() + Duration::from_secs(2);
    while session.0.lock().output.is_empty() {
        assert!(Instant::now() < timeout);
        std::thread::yield_now();
    }
    assert!(session.control().revoke());
    assert!(!session.control().revoke());
    assert!(!session.close());
    let Some(LiveEvent::SessionClosed { receipt }) = event(&session) else {
        panic!("queued output survived revocation");
    };
    assert_eq!(receipt.reason, TerminalReason::Revoked);
    assert_eq!(receipt.usage.discarded_output, 1);
    assert!(dropped.load(Ordering::Acquire));
    assert!(event(&session).is_none());
}

#[test]
fn concurrent_expiry_revoke_and_close_publish_one_terminal_record() {
    let h = crate::tests::harness();
    let (session, _, ready) = scripted(&h.engine, Duration::from_millis(500), [Step::Hang]);
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    let deadline = session.0.lock().lease.deadline();
    let barrier = Barrier::new(3);
    std::thread::scope(|scope| {
        let revoke = scope.spawn(|| {
            barrier.wait();
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            session.control().revoke()
        });
        let close = scope.spawn(|| {
            barrier.wait();
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            session.close()
        });
        barrier.wait();
        assert_eq!(terminal(&session).reason, TerminalReason::LeaseExpired);
        assert!(!revoke.join().unwrap());
        assert!(!close.join().unwrap());
    });
    assert!(event(&session).is_none());
}

#[test]
fn a_live_slot_coexists_with_the_shared_operation_gate_and_releases_on_preemption() {
    let h = crate::tests::harness();
    let engine = &h.engine;
    let operation = engine.reserve().unwrap();
    let (session, _, _) = scripted(engine, Duration::from_secs(5), [Step::Hang]);
    assert!(engine.owns(&operation));
    assert!(engine.reserve().is_err());
    let voice = request(LiveSessionKind::Audio, Duration::from_secs(5));
    assert!(matches!(
        engine.open_session(voice, UserGesture::confirmed(), || true),
        Err(LiveOpenError::Busy)
    ));
    drop(operation);
    let _chat = engine.reserve().unwrap();
    assert!(session.control().preempt());
    assert_eq!(terminal(&session).reason, TerminalReason::ResourcePreempted);
    assert!(
        engine
            .open_session(voice, UserGesture::confirmed(), || true)
            .is_ok()
    );
}

#[test]
fn cancellation_and_lost_host_health_stop_live_io() {
    let h = crate::tests::harness();
    let (session, _, _) = scripted(&h.engine, Duration::from_secs(5), [Step::Hang]);
    assert_eq!(
        session.renew_screen(UserGesture::confirmed(), Duration::from_secs(5)),
        Err(Denial::Scope)
    );
    assert!(session.control().cancel());
    assert_eq!(terminal(&session).reason, TerminalReason::Cancelled);

    let awake = Arc::new(AtomicBool::new(true));
    let host = Arc::clone(&awake);
    let session = h
        .engine
        .open_session(
            request(LiveSessionKind::Audio, Duration::from_secs(5)),
            UserGesture::confirmed(),
            move || host.load(Ordering::Acquire),
        )
        .unwrap();
    awake.store(false, Ordering::Release);
    assert_eq!(terminal(&session).reason, TerminalReason::Cancelled);
}

#[test]
fn scripted_provider_round_trip_preserves_group_provenance() {
    let h = crate::tests::harness();
    let (session, _, _) = scripted(
        &h.engine,
        Duration::from_secs(5),
        [
            Step::Delay(Duration::from_millis(10)),
            Step::ReceiveAndReply,
            Step::Hang,
        ],
    );
    session.try_send(LiveBytes::new(&[1]).unwrap()).unwrap();
    assert!(matches!(
        event(&session),
        Some(LiveEvent::SessionCreated { .. })
    ));
    let Some(LiveEvent::TranscriptFinal { provenance, text }) = event(&session) else {
        panic!("missing scripted reply");
    };
    assert_eq!(provenance.session_id, session.status().id);
    assert_eq!(provenance.kind, LiveSessionKind::Audio);
    assert_eq!(provenance.source, LiveSource::Synthetic);
    assert_eq!(provenance.sequence, 0);
    assert_eq!(text.as_str(), "scripted reply");
    session.close();
    let receipt = terminal(&session);
    assert_eq!(receipt.reason, TerminalReason::UserStopped);
    assert_eq!(receipt.usage.delivered_to_loopback, 1);
    assert_eq!(receipt.usage.transmitted_groups, 0);
    assert_eq!(receipt.provider_retention, LiveRetention::None);
}

#[test]
fn provider_failure_abrupt_disconnect_and_completion_have_typed_receipts() {
    let h = crate::tests::harness();
    for (step, reason, error) in [
        (
            Step::Error,
            TerminalReason::ProviderError,
            Some(LiveErrorKind::ProviderFailed),
        ),
        (
            Step::Disconnect,
            TerminalReason::ProviderError,
            Some(LiveErrorKind::ProviderDisconnected),
        ),
        (Step::Complete, TerminalReason::Completed, None),
    ] {
        let (session, dropped, _) = scripted(&h.engine, Duration::from_secs(5), [step]);
        let receipt = terminal(&session);
        assert_eq!(receipt.reason, reason);
        assert_eq!(receipt.provider_error, error);
        assert!(dropped.load(Ordering::Acquire));
        assert!(event(&session).is_none());
    }
}
