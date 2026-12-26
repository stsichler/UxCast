//! Android: not yet, only what the rest of UxCast needs to build.

use std::ops::Deref;
use std::time::Duration;

use anyhow::{Result, bail};
use clap::ValueEnum;

use super::audio::AudioConfig;
use super::bitstream::Codec;
use super::sources::{Monitor, Window};
use super::video::VideoConfig;

const MISSING: &str = "UxCast cannot capture on Android yet";

pub fn init() -> Result<()> {
    Ok(())
}

/// Android asks the user what to capture.
pub fn list_sources() -> Result<Option<(Vec<Monitor>, Vec<Window>)>> {
    bail!(MISSING)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Encoder {
    /// First one that works
    Auto,
    /// MediaCodec: the encoder of the device
    Mediacodec,
}

impl Encoder {
    pub const CANDIDATES: &[Encoder] = &[Encoder::Mediacodec];

    pub fn is_hardware(self) -> bool {
        self == Encoder::Mediacodec
    }

    pub fn available(self) -> bool {
        false
    }

    pub fn label(self) -> &'static str {
        match self {
            Encoder::Auto => "auto",
            Encoder::Mediacodec => "MediaCodec",
        }
    }

    pub fn supports(self, _: Codec) -> bool {
        self == Encoder::Mediacodec
    }

    pub fn name(self, _: Codec) -> &'static str {
        self.label()
    }
}

pub struct Attempt {
    pub codec: Codec,
    pub encoder: Encoder,
    pub warning: String,
}

pub struct Capture(());

impl Capture {
    pub fn closed(&self, _wait: Duration) -> bool {
        false
    }
}

pub fn open(_: &VideoConfig) -> Result<(Capture, Vec<Attempt>)> {
    bail!(MISSING)
}

pub struct Unit {
    data: Vec<u8>,
    pub time: Duration,
    pub keyframe: bool,
}

impl Unit {
    pub fn data(&self) -> Result<impl Deref<Target = [u8]> + '_> {
        Ok(self.data.as_slice())
    }
}

pub struct Video(());

impl Video {
    pub fn start(_: &VideoConfig, _: &Attempt) -> Result<Self> {
        bail!(MISSING)
    }

    pub fn next(&mut self, _: Duration) -> Result<Option<Unit>> {
        bail!(MISSING)
    }

    pub fn fill_queues(&mut self) -> Result<()> {
        bail!(MISSING)
    }
}

pub struct Audio(());

impl Audio {
    pub fn start(_: &AudioConfig) -> Result<Self> {
        bail!(MISSING)
    }

    pub fn next(&mut self, _: Duration) -> Result<Option<Unit>> {
        bail!(MISSING)
    }

    pub fn output_delay(&mut self) -> Duration {
        Duration::ZERO
    }
}
