//! Window PCM at speech boundaries without making capture wait for inference.

use agent_core::audio::{CAPTURE_RATE, CapturedAudio, LiveAudioKind};
use zeroize::{Zeroize, Zeroizing};

const FRAME: usize = CAPTURE_RATE / 50; // 20 ms
const PRE_ROLL: usize = CAPTURE_RATE / 5;
const END_SILENCE: usize = CAPTURE_RATE * 7 / 20;
const MIN_VOICE: usize = CAPTURE_RATE / 5;
const MAX_WINDOW: usize = CAPTURE_RATE * 5;
const OVERLAP: usize = CAPTURE_RATE * 4 / 5;

pub(crate) fn ms(samples: u64) -> u64 {
    samples * 1000 / CAPTURE_RATE as u64
}

pub(crate) struct Window {
    pub audio: CapturedAudio,
    pub offset_ms: u64,
    pub speech_end_ms: u64,
    pub overlap_ms: u64,
    pub duration_ms: u64,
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
    quiet: usize,
    overlap: usize,
}

impl Windows {
    pub(crate) fn new(kind: LiveAudioKind, origin_ms: u64) -> Self {
        Self {
            kind,
            origin_ms,
            at: 0,
            frame: Zeroizing::new(Vec::with_capacity(FRAME)),
            audio: Zeroizing::new(Vec::with_capacity(MAX_WINDOW)),
            preroll: Zeroizing::new(Vec::with_capacity(PRE_ROLL + FRAME)),
            voice: 0,
            quiet: 0,
            overlap: 0,
        }
    }

    pub(crate) fn unfinished_ms(&self) -> u64 {
        if self.voice < MIN_VOICE {
            return 0;
        }
        ms((self.audio.len().saturating_sub(self.overlap) + self.frame.len()) as u64)
    }

    pub(crate) fn push(&mut self, mut samples: &[i16], mut send: impl FnMut(Window)) {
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
                let cut = self.audio.len() >= MAX_WINDOW;
                if cut || self.quiet >= END_SILENCE {
                    let audio = std::mem::replace(
                        &mut self.audio,
                        Zeroizing::new(Vec::with_capacity(MAX_WINDOW)),
                    );
                    let overlap = self.overlap;
                    self.overlap = 0;
                    if self.voice >= MIN_VOICE {
                        if cut {
                            self.audio
                                .extend_from_slice(&audio[audio.len() - OVERLAP..]);
                            self.overlap = OVERLAP;
                        }
                        let len = audio.len() as u64;
                        send(Window {
                            audio: CapturedAudio {
                                samples: audio,
                                sample_rate: CAPTURE_RATE,
                                channels: 1,
                                labels: self.kind.labels(),
                            },
                            offset_ms: self.origin_ms + ms(self.at - len),
                            speech_end_ms: self.origin_ms + ms(self.at - self.quiet as u64),
                            overlap_ms: ms(overlap as u64),
                            duration_ms: ms(len),
                            submitted: std::time::Instant::now(),
                        });
                    }
                    self.voice = 0;
                    self.quiet = 0;
                }
            }
            self.frame.zeroize();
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
        let mut windows = Windows::new(LiveAudioKind::Microphone, 0);
        windows.push(&[0; FRAME * 2], |_| panic!("silence produced a window"));
        let mut seed = 29u32;
        let noise: Vec<_> = (0..MAX_WINDOW)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                ((seed >> 16) as i16) / 8
            })
            .collect();
        windows.push(&noise, |_| panic!("white noise produced a window"));
    }

    #[test]
    fn bounded_windows_overlap_and_flush_at_silence() {
        let mut windows = Windows::new(LiveAudioKind::Microphone, 53);
        let mut results = Vec::new();
        let voice = vec![2048; MAX_WINDOW + CAPTURE_RATE];
        windows.push(&voice, |part| results.push(part));
        windows.push(&vec![0; CAPTURE_RATE], |part| results.push(part));
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].duration_ms, 5000);
        assert_eq!(results[1].offset_ms, 4253);
        assert_eq!(results[1].overlap_ms, 800);
        assert_eq!(results[1].speech_end_ms, 6053);
        assert_eq!(windows.unfinished_ms(), 0);
    }
}
