//! Android: a thread takes the newest picture of the screen ([`screen`]) at
//! each frame time and draws it, scaled, into the input surface of a MediaCodec
//! encoder ([`gl`], [`codec`]). The app provides the screen and the sound (see
//! `app.rs`).

use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Error, Result, bail};
use clap::ValueEnum;

use super::bitstream::Codec;
use super::frames::{Pool, Unit};
use super::sources::{Monitor, Part, Window};
use super::video::{FIRST_FRAME_TIMEOUT, FRAME_BUFFER, VideoConfig, VideoSource, Zoom};
use crate::sync::lock;

mod codec;
mod ffi;
mod gl;
mod screen;
mod sound;

use codec::{MediaCodec, Surface};
use gl::Painter;
use screen::{Events, Screen, Woken};

pub use screen::{next_surface, set_hidden, set_screen_size};
pub use sound::{Audio, wanted_within as sound_wanted_within};

/// Only one encoded frame is in use at a time; a spare one.
const UNIT_BUFFERS: usize = 2;

/// Limit for the encoder to deliver the keyframe asked for.
const KEYFRAME_TIMEOUT: Duration = Duration::from_secs(2);

/// Limit for the capture thread to end; one that hangs goes on without us.
const STOP_TIMEOUT: Duration = Duration::from_millis(500);

pub fn init() -> Result<()> {
    Ok(())
}

/// Android asks the user what to capture.
pub fn list_sources() -> Result<Option<(Vec<Monitor>, Vec<Window>)>> {
    bail!("Android asks what to capture when the app starts to stream")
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
        self == Encoder::Mediacodec && MediaCodec::new(Codec::H264).is_ok()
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

/// The app captures, and says `stop` when the user or the system ends that.
pub struct Capture(());

impl Capture {
    pub fn closed(&self, _wait: Duration) -> bool {
        false
    }
}

pub fn open(cfg: &VideoConfig) -> Result<(Capture, Vec<Attempt>)> {
    if cfg.part != Part::All {
        bail!("Android asks what to capture: --monitor and --window do not work");
    }
    let attempts = cfg.candidates()?.into_iter().map(|(codec, encoder)| {
        let warning = format!("the {} encoder does not work", codec.name());
        Attempt {
            codec,
            encoder,
            warning,
        }
    });
    Ok((Capture(()), attempts.collect()))
}

/// Pictures for the encoder.
enum Source {
    Screen(Screen),
    Test,
}

/// Everything of a running capture; lives on the capture thread.
struct Session {
    source: Source,
    painter: Painter,
    events: Arc<Events>,
    zoom: Zoom,
    size: (u32, u32),
    period: Duration,
}

impl Session {
    fn start(cfg: &VideoConfig, surface: Surface, events: Arc<Events>) -> Result<Self> {
        let size = (cfg.width, cfg.height);
        let painter = Painter::new(surface, size, cfg.source == VideoSource::Screen)?;
        let source = match cfg.source {
            VideoSource::Test => Source::Test,
            VideoSource::Screen => {
                let size = screen::surface_size(cfg.zoom, size);
                Source::Screen(Screen::open(size, events.clone())?)
            }
        };
        Ok(Self {
            source,
            painter,
            events,
            zoom: cfg.zoom,
            size,
            period: Duration::from_secs(1) / cfg.fps.max(1),
        })
    }

    /// Draw the newest picture. Returns whether there was one.
    fn draw(&mut self, time: Duration) -> Result<bool> {
        match &mut self.source {
            Source::Test => self.painter.draw_pattern(time)?,
            Source::Screen(screen) => {
                let Some(picture) = screen.picture()? else {
                    return Ok(false);
                };
                if screen::hidden() {
                    self.painter.draw_black(time)?;
                    return Ok(true);
                }
                let part = screen::part(self.zoom, self.size, screen::screen_size());
                // SAFETY: the picture is valid until the next one
                unsafe { self.painter.draw(picture, part, time)? };
            }
        }
        Ok(true)
    }

    /// Capture until asked to stop.
    fn run(&mut self) -> Result<()> {
        let margin = match self.source {
            Source::Test => Duration::ZERO,
            Source::Screen(_) => self.period / 4,
        };
        let mut due = crate::clock::now();
        let mut last = Duration::ZERO;
        loop {
            let time = match self.events.wait(due, margin) {
                Woken::Stop => return Ok(()),
                Woken::Picture(time) => {
                    // In the long run this follows the screen, but not each
                    // late picture
                    due = (due * 7 + time) / 8;
                    time
                }
                Woken::Due => due,
            };
            // Encoders want rising times
            let time = time.max(last + Duration::from_millis(1));
            if self.draw(time)? {
                last = time;
            }
            due += self.period;
            let now = crate::clock::now();
            if now > due + self.period {
                // fell behind, e.g. the network held us up
                due = now;
            }
        }
    }
}

/// A running capture with encoder.
pub struct Video {
    codec: MediaCodec,
    events: Arc<Events>,
    /// The first error of the capture thread.
    failed: Arc<Mutex<Option<Error>>>,
    /// Closed when the capture thread ends.
    running: Receiver<()>,
    pool: Pool,
    /// Never set: the caller itself holds the buffers.
    stop: AtomicBool,
    /// Parameter sets, if the encoder delivers them apart from the frames.
    config: Vec<u8>,
    /// Room to put them before a keyframe.
    joined: Vec<u8>,
    /// The keyframe found by [`Self::fill_queues`].
    first: Option<Unit>,
    /// Frames since the last keyframe or since asking for one.
    frames: u32,
    /// Frames from one keyframe to the next.
    interval: u32,
}

/// Body of the capture thread; tells `ready` once it runs.
fn capture(
    cfg: &VideoConfig,
    surface: Surface,
    events: &Arc<Events>,
    ready: &SyncSender<()>,
) -> Result<()> {
    // As urgent as Android's own threads for the display; works without, too
    // SAFETY: plain values; 0: this thread
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, -8) };
    let mut session = Session::start(cfg, surface, events.clone())?;
    let _ = ready.try_send(());
    session.run()
}

impl Video {
    pub fn start(cfg: &VideoConfig, attempt: &Attempt) -> Result<Self> {
        let codec = MediaCodec::new(attempt.codec)?;
        let surface = codec.start(cfg, attempt.codec)?;
        let events = Arc::new(Events::default());
        let failed = Arc::new(Mutex::new(None));
        let (ready, running) = sync_channel(1);
        let thread = {
            let (cfg, events, failed) = (cfg.clone(), events.clone(), failed.clone());
            move || {
                let result = capture(&cfg, surface, &events, &ready);
                // Stopping makes it fail, too
                if !events.stopped() {
                    *lock(&failed) = result.err();
                }
            }
        };
        std::thread::Builder::new()
            .name("uxcast-capture".into())
            .spawn(thread)?;
        let video = Self {
            codec,
            events,
            failed,
            running,
            pool: Pool::new(UNIT_BUFFERS, FRAME_BUFFER),
            stop: AtomicBool::new(false),
            config: Vec::with_capacity(1024),
            joined: Vec::with_capacity(FRAME_BUFFER),
            first: None,
            frames: 0,
            interval: cfg.keyframe_interval.max(1),
        };
        if video.running.recv_timeout(FIRST_FRAME_TIMEOUT).is_err() {
            video.check()?;
            bail!("the capture does not start");
        }
        Ok(video)
    }

    /// Fails if the capture thread did.
    fn check(&self) -> Result<()> {
        let mut failed = lock(&self.failed);
        failed.take().map_or(Ok(()), Err)
    }

    pub fn next(&mut self, timeout: Duration) -> Result<Option<Unit>> {
        const KEYFRAME: u32 = 1;
        const CONFIG: u32 = 2;
        const END: u32 = 4;
        if let Some(unit) = self.first.take() {
            return Ok(Some(unit));
        }
        let end = Instant::now() + timeout;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let (config, joined) = (&mut self.config, &mut self.joined);
            let (pool, stop) = (&self.pool, &self.stop);
            let unit = self.codec.output(left, |data, time, flags| {
                if flags & CONFIG != 0 {
                    config.clear();
                    config.extend_from_slice(data);
                    return None;
                }
                if data.is_empty() || flags & END != 0 {
                    return None;
                }
                let keyframe = flags & KEYFRAME != 0;
                // Some encoders repeat them there by themselves
                if !keyframe || data.starts_with(config) {
                    return pool.unit(data, time, keyframe, Some(stop));
                }
                joined.clear();
                joined.extend_from_slice(config);
                joined.extend_from_slice(data);
                pool.unit(joined, time, keyframe, Some(stop))
            })?;
            match unit {
                Some(None) => {}
                Some(Some(unit)) => {
                    self.frames = if unit.keyframe { 1 } else { self.frames + 1 };
                    if self.frames > self.interval {
                        // Not every encoder keeps to the interval
                        self.codec.request_keyframe()?;
                        self.frames = 0;
                    }
                    return Ok(Some(unit));
                }
                None => return self.check().map(|()| None),
            }
        }
    }

    /// Skip what was encoded meanwhile: the next frame is a new keyframe.
    pub fn fill_queues(&mut self) -> Result<()> {
        self.codec.request_keyframe()?;
        let end = Instant::now() + KEYFRAME_TIMEOUT;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.next(left)? {
                Some(unit) if unit.keyframe => {
                    self.first = Some(unit);
                    return Ok(());
                }
                Some(_) => {}
                None => bail!("the encoder makes no keyframe"),
            }
        }
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        self.events.stop();
        // The encoder last: Android 11 may crash in its software encoder if it
        // still gets pictures. Never receives anything: this waits until the
        // thread ends.
        let ended = self.running.recv_timeout(STOP_TIMEOUT);
        if ended == Err(RecvTimeoutError::Timeout) {
            // The thread may be waiting for the encoder
            self.codec.stop();
            let _ = self.running.recv_timeout(STOP_TIMEOUT);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap_count::heap_operations;
    use crate::media::{CodecChoice, VideoStream};

    fn stream(codec: CodecChoice) -> VideoStream {
        let cfg = VideoConfig {
            source: VideoSource::Test,
            codec,
            width: 640,
            height: 360,
            ..Default::default()
        };
        VideoStream::start(&cfg).unwrap()
    }

    #[test]
    fn test_pattern() {
        let mut s = stream(CodecChoice::H264);
        let mut frames = Vec::new();
        while frames.len() < 90 {
            let f = s.next(Duration::from_secs(2)).unwrap().expect("a frame");
            frames.push((f.time, f.keyframe, f.codec_data.is_some()));
        }
        assert!(frames[0].1 && frames[0].2, "starts with a keyframe");
        assert!(frames[1..].iter().any(|f| f.1), "more keyframes");
        let span = frames[89].0 - frames[0].0;
        assert!((2.8..3.2).contains(&span.as_secs_f64()), "{span:?}");
        assert!(frames.windows(2).all(|w| w[0].0 < w[1].0));
    }

    #[test]
    fn no_heap_operations_while_streaming() {
        let mut s = stream(CodecChoice::H264);
        let mut frames = |n| {
            for _ in 0..n {
                assert!(s.next(Duration::from_secs(2)).unwrap().is_some());
            }
        };
        frames(70);
        assert_eq!(heap_operations(|| frames(70)), 0);
    }
}
