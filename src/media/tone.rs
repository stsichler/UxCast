//! A test tone, as 44100 Hz / 16 bit / stereo PCM.

use std::f64::consts::TAU;
use std::time::Duration;

use super::alac::{CHANNELS, SAMPLE_RATE};
use super::frames::Unit;

/// Bytes of one sample of all channels.
const FRAME_BYTES: usize = CHANNELS * 2;

pub struct Tone {
    start: Duration,
    /// Samples (per channel) so far.
    position: u64,
}

impl Tone {
    const HERTZ: f64 = 440.0;
    const VOLUME: f64 = 0.2;
    /// Samples (per channel) in a piece of sound: 10 ms.
    const PIECE: usize = SAMPLE_RATE as usize / 100;

    pub fn start() -> Self {
        Self {
            start: crate::clock::now(),
            position: 0,
        }
    }

    fn time(&self, position: u64) -> Duration {
        self.start + Duration::from_nanos(position * 1_000_000_000 / u64::from(SAMPLE_RATE))
    }

    /// Next piece, or `None` after `timeout`; `wait` waits for a time.
    pub fn next(
        &mut self,
        timeout: Duration,
        wait: impl Fn(Duration),
        unit: impl Fn(&[u8], Duration) -> Option<Unit>,
    ) -> Option<Unit> {
        // It is complete when its last sample was "heard"
        let due = self.time(self.position + Self::PIECE as u64);
        let left = due.saturating_sub(crate::clock::now());
        if !left.is_zero() {
            wait(left.min(timeout));
        }
        if left > timeout {
            return None;
        }
        let mut data = [0; Self::PIECE * FRAME_BYTES];
        for (i, frame) in data.chunks_exact_mut(FRAME_BYTES).enumerate() {
            let seconds = (self.position + i as u64) as f64 / f64::from(SAMPLE_RATE);
            let value = (seconds * Self::HERTZ * TAU).sin() * Self::VOLUME * f64::from(i16::MAX);
            for sample in frame.chunks_exact_mut(2) {
                sample.copy_from_slice(&(value as i16).to_le_bytes());
            }
        }
        let time = self.time(self.position);
        self.position += Self::PIECE as u64;
        unit(&data, time)
    }
}
