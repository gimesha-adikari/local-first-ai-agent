//! Version 1 audio-capture and speech-recognition contracts.

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    classification::{AUDIO_MIC, AUDIO_OTHERS, Labels, TRANSCRIPT, TRANSCRIPT_OTHERS},
    inference::{Cancellation, Result},
};

pub const SPEECH_RATE: usize = 16_000;
pub const CAPTURE_RATE: usize = 48_000;
pub const MAX_RECORDING_SECONDS: usize = 30;
pub const MAX_SPEECH_SAMPLES: usize = SPEECH_RATE * MAX_RECORDING_SECONDS;
pub const MAX_TRANSCRIPT_BYTES: usize = 8 * 1024;

/// Version 1 enables microphone input only. A source identifies a device
/// offered by the platform, independently of the selected speech provider.
pub struct Microphone<'a> {
    pub device_id: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioError {
    UnsupportedFormat,
    Incomplete,
    TooLong,
    Silence,
}

/// Interleaved signed PCM negotiated by the capture adapter. Retain the
/// capture's labels independently of the container and sample rate.
pub struct CapturedAudio {
    pub samples: Zeroizing<Vec<i16>>,
    pub sample_rate: usize,
    pub channels: usize,
    pub labels: Labels,
}

pub struct SpeechAudio {
    pub samples: Zeroizing<Vec<i16>>,
    pub labels: Labels,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechText {
    pub text: String,
    pub language: String,
}

pub trait SpeechRecognizer {
    fn recognize(
        &self,
        audio: &SpeechAudio,
        language: Option<&str>,
        cancel: &Cancellation,
    ) -> Result<SpeechText>;
}

/// A microphone can pick up other people. The app has no speaker identity.
pub fn microphone_labels() -> Labels {
    let mut labels = Labels::from_source(AUDIO_MIC);
    labels.insert(AUDIO_OTHERS);
    labels
}

pub fn transcript_labels(source: &Labels) -> Labels {
    let mut labels = Labels::derived([source.clone()], TRANSCRIPT);
    if source.contains(AUDIO_OTHERS) {
        labels.insert(TRANSCRIPT_OTHERS);
    }
    labels
}

impl CapturedAudio {
    /// Average channels and decimate 48 kHz by three. A short symmetric
    /// low-pass filter attenuates frequencies above speech bandwidth before
    /// decimation. On 16 kHz input, only the channel mix is needed.
    pub fn normalize(&self) -> std::result::Result<SpeechAudio, AudioError> {
        const LOW_PASS: [i64; 13] = [-3, -5, -3, 11, 35, 59, 68, 59, 35, 11, -3, -5, -3];
        let step = match (self.sample_rate, self.channels) {
            (SPEECH_RATE, 1 | 2) => 1,
            (CAPTURE_RATE, 1 | 2) => 3,
            _ => return Err(AudioError::UnsupportedFormat),
        };
        if !self.samples.len().is_multiple_of(self.channels) {
            return Err(AudioError::Incomplete);
        }
        let frames = self.samples.len() / self.channels;
        if frames > self.sample_rate * MAX_RECORDING_SECONDS {
            return Err(AudioError::TooLong);
        }
        if frames < self.sample_rate / 4 {
            return Err(AudioError::Incomplete);
        }
        let mono = |index: usize| {
            let start = index * self.channels;
            self.samples[start..start + self.channels]
                .iter()
                .map(|sample| i64::from(*sample))
                .sum::<i64>()
                / self.channels as i64
        };
        let mut samples = Zeroizing::new(Vec::with_capacity(frames.div_ceil(step)));
        for frame in (0..frames).step_by(step) {
            let value = if step == 1 {
                mono(frame)
            } else {
                LOW_PASS
                    .iter()
                    .enumerate()
                    .map(|(index, coefficient)| {
                        let at = (frame + index).saturating_sub(6).min(frames - 1);
                        coefficient * mono(at)
                    })
                    .sum::<i64>()
                    / 256
            };
            samples.push(value.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16);
        }
        // This is a conservative quiet-input check. The recognizer still
        // decides whether audible input contains recognizable speech.
        if !samples.chunks(SPEECH_RATE / 10).any(|chunk| {
            let energy = chunk
                .iter()
                .map(|&sample| i64::from(sample).pow(2))
                .sum::<i64>();
            energy > 64 * 64 * chunk.len() as i64
        }) {
            return Err(AudioError::Silence);
        }
        Ok(SpeechAudio {
            samples,
            labels: self.labels.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(samples: Vec<i16>, sample_rate: usize, channels: usize) -> CapturedAudio {
        CapturedAudio {
            samples: Zeroizing::new(samples),
            sample_rate,
            channels,
            labels: microphone_labels(),
        }
    }

    #[test]
    fn normalizes_stereo_and_inherits_capture_classes() {
        let recording = capture([1000, 2000].repeat(CAPTURE_RATE), CAPTURE_RATE, 2);
        let audio = recording.normalize().unwrap();
        assert_eq!(audio.samples.len(), SPEECH_RATE);
        assert!(audio.samples.iter().all(|&sample| sample == 1500));
        let labels = transcript_labels(&audio.labels);
        for class in [AUDIO_MIC, AUDIO_OTHERS, TRANSCRIPT, TRANSCRIPT_OTHERS] {
            assert!(labels.contains(class));
        }
    }

    #[test]
    fn rejects_silence_partial_frames_overruns_and_unsupported_formats() {
        assert!(matches!(
            capture(vec![0; SPEECH_RATE], SPEECH_RATE, 1).normalize(),
            Err(AudioError::Silence)
        ));
        assert!(matches!(
            capture(vec![1; 3], SPEECH_RATE, 2).normalize(),
            Err(AudioError::Incomplete)
        ));
        assert!(matches!(
            capture(vec![1; MAX_SPEECH_SAMPLES + 1], SPEECH_RATE, 1).normalize(),
            Err(AudioError::TooLong)
        ));
        assert!(matches!(
            capture(vec![1; 1024], 44_100, 1).normalize(),
            Err(AudioError::UnsupportedFormat)
        ));
    }
}

/// Caption source classes refer to selected PipeWire nodes, never a default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveAudioKind {
    Microphone,
    SystemAudio,
}

impl LiveAudioKind {
    pub fn labels(self) -> Labels {
        match self {
            Self::Microphone => microphone_labels(),
            Self::SystemAudio => {
                let mut labels = Labels::from_source(crate::classification::AUDIO_SYSTEM);
                labels.insert(AUDIO_OTHERS);
                labels
            }
        }
    }
}

/// Bounded private protocol shared by the isolated worker and its host.
/// Requests are little-endian u32 PCM byte length followed by mono PCM16.
/// Replies are little-endian u32 JSON byte length followed by WindowSpeech.
/// In the progressive worker protocol, the length word's high bit marks
/// speculative decoding. The remaining bits carry the bounded PCM byte count.
pub const SPEECH_PREVIEW_FLAG: u32 = 1 << 31;
pub const MAX_SPEECH_REPLY: usize = MAX_TRANSCRIPT_BYTES * 6 + 8192;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowSpeech {
    pub language: String,
    pub segments: Vec<RecognizedSegment>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecognizedSegment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}
