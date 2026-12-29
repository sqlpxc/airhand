//! Adjust buffered depth during continuous playback without discarding a
//! packet or inserting silence. All units below are 48 kHz source frames.
use super::{AUDIO_FRAME_MS, AUDIO_SAMPLE_RATE, FRAMES, TARGET};
use std::time::Duration;

const INTERVAL: Duration = Duration::from_millis(AUDIO_FRAME_MS as u64);
const STABLE_PACKETS: usize = 5_000 / AUDIO_FRAME_MS as usize;
const MAX_ADJUST: i32 = AUDIO_SAMPLE_RATE as i32 / 200; // ±0.5%

#[derive(Default)]
pub(super) struct Timing {
    stable: usize,
    adjust: i32,
    large_callback: bool,
}

impl Timing {
    pub(super) fn reset(&mut self) {
        self.stable = 0;
        self.adjust = 0;
    }

    pub(super) fn callback(&mut self, output_frames: usize, rate: u64) {
        // The low target must cover a complete device callback plus one
        // packet of headroom. Remember the largest demand across rebuffers;
        // a newly opened device has a fresh Timing.
        if output_frames as u64 * 1000 > rate * AUDIO_FRAME_MS as u64 {
            self.large_callback = true;
            self.reset();
        }
    }

    fn target(&self) -> usize {
        if self.stable == STABLE_PACKETS {
            2
        } else {
            TARGET
        }
    }

    pub(super) fn observe(&mut self, spacing: Duration, depth: usize) {
        if self.large_callback {
            return;
        }
        // Use packet arrival, not callback cadence. PLC and redundant blocks
        // delivered together have zero spacing and restore the safe target.
        if spacing.abs_diff(INTERVAL) >= INTERVAL / 2 {
            self.stable = 0;
        } else {
            self.stable = (self.stable + 1).min(STABLE_PACKETS);
        }
        // Smooth callback-boundary noise. Aim to correct half of the depth
        // error per second using the existing fractional resampler.
        let error = depth as i32 - (self.target() * FRAMES) as i32;
        let wanted = (error / 2).clamp(-MAX_ADJUST, MAX_ADJUST);
        self.adjust = (7 * self.adjust + wanted) / 8;
    }

    pub(super) fn step(&self) -> u64 {
        (AUDIO_SAMPLE_RATE as i32 + self.adjust) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Decoded, Jitter};
    use super::*;
    use std::time::Instant;

    fn tone(at: Instant) -> Decoded {
        Decoded {
            at,
            samples: [[0.25, 0.75]; FRAMES],
            start: false,
        }
    }

    fn settled(rate: u32) -> (Jitter, Instant) {
        let mut jitter = Jitter::new(rate);
        let mut at = Instant::now();
        let mut out = vec![0.0f32; rate as usize * AUDIO_FRAME_MS as usize / 1000];
        for _ in 0..TARGET {
            jitter.push(tone(at));
            at += INTERVAL;
        }
        jitter.write(&mut out, 1);
        for n in 1..=STABLE_PACKETS + 500 {
            let before = jitter.frames.len();
            jitter.push(tone(at));
            at += INTERVAL;
            if n < STABLE_PACKETS {
                assert_eq!(jitter.timing.target(), TARGET);
                assert_eq!(jitter.frames.len(), TARGET * FRAMES);
            }
            out.fill(0.0);
            jitter.write(&mut out, 1);
            assert!(out.iter().all(|&v| v == 0.5));
            assert!(before.abs_diff(jitter.frames.len()) <= 5);
        }
        assert_eq!(jitter.timing.target(), 2);
        // After playing one block, only one remains rather than two.
        assert!(jitter.frames.len().abs_diff(FRAMES) < FRAMES / 20);
        (jitter, at)
    }

    #[test]
    fn stable_audio_lowers_actual_depth_at_both_rates() {
        for rate in [48_000, 44_100] {
            settled(rate);
        }
    }

    #[test]
    fn a_large_device_callback_preserves_the_safe_target_across_rebuffers() {
        for rate in [48_000, 44_100] {
            let mut jitter = Jitter::new(rate);
            let mut large = [0.0f32; 2048];
            jitter.write(&mut large, 1);
            let mut at = Instant::now();
            let mut normal = vec![0.0f32; rate as usize * AUDIO_FRAME_MS as usize / 1000];
            for _ in 0..2 {
                jitter.clear();
                for i in 0..STABLE_PACKETS + 100 {
                    jitter.push(tone(at));
                    at += INTERVAL;
                    if i >= TARGET - 1 {
                        jitter.write(&mut normal, 1);
                    }
                }
                jitter.push(tone(at));
                at += INTERVAL;
                assert_eq!(jitter.timing.target(), TARGET);
                assert_eq!(jitter.timing.step(), AUDIO_SAMPLE_RATE as u64);
                large.fill(0.);
                jitter.write(&mut large, 1);
                assert!(large.iter().all(|&v| v == 0.5));
            }
        }
    }

    #[test]
    fn late_packet_restores_headroom_without_interrupting_playback() {
        let (mut jitter, mut at) = settled(AUDIO_SAMPLE_RATE);
        let mut out = [0.0f32; FRAMES];
        jitter.write(&mut out[..FRAMES / 2], 1);
        at += INTERVAL / 2;
        jitter.push(tone(at));
        assert_eq!(jitter.timing.target(), TARGET);
        jitter.write(&mut out[FRAMES / 2..], 1);
        assert!(out.iter().all(|&v| v == 0.5));
        for _ in 0..STABLE_PACKETS - 1 {
            at += INTERVAL;
            jitter.push(tone(at));
            out.fill(0.0);
            jitter.write(&mut out, 1);
            assert!(out.iter().all(|&v| v == 0.5));
        }
        assert_eq!(jitter.timing.target(), TARGET);
        assert!(jitter.frames.len() > FRAMES * 7 / 4);
    }

    #[test]
    fn underrun_and_start_restore_clean_prebuffer() {
        for start in [false, true] {
            let (mut jitter, at) = settled(AUDIO_SAMPLE_RATE);
            if !start {
                let mut tail = [0.0f32; 2 * FRAMES];
                jitter.write(&mut tail, 1);
                assert_eq!(tail[2 * FRAMES - 1], 0.0);
                assert!(!jitter.playing);
            }
            jitter.push(Decoded { start, ..tone(at) });
            assert_eq!(jitter.timing.target(), TARGET);
            assert_eq!(jitter.timing.step(), AUDIO_SAMPLE_RATE as u64);
            assert_eq!(jitter.frames.len(), FRAMES);
            let mut out = [0.0f32; FRAMES];
            jitter.write(&mut out, 1);
            assert!(out.iter().all(|&v| v == 0.0));
        }
    }
}
