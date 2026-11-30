//! Request-based speech synthesis. Audio is consumed by native callers.

use serde::Serialize;
use zeroize::Zeroizing;

use crate::{
    capability::{Capability, Invocation, Offer, SYNTHESIZE},
    classification::{Classified, Labels, SYNTHESIZED_AUDIO},
    inference::{ErrorCode, InferenceError, Result},
};

pub const MAX_SEGMENT_CHARS: usize = 180;
pub const MAX_SPOKEN_CHARS: usize = 32_000;
pub const MAX_SEGMENT_SECONDS: usize = 30;
pub const ENGLISH_DIGITS: [&str; 10] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PcmEncoding {
    Signed16Le,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechFormat {
    pub encoding: PcmEncoding,
    pub sample_rate: u32,
    pub channels: u8,
}

pub const KOKORO_PCM: SpeechFormat = SpeechFormat {
    encoding: PcmEncoding::Signed16Le,
    sample_rate: 24_000,
    channels: 1,
};

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Voice {
    pub id: &'static str,
    pub name: &'static str,
    pub language: &'static str,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct RateRange {
    pub min: f32,
    pub max: f32,
}

#[derive(Debug, Serialize)]
pub struct SynthesisOffer {
    pub offer: Offer,
    pub voices: &'static [Voice],
    pub rate: Option<RateRange>,
    pub output: SpeechFormat,
    /// Minimum available system memory for this additional runtime.
    pub minimum_free_bytes: u64,
}

pub struct SynthesisInput {
    pub text: Classified<Zeroizing<String>>,
    pub language: String,
    pub voice: String,
    pub rate: f32,
}

impl SynthesisOffer {
    pub fn validate(&self, input: &SynthesisInput) -> Result<()> {
        if input.text.value().trim().is_empty()
            || input.text.value().contains('\0')
            || input.text.value().chars().count() > MAX_SEGMENT_CHARS
            || !self
                .voices
                .iter()
                .any(|voice| voice.id == input.voice && voice.language == input.language)
            || !self.rate.map_or(input.rate == 1.0, |range| {
                (range.min..=range.max).contains(&input.rate)
            })
        {
            return Err(InferenceError::new(
                ErrorCode::InvalidConfig,
                "The speech text, language, voice, or rate is unsupported.",
            ));
        }
        Ok(())
    }
}

/// Unclassified adapter output. The engine validates the format and attaches
/// labels from the trusted input metadata, independent of the provider.
pub struct Pcm {
    pub samples: Zeroizing<Vec<i16>>,
    pub format: SpeechFormat,
}

impl Pcm {
    pub fn classify(self, expected: SpeechFormat, input: &Labels) -> Result<SpeechSegment> {
        if self.format != expected
            || self.format.channels != 1
            || !(8_000..=48_000).contains(&self.format.sample_rate)
            || self.samples.is_empty()
            || self.samples.len() > self.format.sample_rate as usize * MAX_SEGMENT_SECONDS
        {
            return Err(InferenceError::new(
                ErrorCode::GenerationFailed,
                "The speech provider returned invalid audio.",
            ));
        }
        Ok(SpeechSegment {
            pcm: self,
            labels: Labels::derived([input.clone()], SYNTHESIZED_AUDIO),
        })
    }
}

pub struct SpeechSegment {
    pub pcm: Pcm,
    pub labels: Labels,
}

pub struct Synthesize;

impl Capability for Synthesize {
    const ID: crate::capability::CapabilityId = SYNTHESIZE;
    type Input = SynthesisInput;
    type Output = Pcm;
    type Delta = std::convert::Infallible;
}

/// One bounded invocation. A caller may keep one provider open for a sequence
/// of segments. Any future remote implementation must use trusted transport.
pub trait Synthesizer {
    fn offer(&self) -> &SynthesisOffer;
    /// Whether this provider's voice can pronounce `text`. Synthesis of text it
    /// can't pronounce fails, so a caller may skip that text instead.
    fn can_pronounce(&self, _text: &str) -> bool {
        true
    }
    fn synthesize(&mut self, request: Invocation<Synthesize>) -> Result<Pcm>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classification::{HISTORY, MEMORY};

    #[test]
    fn synthesized_audio_keeps_input_classes_and_rejects_invalid_format() {
        let mut labels = Labels::from_source(HISTORY);
        labels.insert(MEMORY);
        let pcm = || Pcm {
            samples: Zeroizing::new(vec![32; 100]),
            format: KOKORO_PCM,
        };
        let segment = pcm().classify(KOKORO_PCM, &labels).unwrap();
        for class in [HISTORY, MEMORY, SYNTHESIZED_AUDIO] {
            assert!(segment.labels.contains(class));
        }
        assert!(
            pcm()
                .classify(
                    SpeechFormat {
                        channels: 2,
                        ..KOKORO_PCM
                    },
                    &labels
                )
                .is_err()
        );
    }
}
