//! Window PCM at speech boundaries without making capture wait for inference.

use agent_core::audio::{CAPTURE_RATE, CapturedAudio, LiveAudioKind};
use zeroize::{Zeroize, Zeroizing};

const FRAME: usize = CAPTURE_RATE / 50; // 20 ms
const PRE_ROLL: usize = CAPTURE_RATE / 5;
const END_SILENCE: usize = CAPTURE_RATE * 7 / 20;
const MIN_VOICE: usize = CAPTURE_RATE / 5;
const MAX_WINDOW: usize = CAPTURE_RATE * 6;
const OVERLAP: usize = CAPTURE_RATE * 6 / 5;
const SOFT_WINDOW: usize = CAPTURE_RATE * 7 / 2;
const SOFT_SILENCE: usize = CAPTURE_RATE * 18 / 100;
const PREVIEW_QUIET: usize = CAPTURE_RATE / 10;

pub(crate) fn ms(samples: u64) -> u64 {
    samples * 1000 / CAPTURE_RATE as u64
}

pub(crate) struct Window {
    pub audio: CapturedAudio,
    pub offset_ms: u64,
    pub speech_start_ms: u64,
    pub speech_end_ms: u64,
    pub overlap_ms: u64,
    pub duration_ms: u64,
    pub finalized: bool,
    pub submitted: std::time::Instant,
}

pub(crate) struct Windows {
    kind: LiveAudioKind,
    origin_ms: u64,
    at: u64,
    frame: Zeroizing<Vec<i16>>,
    audio: Zeroizing<Vec<i16>>,
    preroll: Zeroizing<Vec<i16>>,
    voice: usize,
    voice_start: u64,
    quiet: usize,
    overlap: usize,
    last_preview: Option<u64>,
    first_preview: usize,
}

impl Windows {
    pub(crate) fn new(kind: LiveAudioKind, origin_ms: u64, auto_language: bool) -> Self {
        Self {
            kind,
            origin_ms,
            at: 0,
            frame: Zeroizing::new(Vec::with_capacity(FRAME)),
            audio: Zeroizing::new(Vec::with_capacity(MAX_WINDOW)),
            preroll: Zeroizing::new(Vec::with_capacity(PRE_ROLL + FRAME)),
            voice: 0,
            voice_start: 0,
            quiet: 0,
            overlap: 0,
            last_preview: None,
            first_preview: if auto_language {
                CAPTURE_RATE * 14 / 10
            } else {
                CAPTURE_RATE
            },
        }
    }

    pub(crate) fn unfinished_ms(&self) -> u64 {
        if self.voice < MIN_VOICE {
            return 0;
        }
        ms((self.audio.len().saturating_sub(self.overlap) + self.frame.len()) as u64)
    }

    pub(crate) fn push(
        &mut self,
        mut samples: &[i16],
        preview_ms: u64,
        mut send: impl FnMut(Window),
    ) {
        while !samples.is_empty() {
            let count = samples.len().min(FRAME - self.frame.len());
            self.frame.extend_from_slice(&samples[..count]);
            samples = &samples[count..];
            if self.frame.len() < FRAME {
                continue;
            }
            self.at += FRAME as u64;
            if self.speech() {
                if self.audio.is_empty() {
                    std::mem::swap(&mut self.preroll, &mut self.audio);
                }
                if self.voice == 0 {
                    self.voice_start = self.at - FRAME as u64;
                }
                self.voice += FRAME;
                self.quiet = 0;
            } else if !self.audio.is_empty() {
                self.quiet += FRAME;
            }

            if self.audio.is_empty() && self.voice == 0 {
                if self.preroll.len() == PRE_ROLL {
                    self.preroll.copy_within(FRAME.., 0);
                    self.preroll[PRE_ROLL - FRAME..].copy_from_slice(&self.frame);
                } else {
                    self.preroll.extend_from_slice(&self.frame);
                }
            } else {
                self.audio.extend_from_slice(&self.frame);
                // Prefer silence to cutting and replaying part of a word.
                let quiet_cut = self.quiet >= END_SILENCE
                    || (self.audio.len() >= SOFT_WINDOW && self.quiet >= SOFT_SILENCE);
                let hard_cut = self.audio.len() >= MAX_WINDOW && !quiet_cut;
                if hard_cut || quiet_cut {
                    let audio = std::mem::replace(
                        &mut self.audio,
                        Zeroizing::new(Vec::with_capacity(MAX_WINDOW)),
                    );
                    let overlap = self.overlap;
                    self.overlap = 0;
                    if self.voice >= MIN_VOICE {
                        if hard_cut {
                            self.audio
                                .extend_from_slice(&audio[audio.len() - OVERLAP..]);
                            self.overlap = OVERLAP;
                        }
                        send(self.window(audio, overlap, true));
                    }
                    self.voice = 0;
                    self.quiet = 0;
                    self.last_preview = None;
                } else if preview_ms != 0
                    && self.voice >= MIN_VOICE
                    && self.audio.len().saturating_sub(self.overlap) >= self.first_preview
                    && self.quiet < PREVIEW_QUIET
                    && self
                        .last_preview
                        .is_none_or(|last| ms(self.at - last) >= preview_ms)
                {
                    self.last_preview = Some(self.at);
                    send(self.window(self.audio.clone(), self.overlap, false));
                }
            }
            self.frame.zeroize();
        }
    }

    fn window(&self, samples: Zeroizing<Vec<i16>>, overlap: usize, finalized: bool) -> Window {
        let len = samples.len() as u64;
        Window {
            audio: CapturedAudio {
                samples,
                sample_rate: CAPTURE_RATE,
                channels: 1,
                labels: self.kind.labels(),
            },
            offset_ms: self.origin_ms + ms(self.at - len),
            speech_start_ms: self.origin_ms + ms(self.voice_start),
            speech_end_ms: self.origin_ms + ms(self.at - self.quiet as u64),
            overlap_ms: ms(overlap as u64),
            duration_ms: ms(len),
            finalized,
            submitted: std::time::Instant::now(),
        }
    }

    fn speech(&self) -> bool {
        // Keep the existing quiet-input threshold. At 48 kHz, uncorrelated
        // broadband noise has roughly twice as much first-difference energy
        // as signal energy. This rejects that case before decoding.
        let energy = self
            .frame
            .iter()
            .map(|&sample| i64::from(sample).pow(2))
            .sum::<i64>();
        if energy <= 64 * 64 * FRAME as i64 {
            return false;
        }
        let difference = self
            .frame
            .windows(2)
            .map(|pair| (i64::from(pair[1]) - i64::from(pair[0])).pow(2))
            .sum::<i64>();
        difference * 5 < energy * 4
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_and_white_noise_do_not_decode() {
        let mut windows = Windows::new(LiveAudioKind::Microphone, 0, false);
        windows.push(&[0; FRAME * 2], 800, |_| {
            panic!("silence produced a window")
        });
        let mut seed = 29u32;
        let noise: Vec<_> = (0..MAX_WINDOW)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                ((seed >> 16) as i16) / 8
            })
            .collect();
        windows.push(&noise, 800, |_| panic!("white noise produced a window"));
    }

    #[test]
    fn previews_reuse_context_and_silence_still_submits_a_final() {
        let mut windows = Windows::new(LiveAudioKind::Microphone, 53, false);
        let mut previews = Vec::new();
        let mut finals = Vec::new();
        let voice = vec![2048; CAPTURE_RATE * 2];
        windows.push(&voice, 800, |part| {
            if part.finalized {
                finals.push(part);
            } else {
                previews.push(part);
            }
        });
        windows.push(&vec![0; CAPTURE_RATE], 800, |part| {
            if part.finalized {
                finals.push(part);
            } else {
                previews.push(part);
            }
        });
        assert_eq!(
            previews
                .iter()
                .map(|part| part.duration_ms)
                .collect::<Vec<_>>(),
            [1000, 1800]
        );
        assert!(previews.iter().all(|part| part.offset_ms == 53));
        assert_eq!(finals.len(), 1);
        assert_eq!(finals[0].speech_end_ms, 2053);
    }

    #[test]
    fn quiet_cut_does_not_replay_already_finalized_audio() {
        let mut windows = Windows::new(LiveAudioKind::Microphone, 0, false);
        let mut final_windows = Vec::new();
        windows.push(&vec![2048; CAPTURE_RATE * 4], 0, |_| {
            panic!("hard limit arrived early")
        });
        windows.push(&vec![0; SOFT_SILENCE], 0, |window| {
            final_windows.push(window)
        });
        assert_eq!(final_windows[0].speech_end_ms, 4000);
        windows.push(&vec![2048; CAPTURE_RATE], 0, |_| {
            panic!("second phrase closed early")
        });
        windows.push(&vec![0; END_SILENCE.next_multiple_of(FRAME)], 0, |window| {
            final_windows.push(window)
        });
        assert_eq!(final_windows.len(), 2);
        assert_eq!(final_windows[1].overlap_ms, 0);
        assert_eq!(final_windows[1].offset_ms, 4180);
    }

    #[test]
    fn bounded_windows_overlap_and_flush_at_silence() {
        let mut windows = Windows::new(LiveAudioKind::Microphone, 53, false);
        let mut results = Vec::new();
        let voice = vec![2048; MAX_WINDOW + CAPTURE_RATE];
        windows.push(&voice, 0, |part| results.push(part));
        windows.push(&vec![0; CAPTURE_RATE], 0, |part| results.push(part));
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].duration_ms, 6000);
        assert_eq!(results[1].offset_ms, 4853);
        assert_eq!(results[1].overlap_ms, 1200);
        assert_eq!(results[1].speech_end_ms, 7053);
        assert_eq!(windows.unfinished_ms(), 0);
    }
}
