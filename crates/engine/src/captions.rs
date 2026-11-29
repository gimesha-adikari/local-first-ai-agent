//! Ephemeral, on-device recognition and the finalized transcript contract.
//! The native host owns capture, the privacy indicator and the selected route.

use std::{collections::VecDeque, fs::File, time::Duration};

use agent_core::{
    audio::{
        CapturedAudio, LiveAudioKind, MAX_TRANSCRIPT_BYTES, SpeechAudio, WindowSpeech,
        transcript_labels,
    },
    capability::{AUDIO_CAPTURE, Retention, TRANSCRIBE},
    classification::Labels,
    inference::{Cancellation, ErrorCode, InferenceError, Result},
};
use serde::Serialize;

use crate::{
    Engine,
    policy::{Operation, Permission, Session},
    visual::Observation,
};

pub(crate) const PURPOSE: &str = "live-captions";
pub const MAX_SESSION: Duration = Duration::from_secs(30 * 60);
pub const TRANSCRIPT_LIMIT: usize = 160;
pub const RETENTION: Duration = Duration::from_secs(120);

/// The validated native object serial is immutable for this session.
#[derive(Clone)]
pub struct CaptionSource {
    pub kind: LiveAudioKind,
    graph: u32,
    serial: u64,
}

impl CaptionSource {
    pub fn new(kind: LiveAudioKind, graph: u32, serial: u64) -> Self {
        Self {
            kind,
            graph,
            serial,
        }
    }

    pub fn graph(&self) -> u32 {
        self.graph
    }

    pub fn serial(&self) -> u64 {
        self.serial
    }
}

pub struct CaptionLease {
    source: CaptionSource,
    observation: Observation,
    cancellation: Cancellation,
}

impl CaptionLease {
    pub fn source(&self) -> &CaptionSource {
        &self.source
    }

    pub fn is_live(&self) -> bool {
        self.observation.check()
    }
}

impl Engine {
    pub fn authorize_captions(
        &self,
        source: CaptionSource,
        remaining: Duration,
        cancellation: Cancellation,
    ) -> Result<CaptionLease> {
        let observation = self
            .authorize_observation(
                cancellation.clone(),
                AUDIO_CAPTURE,
                PURPOSE,
                source.kind.labels(),
                remaining.min(MAX_SESSION),
            )
            .map_err(|_| {
                InferenceError::new(
                    ErrorCode::PolicyDenied,
                    "Caption observation was not authorized.",
                )
            })?;
        Ok(CaptionLease {
            source,
            observation,
            cancellation,
        })
    }

    pub fn open_caption_model(&self, lease: &CaptionLease) -> Result<File> {
        if !lease.is_live() {
            return Err(revoked());
        }
        let _gate = self.reserve()?;
        self.verified_recognition_file(&lease.cancellation)
    }

    pub fn recognize_caption_window(
        &self,
        lease: &CaptionLease,
        samples: CapturedAudio,
        recognize: impl FnOnce(&SpeechAudio, &Cancellation) -> Result<WindowSpeech>,
    ) -> Result<Option<WindowSpeech>> {
        if !lease.is_live() || samples.labels != lease.source.kind.labels() {
            return Err(revoked());
        }
        let session = Session::new(lease.cancellation.clone());
        let operation = Operation::local(
            &session,
            TRANSCRIBE,
            PURPOSE,
            samples.labels.clone(),
            Retention::Session,
        );
        self.policy
            .authorize_local(Permission::Process, &operation)
            .map_err(|_| revoked())?;
        let audio = match samples.normalize() {
            Ok(audio) => audio,
            Err(agent_core::audio::AudioError::Silence) => return Ok(None),
            Err(_) => {
                return Err(InferenceError::new(
                    ErrorCode::InvalidConfig,
                    "Invalid caption audio format.",
                ));
            }
        };
        drop(samples);
        // One inference operation at a time. A loaded Chat model remains
        // resident and can take the gate between speech windows.
        let _gate = self.reserve()?;
        let result = recognize(&audio, &lease.cancellation)?;
        if !lease.is_live() {
            return Err(revoked());
        }
        Ok(Some(result))
    }
}

fn revoked() -> InferenceError {
    InferenceError::new(ErrorCode::Cancelled, "Caption authorization ended.")
}

/// Finalized output for downstream consumers. Offsets are relative to the
/// original session start and include time spent paused. A finalized ID is
/// never reused or edited. The transcript emits stable segments only.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptionSegment {
    pub id: u64,
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    pub language: String,
    pub finalized: bool,
    pub labels: Labels,
}

#[derive(Default)]
pub struct Transcript {
    segments: VecDeque<CaptionSegment>,
    sequence: u64,
}

impl Transcript {
    pub fn segments(&self) -> &VecDeque<CaptionSegment> {
        &self.segments
    }

    /// Merge one completed window. Duplicate suppression is limited to
    /// overlapping source time, so a phrase repeated later survives.
    pub fn append(
        &mut self,
        offset_ms: u64,
        duration_ms: u64,
        overlap_ms: u64,
        result: WindowSpeech,
        source: LiveAudioKind,
    ) -> impl Iterator<Item = &CaptionSegment> {
        let sequence = self.sequence;
        let labels = transcript_labels(&source.labels());
        let mut bytes = 0;
        for part in result.segments.into_iter().take(64) {
            let mut start = offset_ms + part.start_ms.min(duration_ms);
            let end = offset_ms + part.end_ms.min(duration_ms);
            let mut text = part.text.trim();
            bytes += text.len();
            if bytes > MAX_TRANSCRIPT_BYTES || start >= end || text.is_empty() {
                continue;
            }
            if let Some(previous) = self.segments.back() {
                if end <= previous.end_ms {
                    continue;
                }
                if overlap_ms > 0 && part.start_ms < overlap_ms && start < previous.end_ms + 150 {
                    text = trim_duplicate(&previous.text, text);
                }
                start = start.max(previous.end_ms);
            }
            if text.is_empty() {
                continue;
            }
            self.sequence += 1;
            if self.segments.len() == TRANSCRIPT_LIMIT {
                self.segments.pop_front();
            }
            self.segments.push_back(CaptionSegment {
                id: self.sequence,
                start_ms: start,
                end_ms: end,
                text: text.to_owned(),
                language: result.language.clone(),
                finalized: true,
                labels: labels.clone(),
            });
        }
        self.segments
            .iter()
            .filter(move |segment| segment.id > sequence)
    }
}

fn trim_duplicate<'a>(previous: &str, next: &'a str) -> &'a str {
    // Match a bounded Unicode suffix/prefix while ignoring punctuation
    // and case. Use original byte offsets when trimming displayed text.
    let left: Vec<_> = previous
        .chars()
        .rev()
        .filter(|ch| ch.is_alphanumeric())
        .take(128)
        .map(|ch| ch.to_lowercase().next().unwrap_or(ch))
        .collect();
    let right: Vec<_> = next
        .char_indices()
        .filter(|(_, ch)| ch.is_alphanumeric())
        .take(129)
        .map(|(at, ch)| (at, ch.to_lowercase().next().unwrap_or(ch)))
        .collect();
    for len in (4..=left.len().min(right.len())).rev() {
        if left[..len]
            .iter()
            .rev()
            .copied()
            .eq(right[..len].iter().map(|&(_, ch)| ch))
        {
            let last = right[len - 1].0;
            let matched_end = last + next[last..].chars().next().map_or(0, char::len_utf8);
            // Avoid removing the shared prefix of two different words
            // in scripts where spaces mark the boundary.
            if let Some(&(at, _)) = right.get(len)
                && next[..at]
                    .chars()
                    .next_back()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric())
                && next[at..]
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric())
            {
                continue;
            }
            return next[matched_end..].trim_start_matches(|ch: char| {
                ch.is_whitespace()
                    || matches!(
                        ch,
                        '.' | ',' | '!' | '?' | ';' | ':' | '。' | '，' | '！' | '？'
                    )
            });
        }
    }
    next
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::{
        audio::RecognizedSegment,
        classification::{AUDIO_SYSTEM, TRANSCRIPT_OTHERS},
    };

    #[test]
    fn overlap_keeps_final_text_immutable_and_preserves_multilingual_source() {
        let mut transcript = Transcript::default();
        let append = |transcript: &mut Transcript, offset, overlap, text: &str| {
            transcript
                .append(
                    offset,
                    1000,
                    overlap,
                    WindowSpeech {
                        language: "es".into(),
                        segments: vec![RecognizedSegment {
                            start_ms: 0,
                            end_ms: 1000,
                            text: text.into(),
                        }],
                    },
                    LiveAudioKind::SystemAudio,
                )
                .count();
        };
        append(&mut transcript, 0, 0, "Dice ¡buen día!");
        append(&mut transcript, 800, 200, "Buen día. ¿Cómo estás?");
        append(&mut transcript, 2400, 0, "Buen día.");
        let segments = transcript.segments();
        assert_eq!(segments[0].text, "Dice ¡buen día!");
        assert_eq!(segments[1].text, "¿Cómo estás?");
        assert_eq!(segments[1].start_ms, segments[0].end_ms);
        assert_eq!(segments[2].id, 3);
        assert!(segments[2].labels.contains(AUDIO_SYSTEM));
        assert!(segments[2].labels.contains(TRANSCRIPT_OTHERS));
    }

    #[test]
    fn caption_lease_cannot_process_a_different_class_or_survive_revocation() {
        let engine = crate::tests::harness().engine;
        let cancellation = Cancellation::default();
        let lease = engine
            .authorize_captions(
                CaptionSource::new(LiveAudioKind::SystemAudio, 19, 76),
                MAX_SESSION,
                cancellation.clone(),
            )
            .unwrap();
        assert_eq!(lease.source().serial(), 76);
        assert_eq!(lease.source().graph(), 19);
        let input = |kind: LiveAudioKind| CapturedAudio {
            samples: zeroize::Zeroizing::new(vec![2000; agent_core::audio::SPEECH_RATE]),
            sample_rate: agent_core::audio::SPEECH_RATE,
            channels: 1,
            labels: kind.labels(),
        };
        let policy = engine.intelligence_policy();
        let session = Session::new(Cancellation::default());
        let process = Operation::local(
            &session,
            TRANSCRIBE,
            PURPOSE,
            LiveAudioKind::SystemAudio.labels(),
            Retention::Session,
        );
        assert!(
            policy
                .authorize_local(Permission::Process, &process)
                .is_ok()
        );
        assert!(
            policy
                .authorize_local(Permission::Retain, &process)
                .is_err()
        );
        assert!(
            engine
                .recognize_caption_window(&lease, input(LiveAudioKind::Microphone), |_, _| panic!(
                    "mismatched sensor"
                ))
                .is_err()
        );
        cancellation.cancel();
        assert!(
            engine
                .recognize_caption_window(&lease, input(LiveAudioKind::SystemAudio), |_, _| panic!(
                    "revoked sensor"
                ))
                .is_err()
        );
    }

    #[test]
    fn transcript_evicts_old_segments_without_reusing_identity() {
        let mut transcript = Transcript::default();
        for index in 0..=TRANSCRIPT_LIMIT as u64 {
            let result = WindowSpeech {
                language: "en".into(),
                segments: vec![RecognizedSegment {
                    start_ms: 0,
                    end_ms: 500,
                    text: "Repeated words".into(),
                }],
            };
            assert_eq!(
                transcript
                    .append(index * 1000, 500, 0, result, LiveAudioKind::Microphone)
                    .next()
                    .unwrap()
                    .id,
                index + 1
            );
        }
        assert_eq!(transcript.segments().len(), TRANSCRIPT_LIMIT);
        assert_eq!(transcript.segments()[0].id, 2);
    }
}
