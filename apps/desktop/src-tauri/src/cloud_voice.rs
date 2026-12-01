//! The desktop audio of one cloud voice session: the local voice microphone
//! capture feeding the engine, and the local voice speaker output playing the
//! reply. The engine owns the grant, the connection and the turns.

pub(crate) mod commands;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use agent_core::{
    inference::{Cancellation, ErrorCode, InferenceError, Result},
    live::TerminalReason,
    synthesis::{KOKORO_PCM, Pcm},
};
use engine::{
    Engine,
    live::{
        InputError, LiveOpenError,
        cloud::{
            CloudAudio, CloudVoiceEvent, CloudVoiceGrant, CloudVoiceSession, MAX_INPUT, OUTPUT_RATE,
        },
    },
};
use zeroize::Zeroizing;

use crate::{
    captions::linux::{ARM_TIMEOUT, IndicatorHeartbeat, capture_error},
    capture::pipewire::{
        audio::{self, AudioFailure},
        playback::{Playback, PlaybackStatus},
    },
    live::SuspendGuard,
    live_voice::capture_end,
    speech_output::AudioCaptureGuard,
};

const POLL: Duration = Duration::from_millis(5);
/// One second of reply audio is taken ahead of the speaker. The rest waits in
/// the session's bounded queue.
const HELD_SAMPLES: usize = OUTPUT_RATE as usize;
// Replies are played in the format local speech already uses.
const _: () = assert!(KOKORO_PCM.sample_rate == OUTPUT_RATE);

/// The microphone the person selected, as the capture listing names it.
pub(crate) struct Microphone {
    pub(crate) graph: u32,
    pub(crate) serial: u64,
}

/// Open the granted session under the sleep guard local voice uses. The session
/// runs on a thread of its own.
pub(crate) fn open(engine: &Engine, grant: CloudVoiceGrant) -> Result<CloudVoiceSession> {
    let suspend = SuspendGuard::new().ok_or_else(|| {
        InferenceError::new(
            ErrorCode::UnsupportedCapability,
            "The desktop could not verify sleep protection.",
        )
    })?;
    engine
        .open_cloud_voice(grant, move || suspend.awake())
        .map_err(|error| {
            let code = match error {
                LiveOpenError::Busy => ErrorCode::Busy,
                LiveOpenError::Denied(_) => ErrorCode::PolicyDenied,
                _ => ErrorCode::WorkerStopped,
            };
            InferenceError::new(code, "The cloud voice session could not be authorized.")
        })
}

/// Carry the session's audio until it ends, on a thread that may block.
/// `capture` keeps every other microphone use out meanwhile, and no sample is
/// read while `paused`. Returns the failure of a local audio device, if that is
/// why it ended.
pub(crate) fn run(
    session: &CloudVoiceSession,
    microphone: Microphone,
    capture: AudioCaptureGuard,
    indicator: &IndicatorHeartbeat,
    paused: &(dyn Fn() -> bool + Sync),
    observe: impl FnMut(CloudVoiceEvent),
) -> Option<InferenceError> {
    let Microphone { graph, serial } = microphone;
    let failure = drive(
        session,
        &|| indicator.marked(),
        paused,
        move |live, copy, receive| {
            audio::capture_voice(graph, serial, live, copy, |_, samples| receive(samples))
        },
        Device::open,
        observe,
    );
    drop(capture);
    failure
}

/// What the bridge needs from a session.
trait Session: Sync {
    fn active(&self) -> bool;
    fn wants_audio(&self) -> bool;
    fn confirm_indicator(&self);
    fn send_audio(&self, samples: &[i16]) -> std::result::Result<CloudAudio, InputError>;
    fn try_event(&self) -> Option<CloudVoiceEvent>;
    /// Wait for the closing receipt, if nobody has taken it.
    fn closing_event(&self) -> Option<CloudVoiceEvent>;
    fn is_current(&self, generation: u64) -> bool;
    fn playback_drained(&self, generation: u64);
    fn playback_discarded(&self, samples: u64);
    fn source_ended(&self);
    fn revoke(&self);
    fn cancel(&self);
    fn fail(&self);
}

/// One reply's audio output. Dropping it stops the sound at once.
trait Speaker {
    fn poll(&mut self) -> Result<PlaybackStatus>;
    fn enqueue(&mut self, samples: Zeroizing<Vec<i16>>) -> Result<()>;
    fn finish(&mut self) -> Result<()>;
    /// Samples accepted and not yet handed to the output.
    fn pending(&self) -> u64;
}

impl Session for CloudVoiceSession {
    fn active(&self) -> bool {
        self.control().is_active()
    }
    fn wants_audio(&self) -> bool {
        self.wants_audio()
    }
    fn confirm_indicator(&self) {
        self.confirm_indicator();
    }
    fn send_audio(&self, samples: &[i16]) -> std::result::Result<CloudAudio, InputError> {
        self.send_audio(samples)
    }
    fn try_event(&self) -> Option<CloudVoiceEvent> {
        self.try_event()
    }
    fn closing_event(&self) -> Option<CloudVoiceEvent> {
        tauri::async_runtime::block_on(self.next_event())
    }
    fn is_current(&self, generation: u64) -> bool {
        self.is_current(generation)
    }
    fn playback_drained(&self, generation: u64) {
        self.playback_drained(generation);
    }
    fn playback_discarded(&self, samples: u64) {
        self.playback_discarded(samples);
    }
    fn source_ended(&self) {
        self.control().source_ended();
    }
    fn revoke(&self) {
        self.control().revoke();
    }
    fn cancel(&self) {
        self.control().cancel();
    }
    fn fail(&self) {
        self.control().fail();
    }
}

/// A local voice playback stream.
struct Device {
    playback: Playback,
    cancel: Cancellation,
}

impl Device {
    fn open() -> Result<Self> {
        let cancel = Cancellation::default();
        Ok(Self {
            playback: Playback::open(KOKORO_PCM, cancel.clone())?,
            cancel,
        })
    }
}

impl Speaker for Device {
    fn poll(&mut self) -> Result<PlaybackStatus> {
        self.playback.poll(&self.cancel, false)
    }
    fn enqueue(&mut self, samples: Zeroizing<Vec<i16>>) -> Result<()> {
        self.playback.enqueue(Pcm {
            samples,
            format: KOKORO_PCM,
        })
    }
    fn finish(&mut self) -> Result<()> {
        self.playback.finish()
    }
    fn pending(&self) -> u64 {
        self.playback.pending_frames()
    }
}

impl Drop for Device {
    /// Silences the stream's callback before the stream is torn down.
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct Reply<P> {
    generation: u64,
    speaker: P,
    /// Taken from the session and waiting for the speaker.
    held: Zeroizing<Vec<i16>>,
    /// All of the reply has arrived.
    complete: bool,
    finishing: bool,
}

/// Plays one reply at a time.
struct Player<P> {
    reply: Option<Reply<P>>,
}

fn held_buffer() -> Zeroizing<Vec<i16>> {
    // Room for one more piece past the limit, so it never reallocates and
    // leaves an uncleared copy behind.
    Zeroizing::new(Vec::with_capacity(HELD_SAMPLES * 2))
}

impl<P: Speaker> Player<P> {
    /// Stop the sound now and tell the session what will not be heard.
    fn stop(&mut self, session: &impl Session) {
        if let Some(reply) = self.reply.take() {
            let unplayed = reply.held.len() as u64 + reply.speaker.pending();
            drop(reply.speaker);
            session.playback_discarded(unplayed);
        }
    }

    fn step(
        &mut self,
        session: &impl Session,
        open: &mut impl FnMut() -> Result<P>,
        observe: &mut impl FnMut(CloudVoiceEvent),
    ) -> Result<()> {
        // Checked first: an interruption must not wait behind queued events.
        if self
            .reply
            .as_ref()
            .is_some_and(|reply| !session.is_current(reply.generation))
        {
            self.stop(session);
        }
        while self
            .reply
            .as_ref()
            .is_none_or(|reply| reply.held.len() < HELD_SAMPLES)
        {
            let Some(event) = session.try_event() else {
                break;
            };
            match event {
                CloudVoiceEvent::Audio {
                    generation,
                    samples,
                } => {
                    if !session.is_current(generation) {
                        session.playback_discarded(samples.len() as u64);
                        continue;
                    }
                    if self
                        .reply
                        .as_ref()
                        .is_some_and(|reply| reply.generation != generation)
                    {
                        self.stop(session);
                    }
                    let reply = match &mut self.reply {
                        Some(reply) => reply,
                        empty => empty.insert(Reply {
                            generation,
                            speaker: open()?,
                            held: held_buffer(),
                            complete: false,
                            finishing: false,
                        }),
                    };
                    reply.held.extend_from_slice(&samples);
                }
                CloudVoiceEvent::ResponseFinished { generation } => match &mut self.reply {
                    Some(reply) if reply.generation == generation => reply.complete = true,
                    // Nothing of it is waiting to be heard.
                    _ => session.playback_drained(generation),
                },
                event => observe(event),
            }
        }
        let Some(reply) = &mut self.reply else {
            return Ok(());
        };
        let status = reply.speaker.poll()?;
        if status.ready_for_segment && !reply.held.is_empty() {
            let segment = std::mem::replace(&mut reply.held, held_buffer());
            reply.speaker.enqueue(segment)?;
        } else if status.ready_for_segment && reply.complete && !reply.finishing {
            reply.speaker.finish()?;
            reply.finishing = true;
        } else if reply.finishing && status.drained {
            session.playback_drained(reply.generation);
            self.reply = None;
        }
        Ok(())
    }
}

/// Run capture and playback until the session ends. Returns the failure of a
/// local audio device, if that is why it ended.
fn drive<P: Speaker>(
    session: &impl Session,
    indicator: &(dyn Fn() -> bool + Sync),
    paused: &(dyn Fn() -> bool + Sync),
    capture: impl FnOnce(
        &dyn Fn() -> bool,
        Arc<AtomicBool>,
        &mut dyn FnMut(&[i16]),
    ) -> std::result::Result<(), AudioFailure>
    + Send,
    mut open: impl FnMut() -> Result<P>,
    mut observe: impl FnMut(CloudVoiceEvent),
) -> Option<InferenceError> {
    let started = Instant::now();
    let shown = AtomicBool::new(false);
    // Whether the session may go on. The indicator has a short time to
    // appear, and from then on it has to stay.
    let watch = || {
        if !session.active() {
            return false;
        }
        if indicator() {
            if !shown.swap(true, Ordering::AcqRel) {
                session.confirm_indicator();
            }
        } else if shown.load(Ordering::Acquire) || started.elapsed() >= ARM_TIMEOUT {
            session.revoke();
            return false;
        }
        true
    };
    let listening = || session.wants_audio() && !paused();
    let copy = Arc::new(AtomicBool::new(false));
    let failure = std::thread::scope(|scope| {
        let source = scope.spawn(|| {
            // The microphone is not opened until the server has accepted the
            // session, so a connection that fails never touches it.
            while watch() {
                if !shown.load(Ordering::Acquire) || !listening() {
                    std::thread::sleep(POLL);
                    continue;
                }
                let live = || {
                    let running = watch();
                    copy.store(running && listening(), Ordering::Release);
                    running
                };
                let result = capture(&live, copy.clone(), &mut |samples| {
                    if paused() {
                        return;
                    }
                    for chunk in samples.chunks(MAX_INPUT) {
                        // Refused only once the session has ended.
                        if session.send_audio(chunk).is_err() {
                            break;
                        }
                    }
                });
                copy.store(false, Ordering::Release);
                let failed = result.err().filter(|_| session.active());
                match failed {
                    Some(failure) => end_for(session, failure),
                    // Capture has no other way to stop a live session.
                    None if session.active() => session.fail(),
                    None => {}
                }
                return failed.map(capture_error);
            }
            None
        });
        let mut player = Player { reply: None };
        let mut failure = None;
        while watch() {
            if let Err(error) = player.step(session, &mut open, &mut observe) {
                session.fail();
                failure = Some(error);
                break;
            }
            if source.is_finished() && session.active() {
                // It ends the session before returning, so it panicked.
                session.fail();
            }
            std::thread::sleep(POLL);
        }
        player.stop(session);
        match source.join() {
            Ok(captured) => failure.or(captured),
            Err(_) => Some(InferenceError::new(
                ErrorCode::WorkerStopped,
                "Microphone capture stopped unexpectedly.",
            )),
        }
    });
    if let Some(event) = session.closing_event() {
        observe(event);
    }
    failure
}

/// The same ending local voice gives each capture failure.
fn end_for(session: &impl Session, failure: AudioFailure) {
    match capture_end(failure).0 {
        TerminalReason::SourceEnded => session.source_ended(),
        TerminalReason::Revoked => session.revoke(),
        TerminalReason::Cancelled => session.cancel(),
        _ => session.fail(),
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::Mutex, thread, thread::JoinHandle};

    use super::*;

    mod pipewire_graph;

    #[derive(Default)]
    struct FakeState {
        events: VecDeque<CloudVoiceEvent>,
        current: Option<u64>,
        wants: bool,
        closing_taken: bool,
        ended: Option<&'static str>,
        confirmed: u32,
        sent: Vec<usize>,
        /// Samples sent that were clearly not silence.
        loud: usize,
        drained: Vec<u64>,
        discarded: u64,
    }

    #[derive(Default)]
    struct Fake(Mutex<FakeState>);

    impl Fake {
        fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
            self.0.lock().unwrap()
        }

        fn end(&self, how: &'static str) {
            self.state().ended.get_or_insert(how);
        }

        fn audio(&self, generation: u64, samples: usize) {
            let mut state = self.state();
            state.current = Some(generation);
            state.events.push_back(CloudVoiceEvent::Audio {
                generation,
                samples: Zeroizing::new(vec![7; samples]),
            });
        }

        fn push(&self, event: CloudVoiceEvent) {
            self.state().events.push_back(event);
        }
    }

    impl Session for Arc<Fake> {
        fn active(&self) -> bool {
            self.state().ended.is_none()
        }
        fn wants_audio(&self) -> bool {
            let state = self.state();
            state.ended.is_none() && state.wants
        }
        fn confirm_indicator(&self) {
            self.state().confirmed += 1;
        }
        fn send_audio(&self, samples: &[i16]) -> std::result::Result<CloudAudio, InputError> {
            let mut state = self.state();
            state.sent.push(samples.len());
            state.loud += samples.iter().filter(|s| s.unsigned_abs() > 1000).count();
            Ok(CloudAudio::default())
        }
        fn try_event(&self) -> Option<CloudVoiceEvent> {
            let mut state = self.state();
            if state.ended.is_some() {
                return None;
            }
            state.events.pop_front()
        }
        fn closing_event(&self) -> Option<CloudVoiceEvent> {
            // The fake has no receipt: `Connected` stands for `Closed`.
            (!std::mem::replace(&mut self.state().closing_taken, true))
                .then_some(CloudVoiceEvent::Connected)
        }
        fn is_current(&self, generation: u64) -> bool {
            let state = self.state();
            state.ended.is_none() && state.current == Some(generation)
        }
        fn playback_drained(&self, generation: u64) {
            self.state().drained.push(generation);
        }
        fn playback_discarded(&self, samples: u64) {
            self.state().discarded += samples;
        }
        fn source_ended(&self) {
            self.end("source_ended");
        }
        fn revoke(&self) {
            self.end("revoked");
        }
        fn cancel(&self) {
            self.end("cancelled");
        }
        fn fail(&self) {
            self.end("failed");
        }
    }

    #[derive(Default)]
    struct Output {
        opened: u32,
        dropped: u32,
        enqueued: Vec<usize>,
        finished: u32,
        busy: bool,
        pending: u64,
        drained: bool,
        broken: bool,
    }

    struct FakeSpeaker(Arc<Mutex<Output>>);

    impl Speaker for FakeSpeaker {
        fn poll(&mut self) -> Result<PlaybackStatus> {
            let output = self.0.lock().unwrap();
            if output.broken {
                return Err(InferenceError::new(
                    ErrorCode::ProviderUnavailable,
                    "The audio output was disconnected.",
                ));
            }
            Ok(PlaybackStatus {
                ready_for_segment: !output.busy && output.finished == 0,
                started: !output.enqueued.is_empty(),
                paused: false,
                drained: output.drained,
            })
        }
        fn enqueue(&mut self, samples: Zeroizing<Vec<i16>>) -> Result<()> {
            let mut output = self.0.lock().unwrap();
            assert!(!output.busy, "a segment was already queued");
            output.enqueued.push(samples.len());
            Ok(())
        }
        fn finish(&mut self) -> Result<()> {
            self.0.lock().unwrap().finished += 1;
            Ok(())
        }
        fn pending(&self) -> u64 {
            self.0.lock().unwrap().pending
        }
    }

    impl Drop for FakeSpeaker {
        fn drop(&mut self) {
            self.0.lock().unwrap().dropped += 1;
        }
    }

    #[derive(Default)]
    struct Mic {
        opened: bool,
        closed: bool,
        gate: bool,
        feed: VecDeque<usize>,
        fail: Option<AudioFailure>,
    }

    struct Rig {
        session: Arc<Fake>,
        output: Arc<Mutex<Output>>,
        mic: Arc<Mutex<Mic>>,
        shown: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
        observed: Arc<Mutex<Vec<&'static str>>>,
        run: JoinHandle<Option<InferenceError>>,
    }

    fn start(shown: bool) -> Rig {
        let session = Arc::new(Fake::default());
        let output = Arc::new(Mutex::new(Output::default()));
        let mic = Arc::new(Mutex::new(Mic::default()));
        let shown = Arc::new(AtomicBool::new(shown));
        let paused = Arc::new(AtomicBool::new(false));
        let observed = Arc::new(Mutex::new(Vec::new()));
        let run = {
            let (session, output, mic) = (session.clone(), output.clone(), mic.clone());
            let (shown, observed) = (shown.clone(), observed.clone());
            let paused = paused.clone();
            thread::spawn(move || {
                drive(
                    &session,
                    &|| shown.load(Ordering::Acquire),
                    &|| paused.load(Ordering::Acquire),
                    |live, copy, receive| {
                        mic.lock().unwrap().opened = true;
                        let result = loop {
                            if !live() {
                                break Err(AudioFailure::Cancelled);
                            }
                            let next = {
                                let mut mic = mic.lock().unwrap();
                                if let Some(failure) = mic.fail {
                                    break Err(failure);
                                }
                                mic.gate = copy.load(Ordering::Acquire);
                                if mic.gate { mic.feed.pop_front() } else { None }
                            };
                            if let Some(length) = next {
                                receive(&vec![1; length]);
                            }
                            thread::sleep(Duration::from_millis(1));
                        };
                        mic.lock().unwrap().closed = true;
                        result
                    },
                    || {
                        let mut state = output.lock().unwrap();
                        state.opened += 1;
                        state.finished = 0;
                        state.drained = false;
                        Ok(FakeSpeaker(output.clone()))
                    },
                    |event| {
                        observed.lock().unwrap().push(match event {
                            CloudVoiceEvent::Connected => "connected",
                            CloudVoiceEvent::Text { .. } => "text",
                            CloudVoiceEvent::Audio { .. } => "audio",
                            CloudVoiceEvent::ResponseFinished { .. } => "finished",
                            CloudVoiceEvent::Interrupted { .. } => "interrupted",
                            CloudVoiceEvent::Closed(_) => "closed",
                        });
                    },
                )
            })
        };
        Rig {
            session,
            output,
            mic,
            shown,
            paused,
            observed,
            run,
        }
    }

    impl Rig {
        fn output(&self) -> std::sync::MutexGuard<'_, Output> {
            self.output.lock().unwrap()
        }

        fn mic(&self) -> std::sync::MutexGuard<'_, Mic> {
            self.mic.lock().unwrap()
        }

        fn finish(self) -> Option<InferenceError> {
            self.session.end("user");
            until(|| self.run.is_finished());
            self.run.join().unwrap()
        }
    }

    fn until(done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Long enough for many polls of the bridge.
    fn settle() {
        thread::sleep(Duration::from_millis(60));
    }

    #[test]
    fn the_microphone_stays_closed_until_the_session_listens() {
        let rig = start(true);
        until(|| rig.session.state().confirmed == 1);
        settle();
        assert!(!rig.mic().opened);
        rig.session.state().wants = true;
        until(|| rig.mic().opened);
        assert_eq!(rig.session.state().confirmed, 1);
        rig.finish();
    }

    #[test]
    fn nothing_starts_without_the_indicator_and_it_must_appear_in_time() {
        let rig = start(false);
        rig.session.state().wants = true;
        settle();
        assert_eq!(rig.session.state().confirmed, 0);
        assert!(!rig.mic().opened);
        thread::sleep(ARM_TIMEOUT);
        until(|| rig.run.is_finished());
        assert_eq!(rig.session.state().ended, Some("revoked"));
        assert!(!rig.mic().opened);
    }

    #[test]
    fn losing_the_indicator_revokes_and_closes_the_microphone() {
        let rig = start(true);
        rig.session.state().wants = true;
        until(|| rig.mic().opened);
        rig.shown.store(false, Ordering::Release);
        until(|| rig.run.is_finished());
        assert_eq!(rig.session.state().ended, Some("revoked"));
        assert!(rig.mic().closed);
    }

    #[test]
    fn capture_is_gated_by_the_session_and_sent_in_bounded_chunks() {
        let rig = start(true);
        rig.session.state().wants = true;
        until(|| rig.mic().gate);
        rig.mic().feed.push_back(MAX_INPUT * 2 + 3);
        until(|| rig.session.state().sent.len() == 3);
        assert_eq!(rig.session.state().sent, [MAX_INPUT, MAX_INPUT, 3]);
        rig.session.state().wants = false;
        until(|| !rig.mic().gate);
        assert!(!rig.mic().closed);
        rig.finish();
    }

    #[test]
    fn while_paused_the_microphone_is_neither_opened_nor_read() {
        let rig = start(true);
        rig.paused.store(true, Ordering::Release);
        rig.session.state().wants = true;
        settle();
        assert!(!rig.mic().opened);
        rig.paused.store(false, Ordering::Release);
        until(|| rig.mic().gate);
        rig.paused.store(true, Ordering::Release);
        until(|| !rig.mic().gate);
        rig.mic().feed.push_back(480);
        settle();
        assert!(rig.session.state().sent.is_empty());
        // The stream and the session stay, so a renewal can continue them.
        assert!(!rig.mic().closed);
        assert_eq!(rig.session.state().ended, None);
        rig.paused.store(false, Ordering::Release);
        until(|| rig.session.state().sent == [480]);
        rig.finish();
    }

    #[test]
    fn a_reply_is_played_and_reported_once_it_has_drained() {
        let rig = start(true);
        rig.session.audio(1, 480);
        until(|| rig.output().enqueued == [480]);
        rig.session
            .push(CloudVoiceEvent::ResponseFinished { generation: 1 });
        until(|| rig.output().finished == 1);
        settle();
        assert!(rig.session.state().drained.is_empty());
        rig.output().drained = true;
        until(|| rig.session.state().drained == [1]);
        until(|| rig.output().dropped == 1);
        assert_eq!(rig.session.state().discarded, 0);
        rig.finish();
    }

    #[test]
    fn audio_waiting_behind_the_speaker_is_joined_into_the_next_segment() {
        let rig = start(true);
        rig.session.audio(1, 100);
        until(|| rig.output().enqueued == [100]);
        rig.output().busy = true;
        rig.session.audio(1, 200);
        rig.session.audio(1, 300);
        until(|| rig.session.state().events.is_empty());
        rig.output().busy = false;
        until(|| rig.output().enqueued == [100, 500]);
        assert_eq!(rig.output().opened, 1);
        rig.finish();
    }

    #[test]
    fn only_a_bounded_amount_of_audio_is_taken_ahead_of_the_speaker() {
        let rig = start(true);
        rig.session.audio(1, 10);
        until(|| rig.output().enqueued == [10]);
        rig.output().busy = true;
        for _ in 0..5 {
            rig.session.audio(1, OUTPUT_RATE as usize / 2);
        }
        settle();
        assert_eq!(rig.session.state().events.len(), 3);
        rig.finish();
    }

    #[test]
    fn an_interrupted_reply_stops_at_once_and_the_rest_is_counted() {
        let rig = start(true);
        rig.session.audio(1, 1000);
        until(|| rig.output().enqueued == [1000]);
        {
            let mut output = rig.output();
            output.busy = true;
            output.pending = 600;
        }
        rig.session.audio(1, 40);
        until(|| rig.session.state().events.is_empty());
        rig.session.state().current = None;
        until(|| rig.output().dropped == 1);
        until(|| rig.session.state().discarded == 640);
        assert!(rig.session.state().drained.is_empty());
        rig.finish();
    }

    #[test]
    fn a_newer_reply_replaces_the_one_playing() {
        let rig = start(true);
        rig.session.audio(1, 100);
        until(|| rig.output().enqueued == [100]);
        rig.session.audio(2, 200);
        until(|| rig.output().enqueued == [100, 200]);
        {
            let output = rig.output();
            assert_eq!((output.opened, output.dropped), (2, 1));
        }
        rig.finish();
    }

    #[test]
    fn audio_of_a_reply_that_is_no_longer_current_is_never_played() {
        let rig = start(true);
        rig.session.push(CloudVoiceEvent::Audio {
            generation: 1,
            samples: Zeroizing::new(vec![1; 25]),
        });
        until(|| rig.session.state().discarded == 25);
        assert_eq!(rig.output().opened, 0);
        rig.finish();
    }

    #[test]
    fn a_reply_without_audio_is_reported_as_played() {
        let rig = start(true);
        rig.session
            .push(CloudVoiceEvent::ResponseFinished { generation: 3 });
        until(|| rig.session.state().drained == [3]);
        assert_eq!(rig.output().opened, 0);
        rig.finish();
    }

    #[test]
    fn ending_the_session_stops_playback_and_delivers_the_closing_event_once() {
        let rig = start(true);
        rig.session.push(CloudVoiceEvent::Text {
            generation: 1,
            text: Zeroizing::new("hello".into()),
        });
        rig.session.audio(1, 1000);
        until(|| rig.output().enqueued == [1000]);
        rig.output().pending = 1000;
        let (session, output, observed) = (
            rig.session.clone(),
            rig.output.clone(),
            rig.observed.clone(),
        );
        assert!(rig.finish().is_none());
        assert_eq!(output.lock().unwrap().dropped, 1);
        assert_eq!(session.state().discarded, 1000);
        assert_eq!(*observed.lock().unwrap(), ["text", "connected"]);
    }

    #[test]
    fn a_broken_speaker_ends_the_session() {
        let rig = start(true);
        rig.output().broken = true;
        rig.session.audio(1, 100);
        until(|| rig.run.is_finished());
        assert_eq!(rig.session.state().ended, Some("failed"));
        let error = rig.run.join().unwrap().expect("the output failure");
        assert_eq!(error.message, "The audio output was disconnected.");
    }

    #[test]
    fn a_lost_microphone_ends_the_session_as_the_local_voice_mapping_says() {
        for (failure, ended) in [
            (AudioFailure::Disconnected, "source_ended"),
            (AudioFailure::RouteUnverified, "revoked"),
            (AudioFailure::Cancelled, "cancelled"),
            (AudioFailure::MissingSamples, "failed"),
        ] {
            let rig = start(true);
            rig.session.state().wants = true;
            until(|| rig.mic().opened);
            rig.mic().fail = Some(failure);
            until(|| rig.run.is_finished());
            assert_eq!(rig.session.state().ended, Some(ended), "{failure:?}");
            assert!(rig.run.join().unwrap().is_some());
        }
    }
}
