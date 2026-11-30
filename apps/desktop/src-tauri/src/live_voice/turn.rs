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
    audio::{CAPTURE_RATE, CapturedAudio, microphone_labels},
    chat::{GenerationState, MessageId, assistant_answer},
    classification::{Classified, Labels, TRANSCRIPT},
    inference::{Cancellation, ErrorCode, InferenceError, Result},
    synthesis::{KOKORO_PCM, SpeechSegment, SynthesisInput, Synthesizer},
};
use engine::{
    Engine,
    chat::{ChatEvent, ChatEventSink, VoiceOutput},
    live::voice::{Utterance, VoicePhase, VoiceTurn},
    synthesis::{KOKORO_VOICES, LocalSynthesis, ready_sentence, segments, speech_input},
};
use tokio::sync::Notify;
use zeroize::Zeroizing;

use crate::{
    capture::pipewire::playback::{Playback, PlaybackStatus},
    kokoro_process::{KokoroProcess, cancelled},
    speech_output::SpeechDesk,
    speech_process::WhisperProcess,
};

use super::{POLL, Run};

pub(super) fn process(
    run: &Arc<Run>,
    engine: &Engine,
    speech: &SpeechDesk,
    utterance: Utterance,
    cancel: &Cancellation,
) -> Result<()> {
    let gate = engine.reserve_voice_turn(&run.lease)?;
    gate.check_model()?;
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
    let (text, labels) = match gate.transcribe(
        CapturedAudio {
            samples,
            sample_rate: CAPTURE_RATE,
            channels: 1,
            labels: microphone_labels(),
        },
        &WhisperProcess::LiveTurn(&file),
        cancel.clone(),
    ) {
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
    let output = Arc::new(Output::new(run.clone(), cancel.clone()));
    std::thread::scope(|scope| {
        let synthesis = scope.spawn(|| {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                speak(run, engine, &gate, speech, &output)
            }))
            .unwrap_or_else(|_| {
                Err(InferenceError::new(
                    ErrorCode::WorkerStopped,
                    "Local speech playback stopped unexpectedly.",
                ))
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
    cancel: Cancellation,
    generation_done: AtomicBool,
    playback_done: AtomicBool,
    drained: Notify,
}

impl Output {
    fn new(run: Arc<Run>, cancel: Cancellation) -> Self {
        Self {
            run,
            text: Mutex::new(Answer::default()),
            cancel,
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

fn speak(
    run: &Run,
    engine: &Engine,
    gate: &VoiceTurn<'_>,
    speech: &SpeechDesk,
    output: &Output,
) -> Result<()> {
    let cancel = &output.cancel;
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
    let assets = speech.voice_assets(gate, cancel)?;
    let mut tick = || poll().map(|_| ());
    let mut provider = KokoroProcess::start(&assets, cancel, &mut tick)?;
    let produced = (|| -> Result<()> {
        let mut read = 0;
        let mut synthesis = None;
        let voice = &KOKORO_VOICES[0].0;
        loop {
            poll()?;
            let finished = output.generation_done.load(Ordering::Acquire);
            let Some((message, labels, sentence)) = output.sentence(&mut read, finished) else {
                if finished {
                    break;
                }
                std::thread::sleep(POLL);
                continue;
            };
            let text = match engine.spoken_voice_sentence(&sentence, message, &labels) {
                Err(error) if error.code == ErrorCode::InvalidConfig => continue,
                result => result?,
            };
            let synthesis = synthesis
                .get_or_insert_with(|| engine.local_synthesis(text.source.clone(), cancel.clone()));
            for segment in segments(text.text.value()) {
                let input = speech_input(segment, &text, voice.language, voice.id, 1.0);
                let Some(audio) = voice_segment(run, synthesis, &mut provider, input)? else {
                    continue;
                };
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
mod tests {
    use super::{super::tests, *};

    #[test]
    fn the_interrupt_control_cancels_the_turn_and_records_whether_decoding_was_active() {
        for decoded in [false, true] {
            let engine = tests::engine();
            let run = tests::session(&engine);
            let cancel = run.start_turn().unwrap();
            let output = Output::new(run.clone(), cancel.clone());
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
        let output = Output::new(tests::session(&engine), Cancellation::default());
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
