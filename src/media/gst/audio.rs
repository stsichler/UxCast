//! System audio capture.

use std::time::Duration;

use anyhow::Result;

use super::platform::SYSTEM_AUDIO;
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
pub struct Audio(Pipeline);

impl Audio {
    pub fn start(cfg: &AudioConfig) -> Result<Self> {
        Ok(Self(Pipeline::start(&cfg.pipeline())?))
    }

    /// Next samples (16 bit, interleaved) with the capture time of the first
    /// one, or `None` after `timeout`.
    pub fn next(&mut self, timeout: Duration) -> Result<Option<Unit>> {
        self.0.next(timeout)
    }
}
