//! System audio capture.

use std::time::Duration;

use anyhow::Result;

use super::platform::{OutputDelay, SYSTEM_AUDIO};
use super::{Pipeline, Unit};
use crate::media::alac::{CHANNELS, SAMPLE_RATE};
use crate::media::{AudioConfig, AudioSource};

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

/// Running audio capture.
pub struct Audio {
    pipeline: Pipeline,
    delay: OutputDelay,
}

impl Audio {
    pub fn start(cfg: &AudioConfig) -> Result<Self> {
        super::init()?; // the thread for the delay needs it
        let delay = match cfg.source {
            AudioSource::Monitor => OutputDelay::of_default_output(),
            AudioSource::Test => OutputDelay::none(),
        };
        Ok(Self {
            pipeline: Pipeline::start(&cfg.pipeline())?,
            delay,
        })
    }

    /// Next samples (16 bit, interleaved) with the capture time of the first
    /// one, or `None` after `timeout`.
    pub fn next(&mut self, timeout: Duration) -> Result<Option<Unit>> {
        self.pipeline.next(timeout)
    }

    /// How much later than captured the samples are heard where they are
    /// played.
    pub fn output_delay(&mut self) -> Duration {
        self.delay.get()
    }
}
