use std::{
    cell::RefCell,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use agent_core::{
    audio::{CAPTURE_RATE, CapturedAudio, SpeechText, microphone_labels},
    chat::{GenerationState, MessageId, assistant_answer},
    classification::{Classified, Labels, TRANSCRIPT},
    inference::{Cancellation, ErrorCode, InferenceError, Result},
    synthesis::{KOKORO_PCM, SpeechSegment, SynthesisInput, Synthesizer},
};
use engine::{
    Engine,
    chat::{ChatEvent, ChatEventSink, VoiceOutput},
    live::{
        UserGesture,
        voice::{Utterance, VoicePhase, VoiceTurn},
        watch::{FrameState, ScreenWatch},
    },
    synthesis::{
        KOKORO_VOICES, LocalSynthesis, SpokenText, ready_sentence, segments, speech_input,
    },
};
use tokio::sync::Notify;
use zeroize::Zeroizing;

use crate::{
    capture::pipewire::playback::{Playback, PlaybackStatus},
    kokoro_process::{KokoroAssets, KokoroProcess, Spawned, cancelled},
    live::SharedScreen,
    speech_output::SpeechDesk,
    speech_process::WhisperProcess,
};

use super::{POLL, Run};

/// The transcript of one utterance, with the classes of the microphone.
fn transcribe(
    gate: &VoiceTurn<'_>,
    utterance: Utterance,
    cancel: &Cancellation,
) -> Result<(SpeechText, Labels)> {
    let Utterance {
        mut samples,
        trailing_silence,
    } = utterance;
    // Preserve a short acoustic tail, but don't send the entire endpoint
    // delay to Whisper as audio to decode.
    let trim = trailing_silence.saturating_sub(Duration::from_millis(200));
    let trim_samples = (trim.as_millis() as usize) * CAPTURE_RATE / 1000;
    let retained = samples.len() - trim_samples;
    zeroize::Zeroize::zeroize(&mut samples[retained..]);
    samples.truncate(retained);
    let file = gate.recognition_file(cancel)?;
    gate.transcribe(
        CapturedAudio {
            samples,
            sample_rate: CAPTURE_RATE,
            channels: 1,
            labels: microphone_labels(),
        },
        &WhisperProcess::LiveTurn(&file),
        cancel.clone(),
    )
}

pub(super) fn process(
    run: &Arc<Run>,
    engine: &Engine,
    speech: &SpeechDesk,
    utterance: Utterance,
    cancel: &Cancellation,
    screen: &dyn Fn() -> Option<SharedScreen>,
) -> Result<()> {
    let gate = engine.reserve_voice_turn(&run.lease)?;
    if run.state().screen.in_turn {
        let heard = transcribe(&gate, utterance, cancel).map(|(text, labels)| {
            Classified::derived(Zeroizing::new(text.text), [&labels], TRANSCRIPT)
        });
        // Looked up now: watching may have begun or ended since the turn did.
        let shared = screen();
        // Kokoro takes about two seconds to load, and the answer is read only
        // once it exists. Load it now, inside this turn, while the screen part
        // runs. Nothing is synthesized and no text is involved. It is dropped
        // unused if the turn ends without an answer to read.
        let understood = heard
            .as_ref()
            .is_ok_and(|heard| heard.value().chars().any(char::is_alphanumeric));
        let stop = Cancellation::default();
        return std::thread::scope(|scope| {
            let (hand_over, warmed) = std::sync::mpsc::channel();
            if understood {
                scope.spawn(|| warm_speech(&gate, speech, cancel, &stop, hand_over));
            } else {
                drop(hand_over);
            }
            let result = answer_from_screen(
                run,
                engine,
                &gate,
                shared.as_ref().and_then(SharedScreen::watch),
                heard,
                cancel,
                &mut |text| {
                    // A worker that failed to start leaves nothing to receive.
                    let warm = warmed.recv().ok();
                    let mut text = Some(text);
                    guarded(|| {
                        speak(run, engine, &gate, speech, cancel, warm, &mut || {
                            Ok(text.take().map_or(Next::Done, Next::Say))
                        })
                    })
                },
            );
            stop.cancel();
            result
        });
    }
    gate.check_model()?;
    let (text, labels) = match transcribe(&gate, utterance, cancel) {
        Err(error) if error.code == ErrorCode::Cancelled && cancel.is_cancelled() => return Ok(()),
        result => result?,
    };
    if cancel.is_cancelled() {
        return Ok(());
    }
    let existing = run.state().conversation_id;
    let id = gate.conversation(existing)?;
    {
        let mut state = run.state();
        state.conversation_id = Some(id);
        state.transcript = text.text.clone();
        #[cfg(test)]
        {
            state.metrics.transcript_ms = Some(super::epoch_ms());
        }
    }
    let content = Classified::derived(text.text, [&labels], TRANSCRIPT);
    let output = Arc::new(Output::new(run.clone()));
    std::thread::scope(|scope| {
        let synthesis = scope.spawn(|| {
            let result = guarded(|| {
                let mut read = 0;
                speak(run, engine, &gate, speech, cancel, None, &mut || {
                    let finished = output.generation_done.load(Ordering::Acquire);
                    let Some((message, labels, sentence)) = output.sentence(&mut read, finished)
                    else {
                        return Ok(if finished { Next::Done } else { Next::Wait });
                    };
                    match engine.spoken_voice_sentence(&sentence, message, &labels) {
                        Err(error) if error.code == ErrorCode::InvalidConfig => Ok(Next::Skip),
                        result => result.map(Next::Say),
                    }
                })
            });
            let mut state = run.state();
            if result.is_ok() && state.activity.phase != VoicePhase::Interrupting {
                state.activity.phase = VoicePhase::Finishing;
                run.allow_samples(&state);
            }
            if result.is_err() {
                cancel.cancel();
            }
            output.playback_done.store(true, Ordering::Release);
            output.drained.notify_one();
            result
        });
        let reply =
            tauri::async_runtime::block_on(gate.reply(id, content, output.clone(), cancel.clone()));
        if reply.is_err() {
            cancel.cancel();
        }
        let spoken = synthesis.join().map_err(|_| {
            InferenceError::new(
                ErrorCode::WorkerStopped,
                "Local speech playback stopped unexpectedly.",
            )
        })?;
        if let Err(error) = spoken
            && error.code != ErrorCode::Cancelled
        {
            return Err(error);
        }
        match reply {
            Ok(message) if message.state == GenerationState::Failed => Err(InferenceError::new(
                ErrorCode::GenerationFailed,
                "The local Chat model returned no answer.",
            )),
            Err(error) if error.code == ErrorCode::Cancelled && cancel.is_cancelled() => Ok(()),
            result => result.map(|_| ()),
        }
    })
}

#[derive(Default)]
struct Answer {
    message: Option<MessageId>,
    labels: Option<Labels>,
    text: Zeroizing<String>,
}

struct Output {
    run: Arc<Run>,
    text: Mutex<Answer>,
    generation_done: AtomicBool,
    playback_done: AtomicBool,
    drained: Notify,
}

impl Output {
    fn new(run: Arc<Run>) -> Self {
        Self {
            run,
            text: Mutex::new(Answer::default()),
            generation_done: AtomicBool::new(false),
            playback_done: AtomicBool::new(false),
            drained: Notify::new(),
        }
    }

    fn sentence(
        &self,
        read: &mut usize,
        finished: bool,
    ) -> Option<(MessageId, Labels, Zeroizing<String>)> {
        let answer = self.text.lock().expect("voice answer output");
        let message = answer.message?;
        let labels = answer.labels.as_ref()?;
        let (sentence, consumed) =
            ready_sentence(assistant_answer(&answer.text).get(*read..)?, finished)?;
        *read += consumed;
        Some((message, labels.clone(), Zeroizing::new(sentence.to_owned())))
    }
}

impl ChatEventSink for Output {
    fn send(&self, event: ChatEvent) {
        let mut answer = self.text.lock().expect("voice answer output");
        match event {
            ChatEvent::Started { assistant, .. } => answer.message = Some(assistant.id),
            ChatEvent::Delta { text, .. } => {
                answer.text.push_str(&text);
                let visible = assistant_answer(&answer.text);
                let mut state = self.run.state();
                #[cfg(test)]
                {
                    state
                        .metrics
                        .first_token_ms
                        .get_or_insert_with(super::epoch_ms);
                }
                if state.answer != visible {
                    state.answer.clear();
                    state.answer.push_str(visible);
                }
            }

            _ => {}
        }
    }
}

impl VoiceOutput for Output {
    fn fitted(&self, labels: Labels) {
        self.text.lock().expect("voice answer output").labels = Some(labels);
    }

    // Only the speech buffer shrinks; the screen and saved text are separate.
    fn capped(&self, speakable: usize) {
        self.text
            .lock()
            .expect("voice answer output")
            .text
            .truncate(speakable);
    }

    fn drain(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {
            #[cfg(test)]
            {
                self.run.state().metrics.decode_done = true;
            }
            self.generation_done.store(true, Ordering::Release);
            while !self.playback_done.load(Ordering::Acquire) {
                self.drained.notified().await;
            }
        })
    }
}

/// Synthesize one segment of a spoken reply. A segment with words the voice
/// can't read is counted and returns `None`, so the reply carries on. Every
/// synthesis failure is still returned and ends the session.
pub(super) fn voice_segment(
    run: &Run,
    synthesis: &mut LocalSynthesis<'_>,
    provider: &mut dyn Synthesizer,
    input: SynthesisInput,
) -> Result<Option<SpeechSegment>> {
    if !provider.can_pronounce(input.text.value()) {
        run.skip_segment();
        return Ok(None);
    }
    synthesis.segment(provider, input).map(Some)
}

/// Answer one voice turn from the screen. The transcript is the question,
/// untrusted data. The local Chat model is not used and nothing is written to
/// Chat. The screen model answers first and its answer is spoken after, both
/// inside `gate`. A question that isn't understood is not asked, and a screen
/// part that fails leaves the session listening.
fn answer_from_screen(
    run: &Run,
    engine: &Engine,
    gate: &VoiceTurn<'_>,
    watch: Option<&ScreenWatch>,
    heard: Result<Classified<Zeroizing<String>>>,
    cancel: &Cancellation,
    say: &mut dyn FnMut(SpokenText) -> Result<()>,
) -> Result<()> {
    // Speech that couldn't be transcribed at all ends the session, as it does
    // in any turn. Silence and wordless speech are only not understood.
    let broken = heard
        .as_ref()
        .err()
        .filter(|error| !matches!(error.code, ErrorCode::InvalidConfig | ErrorCode::Cancelled))
        .map(|error| InferenceError::new(error.code, error.message.clone()));
    let key = heard
        .as_ref()
        .ok()
        .map(|heard| heard.value().trim())
        .filter(|question| question.chars().any(char::is_alphanumeric))
        .map(|question| run.screen_asked(question));
    let reply = gate.ask_screen(
        watch,
        // The switch the user turned on is their asking.
        UserGesture::confirmed(),
        heard,
        cancel.clone(),
        &mut |piece| {
            if let Some(key) = key {
                run.screen_piece(key, piece.value());
            }
            Ok(())
        },
    );
    let changing = reply.receipt.frame == Some(FrameState::Changing);
    let answer = match reply.answer {
        Ok(answer) => answer,
        Err(error) => {
            if let Some(broken) = broken {
                return Err(broken);
            }
            run.screen_unanswered(
                key,
                reply.receipt.refusal.is_some(),
                cancel.is_cancelled(),
                changing,
                error.message,
            );
            return Ok(());
        }
    };
    if let Some(key) = key {
        run.screen_answered(
            key,
            answer.text.value(),
            answer.cut,
            answer.image_only,
            changing,
        );
    }
    if cancel.is_cancelled() {
        return Ok(());
    }
    let text = match engine.spoken_screen_answer(&answer.text, answer.cut) {
        // Nothing in it can be read aloud.
        Err(error) if error.code == ErrorCode::InvalidConfig => return Ok(()),
        result => result?,
    };
    match say(text) {
        Err(error) if error.code == ErrorCode::Cancelled => Ok(()),
        result => result,
    }
}

/// A panic in speech or playback ends the turn with an error.
fn guarded(speak: impl FnOnce() -> Result<()>) -> Result<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(speak)).unwrap_or_else(|_| {
        Err(InferenceError::new(
            ErrorCode::WorkerStopped,
            "Local speech playback stopped unexpectedly.",
        ))
    })
}

/// What there is to read aloud now.
enum Next {
    Say(SpokenText),
    /// Text with nothing to say in it.
    Skip,
    Wait,
    Done,
}

/// A started Kokoro worker and the assets it was started with.
struct Warm {
    assets: Arc<KokoroAssets>,
    spawned: Spawned,
}

/// Start Kokoro ahead of its text and pass it to the turn. Any failure, or a
/// stop, only means the worker is started when the text arrives, as it always
/// was. The worker dies with the thread that started it, so this thread stays
/// until the turn ends and `stop` is raised.
fn warm_speech(
    gate: &VoiceTurn<'_>,
    speech: &SpeechDesk,
    turn: &Cancellation,
    stop: &Cancellation,
    hand_over: std::sync::mpsc::Sender<Warm>,
) {
    let Ok(assets) = speech.voice_assets(gate, stop) else {
        return;
    };
    let mut tick = || {
        if turn.is_cancelled() {
            Err(cancelled())
        } else {
            Ok(())
        }
    };
    let Ok(spawned) = KokoroProcess::spawn(&assets, stop, &mut tick) else {
        return;
    };
    if hand_over.send(Warm { assets, spawned }).is_err() {
        return;
    }
    drop(hand_over);
    while !stop.is_cancelled() {
        std::thread::sleep(POLL);
    }
}

fn speak(
    run: &Run,
    engine: &Engine,
    gate: &VoiceTurn<'_>,
    speech: &SpeechDesk,
    cancel: &Cancellation,
    warm: Option<Warm>,
    next: &mut dyn FnMut() -> Result<Next>,
) -> Result<()> {
    let playback = RefCell::new(None::<Playback>);
    let poll = || -> Result<Option<PlaybackStatus>> {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        if let Err(error) = gate.check_lease() {
            cancel.cancel();
            return Err(error);
        }
        let status = playback
            .borrow_mut()
            .as_mut()
            .map(|player| player.poll(cancel, false))
            .transpose()?;
        if status.as_ref().is_some_and(|status| status.started) {
            let mut state = run.state();
            if state.activity.phase == VoicePhase::Thinking && !cancel.is_cancelled() {
                state.activity.phase = VoicePhase::Speaking;
                #[cfg(test)]
                {
                    state.metrics.playback_ms = Some(super::epoch_ms());
                }
                run.allow_samples(&state);
            }
        }
        Ok(status)
    };
    #[cfg(test)]
    {
        run.state().metrics.speak_ms = Some(super::epoch_ms());
    }
    // A worker started while the screen was being read is used if it came up
    // for the assets that are cached now; otherwise the usual start.
    let (assets, warm) = match warm {
        Some(Warm { assets, spawned }) => (assets, Some(spawned)),
        None => (speech.voice_assets(gate, cancel)?, None),
    };
    let mut tick = || poll().map(|_| ());
    let mut provider = match warm {
        Some(spawned) => KokoroProcess::attach(spawned, &assets, &mut tick),
        None => KokoroProcess::start(&assets, cancel, &mut tick)?,
    };
    #[cfg(test)]
    {
        run.state().metrics.kokoro_ready_ms = Some(super::epoch_ms());
    }
    let produced = (|| -> Result<()> {
        let mut synthesis = None;
        let voice = &KOKORO_VOICES[0].0;
        loop {
            poll()?;
            let text = match next()? {
                Next::Say(text) => text,
                Next::Skip => continue,
                Next::Wait => {
                    std::thread::sleep(POLL);
                    continue;
                }
                Next::Done => break,
            };
            let synthesis = synthesis
                .get_or_insert_with(|| engine.local_synthesis(text.source.clone(), cancel.clone()));
            for segment in segments(text.text.value()) {
                let input = speech_input(segment, &text, voice.language, voice.id, 1.0);
                let Some(audio) = voice_segment(run, synthesis, &mut provider, input)? else {
                    continue;
                };
                #[cfg(test)]
                {
                    let mut state = run.state();
                    state
                        .metrics
                        .first_segment_ms
                        .get_or_insert_with(super::epoch_ms);
                }
                if playback.borrow().is_none() {
                    *playback.borrow_mut() = Some(Playback::open(KOKORO_PCM, cancel.clone())?);
                }
                while !poll()?.is_some_and(|status| status.ready_for_segment) {
                    std::thread::sleep(POLL);
                }
                if let Some(player) = playback.borrow_mut().as_mut() {
                    player.enqueue(audio.pcm)?;
                }
            }
        }
        if let Some(player) = playback.borrow_mut().as_mut() {
            player.finish()?;
        } else {
            return Ok(());
        }
        while !poll()?.is_some_and(|status| status.drained) {
            std::thread::sleep(POLL);
        }
        Ok(())
    })();
    // Deactivate and flush the PipeWire stream before waiting for the
    // synthesis child to exit, including on the interruption path.
    drop(playback.borrow_mut().take());
    drop(provider);
    produced
}

#[cfg(test)]
mod screen_tests;

#[cfg(test)]
mod tests {
    use super::{super::tests, *};

    #[test]
    fn the_interrupt_control_cancels_the_turn_and_records_whether_decoding_was_active() {
        for decoded in [false, true] {
            let engine = tests::engine();
            let run = tests::session(&engine);
            let cancel = run.start_turn().unwrap();
            let output = Output::new(run.clone());
            if decoded {
                output.playback_done.store(true, Ordering::Release);
                tauri::async_runtime::block_on(output.drain());
            }
            assert!(!cancel.is_cancelled());
            run.interrupt(&mut run.state(), false);
            assert!(cancel.is_cancelled() && run.lease.control().is_active());
            let state = run.state();
            assert_eq!(state.interruptions, 1);
            assert_eq!(state.metrics.decode_active_at_interrupt, Some(!decoded));
        }
    }

    #[test]
    fn a_capped_reply_shortens_speech_and_leaves_the_screen_text() {
        let engine = tests::engine();
        let output = Output::new(tests::session(&engine));
        for text in ["Paris is lovely. It sits", " on the"] {
            output.send(ChatEvent::Delta {
                id: 1,
                text: text.into(),
            });
        }
        output.capped("Paris is lovely.".len());

        let speech = output.text.lock().unwrap();
        assert_eq!(speech.text.as_str(), "Paris is lovely.");
        assert_eq!(
            output.run.state().answer.as_str(),
            "Paris is lovely. It sits on the"
        );
    }
}
