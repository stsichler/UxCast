//! System audio capture: 44100 Hz / 16 bit / stereo PCM in ALAC-sized frames.

use std::time::Duration;

use anyhow::{Context, Result};
use clap::ValueEnum;

use super::Pipeline;
use super::alac::{CHANNELS, FRAME_SAMPLES, SAMPLE_RATE, Samples};
use super::platform::SYSTEM_AUDIO;

/// Room for pending samples (0.5 s), far more than one capture buffer.
const PENDING: usize = SAMPLE_RATE as usize / 2 * CHANNELS;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum AudioSource {
    #[cfg_attr(
        target_os = "linux",
        doc = "System audio (monitor of the default output, PulseAudio/PipeWire)"
    )]
    #[cfg_attr(windows, doc = "System audio (what the default output plays)")]
    Monitor,
    /// 440 Hz sine tone
    Test,
}

#[derive(Clone, Debug)]
pub struct AudioConfig {
    pub source: AudioSource,
}

impl AudioConfig {
    fn pipeline(&self) -> String {
        let src = match self.source {
            AudioSource::Monitor => SYSTEM_AUDIO,
            AudioSource::Test => {
                "audiotestsrc is-live=true wave=sine freq=440 volume=0.2 samplesperbuffer=441"
            }
        };
        format!(
            "{src} ! audioconvert ! audioresample \
             ! audio/x-raw,format=S16LE,rate={SAMPLE_RATE},channels={CHANNELS},layout=interleaved \
             ! appsink name=sink sync=false max-buffers=100 drop=false"
        )
    }
}

#[derive(Clone, Debug)]
pub struct AudioFrame {
    pub samples: Samples,
    /// Index of the first sample since the stream started (for RTP timestamps).
    pub position: u64,
    /// Capture time of the first sample (see [`crate::clock::now`]).
    pub time: Duration,
}

pub struct AudioStream {
    pipeline: Pipeline,
    pending: Vec<i16>,
    /// Capture time of `pending[0]`.
    pending_time: Duration,
    position: u64,
}

fn samples_duration(samples_per_channel: usize) -> Duration {
    Duration::from_nanos(samples_per_channel as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE))
}

impl AudioStream {
    pub fn start(cfg: &AudioConfig) -> Result<Self> {
        Ok(Self {
            pipeline: Pipeline::start(&cfg.pipeline())?,
            pending: Vec::with_capacity(PENDING),
            pending_time: Duration::ZERO,
            position: 0,
        })
    }

    /// Next frame, or `None` if not enough audio arrived within `timeout`.
    pub fn next(&mut self, timeout: Duration) -> Result<Option<AudioFrame>> {
        const LEN: usize = FRAME_SAMPLES * CHANNELS;
        while self.pending.len() < LEN {
            let Some(sample) = self.pipeline.pull(timeout)? else {
                return Ok(None);
            };
            let buffer = sample.buffer().context("audio sample without buffer")?;
            let time = self
                .pipeline
                .clock_time(&sample)
                .context("audio buffer without timestamp")?;
            // follow the clock: re-anchor the pending samples on each buffer
            self.pending_time =
                time.saturating_sub(samples_duration(self.pending.len() / CHANNELS));
            let map = buffer.map_readable()?;
            self.pending.extend(
                map.chunks_exact(2)
                    .map(|b| i16::from_le_bytes([b[0], b[1]])),
            );
        }
        let mut samples = [0; LEN];
        samples.copy_from_slice(&self.pending[..LEN]);
        self.pending.drain(..LEN);
        let frame = AudioFrame {
            samples,
            position: self.position,
            time: self.pending_time,
        };
        self.position += FRAME_SAMPLES as u64;
        self.pending_time += samples_duration(FRAME_SAMPLES);
        Ok(Some(frame))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap_count::heap_operations;

    #[test]
    fn no_heap_operations_while_streaming() {
        let cfg = AudioConfig {
            source: AudioSource::Test,
        };
        let mut s = AudioStream::start(&cfg).unwrap();
        let mut frames = |n| {
            for _ in 0..n {
                let frame = s.next(Duration::from_secs(2)).unwrap();
                assert!(frame.is_some(), "audio within 2 s");
            }
        };
        frames(20);
        assert_eq!(heap_operations(|| frames(100)), 0);
    }

    #[test]
    fn test_tone_frames() {
        let mut s = AudioStream::start(&AudioConfig {
            source: AudioSource::Test,
        })
        .unwrap();
        // 2 s = 250.6 frames
        let frames: Vec<AudioFrame> = (0..250)
            .map(|_| {
                s.next(Duration::from_secs(2))
                    .unwrap()
                    .expect("audio within 2 s")
            })
            .collect();
        let age = crate::clock::now().as_secs_f64() - frames[249].time.as_secs_f64();
        assert!((0.0..1.0).contains(&age), "last frame is {age} s old");
        for (i, f) in frames.iter().enumerate() {
            assert_eq!(f.position, (i * FRAME_SAMPLES) as u64);
            assert_eq!(f.samples.len(), FRAME_SAMPLES * CHANNELS);
        }
        for pair in frames.windows(2) {
            let step = pair[1].time.as_secs_f64() - pair[0].time.as_secs_f64();
            assert!(
                (step - FRAME_SAMPLES as f64 / 44100.0).abs() < 0.001,
                "frame step {step}"
            );
        }
        // a sine at volume 0.2 peaks near 0.2 * 32767, left = right
        let peak = frames[100]
            .samples
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap();
        assert!((6000..7000).contains(&peak), "peak {peak}");
        assert!(frames[100].samples.chunks(2).all(|lr| lr[0] == lr[1]));
    }
}
