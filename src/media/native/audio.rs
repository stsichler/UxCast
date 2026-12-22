//! System audio capture (WASAPI). Not written yet.

use std::time::Duration;

use anyhow::{Result, bail};

use super::Unit;
use crate::media::AudioConfig;

pub struct Audio;

impl Audio {
    pub fn start(_cfg: &AudioConfig) -> Result<Self> {
        bail!("sound without GStreamer is not done yet (use --no-audio)")
    }

    pub fn next(&mut self, _timeout: Duration) -> Result<Option<Unit>> {
        Ok(None)
    }

    pub fn output_delay(&mut self) -> Duration {
        Duration::ZERO
    }
}
