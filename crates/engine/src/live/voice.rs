//! Local voice turn admission and endpoint detection.

use std::{
    fs::File,
    time::{Duration, Instant},
};

use agent_core::{
    audio::{CAPTURE_RATE, CapturedAudio, SpeechRecognizer, SpeechText},
    chat::{ChatStore, ConversationId},
    classification::Labels,
    inference::{Cancellation, ErrorCode, InferenceError, Result},
    live::LiveSource,
};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use super::{Claim, LiveSession, ResourceSlot};
use crate::{Engine, OperationGuard, audio::SpeechPurpose};

pub const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const FRAME_MS: usize = 20;
const FRAME: usize = CAPTURE_RATE * FRAME_MS / 1000;
const PRE_ROLL: usize = CAPTURE_RATE * 240 / 1000;
const ONSET_FRAMES: usize = 60 / FRAME_MS;
const MIN_SPEECH_FRAMES: usize = 180 / FRAME_MS;
const END_SILENCE_FRAMES: usize = 600 / FRAME_MS;
const MAX_TURN_MS: usize = 15_000;
const MAX_TURN: usize = CAPTURE_RATE * MAX_TURN_MS / 1000;
const RMS_THRESHOLD: i64 = 350;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VoiceMode {
    Speakers,
    Headphones,
}

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VoicePhase {
    Starting,
    Listening,
    Thinking,
    Speaking,
    Interrupting,
    Finishing,
    Stopped,
}

pub struct VoiceActivity {
    pub phase: VoicePhase,
    mode: VoiceMode,
    follow_up: bool,
    /// The turn in hand answers from the screen.
    looking: bool,
    last_speech: Instant,
}

impl VoiceActivity {
    pub fn new(mode: VoiceMode, now: Instant) -> Self {
        Self {
            phase: VoicePhase::Listening,
            mode,
            follow_up: false,
            looking: false,
            last_speech: now,
        }
    }

    pub fn listens(&self) -> bool {
        match self.phase {
            VoicePhase::Listening => true,
            VoicePhase::Interrupting => self.follow_up,
            _ => self.hears_over(),
        }
    }

    pub fn idle(&self, now: Instant) -> bool {
        self.phase == VoicePhase::Listening && now - self.last_speech >= IDLE_TIMEOUT
    }

    pub fn heard_speech(&mut self, now: Instant) {
        self.last_speech = now;
    }

    /// The turn in hand answers from the screen. Looking takes long enough that
    /// in headphones speech interrupts it too, as it does the spoken reply.
    pub fn look(&mut self) {
        self.looking = self.phase == VoicePhase::Thinking;
    }

    /// The turn in hand is over: listen for the next one.
    pub fn turn_ended(&mut self) {
        self.phase = VoicePhase::Listening;
        self.follow_up = false;
        self.looking = false;
    }

    /// Whether speech may interrupt now.
    fn hears_over(&self) -> bool {
        self.mode == VoiceMode::Headphones
            && (self.phase == VoicePhase::Speaking
                || (self.phase == VoicePhase::Thinking && self.looking))
    }

    pub fn interrupt(&mut self, by_voice: bool) -> bool {
        let allowed = if by_voice {
            self.hears_over()
        } else {
            matches!(self.phase, VoicePhase::Thinking | VoicePhase::Speaking)
        };
        if allowed {
            self.phase = VoicePhase::Interrupting;
            self.follow_up = by_voice;
        }
        allowed
    }
}

pub struct Utterance {
    pub samples: Zeroizing<Vec<i16>>,
    pub trailing_silence: Duration,
}

#[derive(Default)]
pub struct Detection {
    pub started: bool,
    pub turn: Option<Utterance>,
}

/// Fixed-frame RMS detector. The consecutive onset rejects brief impulses.
/// After onset, count voiced frames and close on silence or the hard bound.
pub struct TurnDetector {
    frame: Zeroizing<Vec<i16>>,
    pre_roll: Zeroizing<Vec<i16>>,
    recording: Option<Zeroizing<Vec<i16>>>,
    voiced: usize,
    quiet: usize,
}

impl Default for TurnDetector {
    fn default() -> Self {
        Self {
            frame: Zeroizing::new(Vec::with_capacity(FRAME)),
            pre_roll: Zeroizing::new(Vec::with_capacity(PRE_ROLL + ONSET_FRAMES * FRAME)),
            recording: None,
            voiced: 0,
            quiet: 0,
        }
    }
}

impl TurnDetector {
    pub fn push(&mut self, mut samples: &[i16], mut emit: impl FnMut(Detection)) {
        while !samples.is_empty() {
            let take = samples.len().min(FRAME - self.frame.len());
            let (part, rest) = samples.split_at(take);
            self.frame.extend_from_slice(part);
            samples = rest;
            if self.frame.len() != FRAME {
                continue;
            }
            let detection = self.process_frame();
            self.frame.zeroize();
            if detection.started || detection.turn.is_some() {
                emit(detection);
            }
        }
    }

    fn process_frame(&mut self) -> Detection {
        let energy: i64 = self
            .frame
            .iter()
            .map(|&sample| i64::from(sample).pow(2))
            .sum();
        let voice = energy >= RMS_THRESHOLD.pow(2) * FRAME as i64;
        if let Some(recording) = &mut self.recording {
            recording.extend_from_slice(&self.frame);
            if voice {
                self.voiced += 1;
                self.quiet = 0;
            } else {
                self.quiet += 1;
            }
            if recording.len() >= MAX_TURN || self.quiet >= END_SILENCE_FRAMES {
                let recording = self.recording.take().expect("active recording");
                let turn = (self.voiced >= MIN_SPEECH_FRAMES).then_some(Utterance {
                    samples: recording,
                    trailing_silence: Duration::from_millis((self.quiet * FRAME_MS) as u64),
                });
                self.voiced = 0;
                self.quiet = 0;
                return Detection {
                    started: false,
                    turn,
                };
            }
            return Detection::default();
        }

        // Keep up to 240 ms before the candidate onset, plus its 60 ms
        // confirmation frames. A noisy candidate does not consume pre-roll.
        if voice {
            self.voiced += 1;
        } else {
            self.voiced = 0;
        }
        let limit = PRE_ROLL + self.voiced * FRAME;
        if self.pre_roll.len() + FRAME > limit {
            let drop = self.pre_roll.len() + FRAME - limit;
            self.pre_roll.copy_within(drop.., 0);
            let len = self.pre_roll.len() - drop;
            self.pre_roll.truncate(len);
        }
        self.pre_roll.extend_from_slice(&self.frame);
        if self.voiced == ONSET_FRAMES {
            let mut recording = Zeroizing::new(Vec::with_capacity(MAX_TURN));
            recording.extend_from_slice(&self.pre_roll);
            self.pre_roll.zeroize();
            self.recording = Some(recording);
            return Detection {
                started: true,
                turn: None,
            };
        }
        Detection::default()
    }
}

/// Owns both reservations for exactly one turn, including native playback
/// and the final durable Chat write. The listening lease owns neither.
pub struct VoiceTurn<'a> {
    pub(crate) engine: &'a Engine,
    session: &'a LiveSession,
    _voice: Claim,
    _operation: OperationGuard,
}

impl Engine {
    pub fn reserve_voice_turn<'a>(&'a self, session: &'a LiveSession) -> Result<VoiceTurn<'a>> {
        if session.0.source != LiveSource::Microphone
            || !std::sync::Arc::ptr_eq(&self.policy, &session.0.policy)
            || !session.control().is_active()
        {
            return Err(InferenceError::new(
                ErrorCode::Cancelled,
                "The microphone lease ended.",
            ));
        }
        // A question about the screen gives way: voice has priority.
        let operation = self.live_slots.gate_for_voice(|| self.reserve())?;
        let voice = self
            .live_slots
            .claim(ResourceSlot::VoiceInference)
            .map_err(|_| {
                InferenceError::new(ErrorCode::Busy, "The voice inference slot is in use.")
            })?;
        let turn = VoiceTurn {
            engine: self,
            session,
            _voice: voice,
            _operation: operation,
        };
        turn.check_lease()?;
        Ok(turn)
    }
}

impl VoiceTurn<'_> {
    pub fn check_lease(&self) -> Result<()> {
        if self.session.control().is_active() {
            Ok(())
        } else {
            Err(InferenceError::new(
                ErrorCode::Cancelled,
                "The microphone lease ended.",
            ))
        }
    }

    pub fn conversation(&self, existing: Option<ConversationId>) -> Result<ConversationId> {
        self.check_lease()?;
        match existing {
            Some(id) => Ok(id),
            None => Ok(crate::database(&self.engine.database)?.create()?.id),
        }
    }

    pub fn recognition_file(&self, cancel: &Cancellation) -> Result<File> {
        self.check_lease()?;
        self.engine.verified_recognition_file(cancel)
    }

    pub fn transcribe(
        &self,
        recording: CapturedAudio,
        recognizer: &dyn SpeechRecognizer,
        cancellation: Cancellation,
    ) -> Result<(SpeechText, Labels)> {
        self.check_lease()?;
        self.engine.transcribe_for(
            recording,
            recognizer,
            None,
            cancellation,
            SpeechPurpose::LiveVoice,
        )
    }

    pub fn synthesis_archive(&self, cancel: &Cancellation) -> Result<File> {
        self.check_lease()?;
        self.engine.verified_synthesis_archive(cancel)
    }
}

#[cfg(test)]
#[path = "voice_tests.rs"]
mod tests;
