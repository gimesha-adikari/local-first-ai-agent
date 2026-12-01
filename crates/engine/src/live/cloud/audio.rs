//! 48 kHz capture to the 24 kHz a realtime server takes.

use zeroize::Zeroizing;

/// A streaming half-band low-pass filter that keeps every second sample.
#[derive(Default)]
pub(super) struct Halver {
    /// The last seven input samples, oldest first.
    window: [i16; 7],
    /// An input sample is waiting for its partner.
    pending: bool,
}

impl Halver {
    pub fn push(&mut self, samples: &[i16]) -> Zeroizing<Vec<i16>> {
        let mut output = Zeroizing::new(Vec::with_capacity(samples.len() / 2 + 1));
        for &sample in samples {
            self.window.copy_within(1.., 0);
            self.window[6] = sample;
            self.pending = !self.pending;
            if self.pending {
                continue;
            }
            // Taps [-1, 0, 9, 16, 9, 0, -1] / 32.
            let at = |index: usize| i32::from(self.window[index]);
            let sum = 9 * (at(2) + at(4)) + 16 * at(3) - at(0) - at(6);
            output.push((sum / 32).clamp(i16::MIN.into(), i16::MAX.into()) as i16);
        }
        output
    }
}

impl Drop for Halver {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.window);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(samples: &[i16]) -> Vec<i16> {
        Halver::default().push(samples).to_vec()
    }

    #[test]
    fn halves_the_rate_whatever_the_chunking() {
        let input: Vec<i16> = (0..4801).map(|n| ((n * 37) % 2001 - 1000) as i16).collect();
        let whole = all(&input);
        assert_eq!(whole.len(), 2400);
        for step in [1, 3, 960, 4800] {
            let mut halver = Halver::default();
            let pieces: Vec<i16> = input
                .chunks(step)
                .flat_map(|chunk| halver.push(chunk).to_vec())
                .collect();
            assert_eq!(pieces, whole, "step {step}");
        }
    }

    #[test]
    fn keeps_low_tones_and_removes_what_would_alias() {
        assert!(all(&[1000; 960])[4..].iter().all(|&sample| sample == 1000));
        let nyquist: Vec<i16> = (0..960)
            .map(|n| if n % 2 == 0 { 1000 } else { -1000 })
            .collect();
        assert!(all(&nyquist)[4..].iter().all(|&sample| sample == 0));
        // Loud input is clamped, not wrapped.
        for level in [i16::MAX, i16::MIN] {
            assert!(all(&[level; 96])[4..].iter().all(|&sample| sample == level));
        }
        let step: Vec<i16> = [vec![i16::MIN; 48], vec![i16::MAX; 48]].concat();
        assert!(all(&step)[26..].iter().all(|&sample| sample > 30_000));
    }
}
