//! Measures how late the loopback stamps sound: depending on the driver, its
//! times are up to 50 ms after the sound is heard, and Windows does not tell.
//!
//! So we play marks, look for them in the captured sound, and compare its time
//! with the one at which they are heard. The marks are noise of 17 to 19.5 kHz,
//! far too quiet to be heard, that repeats after [`PERIOD`] samples.

use std::f32::consts::TAU;

use crate::media::alac::{CHANNELS, SAMPLE_RATE};

/// Samples until the marks repeat: 0.25 s.
const PERIOD: usize = SAMPLE_RATE as usize / 4;

/// The marks are the sum of these multiples of 4 Hz.
const FIRST: usize = 17_000 / 4;
const TONES: usize = 2_500 / 4;

/// Mean level of the marks: -66 dB.
const LEVEL: f32 = 0.0005;

/// Samples that the times can be too early; the rest of the period is for late ones.
const EARLY: f64 = SAMPLE_RATE as f64 * 0.05;

/// How far the best match must stand out from the others. Chance reaches 5.
const CLEAR: f32 = 8.0;

/// Periods to add up before starting over, in case a loud sound has passed.
const TRY: usize = 8;

/// Periods with sound after which to give up: 1 min.
const LIMIT: usize = 240;

/// A jump of the output's clock (seconds) that spoils the measurement.
const JUMP: f64 = 0.001;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    Measuring,
    /// Seconds from hearing a sound to its time stamp.
    Late(f64),
    /// Other sound was too loud all the time.
    Failed,
}

pub struct Marks {
    /// One period.
    sound: Vec<f32>,
    /// Samples played so far.
    played: usize,
    /// Cosine and sine of one turn in `PERIOD` steps.
    turn: Vec<(f32, f32)>,
    /// Where each tone starts, in steps of `turn`.
    phases: Vec<usize>,
    /// Captured sound, as the strength of each tone.
    heard: Vec<(f32, f32)>,
    /// Samples in `heard`.
    count: usize,
    /// Time of the first sample in `heard`, and when the marks began.
    first: f64,
    began: f64,
    /// Whether there was any sound in this period.
    sounds: bool,
    periods: usize,
    state: State,
}

impl Marks {
    pub fn new() -> Self {
        let turn: Vec<_> = (0..PERIOD)
            .map(|i| (i as f32 / PERIOD as f32 * TAU).sin_cos())
            .map(|(sin, cos)| (cos, sin))
            .collect();
        // Any fixed random numbers do (xorshift)
        let mut random = 12345_u32;
        let phases: Vec<_> = (0..TONES)
            .map(|_| {
                random ^= random << 13;
                random ^= random >> 17;
                random ^= random << 5;
                random as usize % PERIOD
            })
            .collect();
        let volume = LEVEL * (2.0 / TONES as f32).sqrt();
        let sound = (0..PERIOD)
            .map(|i| {
                let tone = |(n, phase): (usize, usize)| turn[((FIRST + n) * i + phase) % PERIOD].0;
                phases.iter().copied().enumerate().map(tone).sum::<f32>() * volume
            })
            .collect();
        Self {
            sound,
            played: 0,
            turn,
            phases,
            heard: vec![(0.0, 0.0); TONES],
            count: 0,
            first: 0.0,
            began: 0.0,
            sounds: false,
            periods: 0,
            state: State::Measuring,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// Fill `samples` with the next marks to play.
    pub fn play(&mut self, samples: &mut [f32]) {
        for frame in samples.chunks_exact_mut(CHANNELS) {
            frame.fill(self.sound[self.played]);
            self.played = (self.played + 1) % PERIOD;
        }
    }

    /// Forget what was captured: the next sound does not follow on it.
    pub fn restart(&mut self) {
        self.heard.fill((0.0, 0.0));
        self.count = 0;
    }

    /// Captured sound. `time`: stamp of its first sample; `began`: when the
    /// first mark was heard (both in seconds).
    pub fn capture(&mut self, samples: &[f32], time: f64, began: f64) {
        if self.count > 0 && (began - self.began).abs() > JUMP {
            self.restart();
        }
        for (i, frame) in samples.chunks_exact(CHANNELS).enumerate() {
            if self.state != State::Measuring {
                return;
            }
            if self.count == 0 {
                self.first = time + i as f64 / f64::from(SAMPLE_RATE);
                self.began = began;
            }
            self.add(frame[0]);
            if self.count % PERIOD == 0 {
                self.period_ends();
            }
        }
    }

    fn add(&mut self, sample: f32) {
        if sample != 0.0 {
            self.sounds = true;
            let step = self.count % PERIOD;
            let mut at = FIRST * step % PERIOD;
            for heard in &mut self.heard {
                let (cos, sin) = self.turn[at];
                heard.0 += sample * cos;
                heard.1 -= sample * sin;
                at += step;
                if at >= PERIOD {
                    at -= PERIOD;
                }
            }
        }
        self.count += 1;
    }

    fn period_ends(&mut self) {
        // Nothing at all: the output is muted, there can be sound later
        if !std::mem::take(&mut self.sounds) {
            self.restart();
            return;
        }
        self.periods += 1;
        if let Some(mark) = self.find() {
            // The place within a period is known, not in which one
            let rate = f64::from(SAMPLE_RATE);
            let late = (self.first - self.began) * rate - mark as f64;
            let late = (late + EARLY).rem_euclid(PERIOD as f64) - EARLY;
            self.state = State::Late(late / rate);
        } else if self.periods >= LIMIT {
            self.state = State::Failed;
        } else if self.count >= TRY * PERIOD {
            self.restart();
        }
    }

    /// Which sample of the marks the first captured one is, if that is clear.
    fn find(&self) -> Option<usize> {
        let (mut best, mut squares) = ((0, 0.0), 0.0);
        for mark in 0..PERIOD {
            let mut at = FIRST * mark % PERIOD;
            let mut fit = 0.0;
            for (heard, phase) in self.heard.iter().zip(&self.phases) {
                let i = at + phase;
                let (cos, sin) = self.turn[if i < PERIOD { i } else { i - PERIOD }];
                fit += heard.0 * cos + heard.1 * sin;
                at += mark;
                if at >= PERIOD {
                    at -= PERIOD;
                }
            }
            squares += fit * fit;
            if fit > best.1 {
                best = (mark, fit);
            }
        }
        let usual = (squares / PERIOD as f32).sqrt();
        (best.1 > CLEAR * usual).then_some(best.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Capture `periods` of marks that are stamped `late`, with white noise of
    /// this level, in pieces of 10 ms.
    fn measure(late: f64, volume: f32, noise: f32, periods: usize) -> State {
        const PIECE: usize = 441;
        let rate = f64::from(SAMPLE_RATE);
        let (mut marks, mut random) = (Marks::new(), 99_u32);
        let mut piece = [0.0; PIECE * CHANNELS];
        // The capture begins later than the marks
        for _ in 0..7 {
            marks.play(&mut piece);
        }
        let heap = crate::heap_count::heap_operations(|| {
            for n in 7..7 + periods * PERIOD / PIECE {
                marks.play(&mut piece);
                for sample in &mut piece {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    let white = random as f32 / u32::MAX as f32 * 2.0 - 1.0;
                    *sample = *sample * volume + white * noise;
                }
                let heard = 1000.0 + (n * PIECE) as f64 / rate;
                marks.capture(&piece, heard + late, 1000.0);
            }
        });
        assert_eq!(heap, 0);
        marks.state()
    }

    fn assert_late(state: State, expected: f64) {
        let State::Late(late) = state else {
            panic!("{state:?}")
        };
        assert!((late - expected).abs() < 0.0001, "{late} s");
    }

    #[test]
    fn finds_the_delay() {
        for late in [-0.02, 0.0, 0.0021, 0.0467, 0.15] {
            assert_late(measure(late, 1.0, 0.0, 2), late);
        }
        // Volume at 1 %
        assert_late(measure(0.03, 0.01, 0.0, 2), 0.03);
        assert_late(measure(0.03, 1.0, 0.01, 9), 0.03);
    }

    #[test]
    fn does_not_guess() {
        assert_eq!(measure(0.03, 0.0, 0.1, 9), State::Measuring);
        assert_eq!(measure(0.03, 1.0, 0.5, 9), State::Measuring);
        // Muted
        assert_eq!(measure(0.03, 0.0, 0.0, 9), State::Measuring);
    }
}
