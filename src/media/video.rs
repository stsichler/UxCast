//! Encoded screen: settings, choice of the encoder, and the stream of frames.
//! Capture and encoding are up to the backend (see [`super`]).

use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;

use super::backend::{self, Attempt, Capture, Encoder};
#[cfg(all(test, gst))]
use super::bitstream::nal_units;
use super::bitstream::{Codec, ParameterSets, SpsCache, clean_au, codec_data};

/// Time the encoder gets to deliver its first frame before it counts as broken.
pub(super) const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// Initial size of reused buffers for one encoded frame; enough for usual
/// keyframes, so that they do not grow while streaming.
pub const FRAME_BUFFER: usize = 1 << 20;

/// How long to wait for the desktop to say that it ended the capture, after
/// the stream failed: it stops the stream first.
const CLOSING: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum VideoSource {
    #[cfg_attr(
        target_os = "linux",
        doc = "The screen: Wayland in a Wayland session, else X11"
    )]
    #[cfg_attr(windows, doc = "The primary monitor, or the one of --monitor")]
    Screen,
    /// X11 screen ($DISPLAY)
    #[cfg(target_os = "linux")]
    X11,
    /// Wayland screen via the desktop's ScreenCast portal (PipeWire)
    #[cfg(target_os = "linux")]
    Wayland,
    /// Moving test pattern
    Test,
}

/// Codec choice; `Auto` takes H.265 when a hardware encoder for it works.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum CodecChoice {
    Auto,
    H264,
    H265,
}

/// What to do if screen and video differ in shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Zoom {
    /// Show the whole screen, with black bars
    Fit,
    /// No black bars: cut off the edges of the screen
    Fill,
    /// No black bars: distort the picture
    Stretch,
}

#[derive(Clone, Debug)]
pub struct VideoConfig {
    pub source: VideoSource,
    pub part: super::sources::Part,
    pub codec: CodecChoice,
    pub encoder: Encoder,
    /// Output size.
    pub width: u32,
    pub height: u32,
    pub zoom: Zoom,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Frames from one keyframe to the next.
    pub keyframe_interval: u32,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            source: VideoSource::Screen,
            part: Default::default(),
            codec: CodecChoice::Auto,
            encoder: Encoder::Auto,
            width: 1920,
            height: 1080,
            zoom: Zoom::Fit,
            fps: 30,
            bitrate_kbps: 6000,
            keyframe_interval: 60,
        }
    }
}

impl VideoConfig {
    /// Fails if the screen cannot be captured now, before anything starts.
    pub fn check(&self) -> Result<()> {
        #[cfg(windows)]
        if self.source == VideoSource::Screen && crate::os::screen_locked() {
            bail!(
                "Windows does not let programs capture a locked screen or a request for \
                 administrator rights; unlock or answer it, then try again"
            );
        }
        Ok(())
    }

    /// Codec and encoder pairs to try, best first.
    pub(super) fn candidates(&self) -> Result<Vec<(Codec, Encoder)>> {
        let encoders: &[Encoder] = match self.encoder {
            Encoder::Auto => Encoder::CANDIDATES,
            e => &[e],
        };
        let pairs = |codec: Codec, hardware_only: bool| {
            encoders
                .iter()
                .filter(move |e| !hardware_only || e.is_hardware())
                .filter(move |e| e.supports(codec))
                .map(move |&e| (codec, e))
        };
        let list: Vec<_> = match self.codec {
            CodecChoice::H264 => pairs(Codec::H264, false).collect(),
            CodecChoice::H265 => pairs(Codec::H265, true).collect(),
            CodecChoice::Auto => pairs(Codec::H265, true)
                .chain(pairs(Codec::H264, false))
                .collect(),
        };
        if list.is_empty() {
            bail!("encoder {:?} cannot do H.265", self.encoder);
        }
        Ok(list)
    }
}

#[derive(Clone, Debug)]
pub struct VideoFrame {
    pub codec: Codec,
    /// One access unit: NAL units, each preceded by its 4-byte big-endian length.
    pub data: Vec<u8>,
    /// Capture time (see [`crate::clock::now`]).
    pub time: Duration,
    pub keyframe: bool,
    /// `avcC`/`hvcC` record; set on the first frame and whenever it changes.
    pub codec_data: Option<Vec<u8>>,
}

#[cfg(all(test, gst))]
impl VideoFrame {
    /// NAL unit types in this access unit.
    pub fn nal_types(&self) -> Vec<u8> {
        nal_units(&self.data)
            .map(|n| self.codec.nal_type(n[0]))
            .collect()
    }
}

pub struct VideoStream {
    pub(super) source: backend::Video,
    /// The captured screen; dropped after the source.
    capture: Option<Capture>,
    codec: Codec,
    encoder: Encoder,
    sps: SpsCache,
    sets: ParameterSets,
    /// The current frame; its buffer is reused.
    frame: VideoFrame,
    /// `frame` was not handed out yet.
    pending: bool,
}

impl VideoStream {
    /// Start capturing with the first codec and encoder that deliver a frame.
    pub fn start(cfg: &VideoConfig) -> Result<Self> {
        let (capture, attempts) = backend::open(cfg)?;
        for (i, attempt) in attempts.iter().enumerate() {
            match Self::try_start(cfg, attempt) {
                Ok(mut s) => {
                    s.capture = Some(capture);
                    return Ok(s);
                }
                Err(e) if i + 1 < attempts.len() => {
                    crate::status::warning!("{}: {e:#}", attempt.warning)
                }
                Err(e) => return Err(e),
            }
        }
        bail!("no video encoder found")
    }

    pub(super) fn try_start(cfg: &VideoConfig, attempt: &Attempt) -> Result<Self> {
        let codec = attempt.codec;
        let mut s = Self {
            source: backend::Video::start(cfg, attempt)?,
            capture: None,
            codec,
            encoder: attempt.encoder,
            sps: SpsCache::default(),
            sets: ParameterSets::new(),
            frame: VideoFrame {
                codec,
                data: Vec::with_capacity(FRAME_BUFFER),
                time: Duration::ZERO,
                keyframe: false,
                codec_data: None,
            },
            pending: false,
        };
        if s.next(FIRST_FRAME_TIMEOUT)?.is_none() {
            bail!("no video frame within 5 s");
        }
        s.source.fill_queues()?;
        s.next(FIRST_FRAME_TIMEOUT)?.context("no keyframe")?;
        // Nobody has seen the first frame with the codec data, and NVENC does
        // not repeat it in this keyframe
        let record = codec_data(codec, &s.sets.current);
        s.frame.codec_data = Some(record.context("invalid parameter sets")?);
        s.pending = true;
        Ok(s)
    }

    /// Whether the desktop has ended the capture; the last picture would be
    /// repeated forever. Waits for that up to `wait`: the stream may fail
    /// just before the desktop says so.
    pub fn closed(&self, wait: Duration) -> bool {
        self.capture.as_ref().is_some_and(|c| c.closed(wait))
    }

    /// The codec in use.
    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// Name of the encoder in use.
    pub fn encoder_name(&self) -> &'static str {
        self.encoder.name(self.codec)
    }

    pub fn encoder_label(&self) -> &'static str {
        self.encoder.label()
    }

    /// Next encoded frame, or `None` if none arrived within `timeout`.
    /// Works on preallocated buffers unless the codec data changes.
    pub fn next(&mut self, timeout: Duration) -> Result<Option<&VideoFrame>> {
        if std::mem::take(&mut self.pending) {
            return Ok(Some(&self.frame));
        }
        let unit = match self.source.next(timeout) {
            Ok(Some(unit)) => unit,
            Ok(None) => return Ok(None),
            // Then `closed` tells
            Err(_) if self.closed(CLOSING) => return Ok(None),
            Err(e) => return Err(e),
        };
        clean_au(
            self.codec,
            &unit.data()?,
            &mut self.sps,
            &mut self.frame.data,
        )?;
        self.frame.codec_data = None;
        if self.sets.update(self.codec, &self.frame.data) {
            let record = codec_data(self.codec, &self.sets.current);
            self.frame.codec_data = Some(record.context("invalid parameter sets")?);
        } else if self.sets.current.is_empty() {
            bail!("{} stream without parameter sets", self.codec.name());
        }
        self.frame.time = unit.time;
        self.frame.keyframe = unit.keyframe;
        Ok(Some(&self.frame))
    }
}
