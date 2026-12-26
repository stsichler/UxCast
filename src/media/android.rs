//! Android: MediaCodec encodes what the app draws into the encoder's input
//! surface (see `app.rs`). No sound yet.
//!
//! The system scales the screen to the size of the video, with black bars. An
//! unchanged screen gives only a few frames, then none until it changes.

use std::ffi::CStr;
use std::ptr::{NonNull, null_mut};
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use clap::ValueEnum;

use super::audio::AudioConfig;
use super::bitstream::Codec;
use super::frames::{Pool, Unit};
use super::sources::{Monitor, Part, Window};
use super::video::{FRAME_BUFFER, VideoConfig, VideoSource, Zoom};

mod ffi;

use ffi::ANativeWindow;

/// Only one encoded frame is in use at a time; a spare one.
const UNIT_BUFFERS: usize = 2;

/// Limit for the encoder to deliver the keyframe asked for.
const KEYFRAME_TIMEOUT: Duration = Duration::from_secs(2);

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

/// A reference to the surface into which the screen is drawn.
pub struct Surface(NonNull<ANativeWindow>);

// SAFETY: windows are thread-safe and count their references
unsafe impl Send for Surface {}

impl Surface {
    pub fn as_ptr(&self) -> *mut ANativeWindow {
        self.0.as_ptr()
    }
}

impl Clone for Surface {
    fn clone(&self) -> Self {
        // SAFETY: valid as long as `self`
        unsafe { ffi::ANativeWindow_acquire(self.as_ptr()) };
        Self(self.0)
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: this reference is ours
        unsafe { ffi::ANativeWindow_release(self.as_ptr()) };
    }
}

/// The surface of the newest encoder, until the app takes it.
static SURFACE: Mutex<Option<Surface>> = Mutex::new(None);
static OFFERED: Condvar = Condvar::new();

fn offer(surface: Surface) {
    *SURFACE.lock().unwrap_or_else(|e| e.into_inner()) = Some(surface);
    OFFERED.notify_all();
}

/// Wait for an encoder that needs the screen; `None` if there is none within
/// `timeout`. A new surface replaces the one before.
pub fn next_surface(timeout: Duration) -> Option<Surface> {
    let lock = SURFACE.lock().unwrap_or_else(|e| e.into_inner());
    let waited = OFFERED.wait_timeout_while(lock, timeout, |s| s.is_none());
    waited.unwrap_or_else(|e| e.into_inner()).0.take()
}

/// An encoder of the device.
struct MediaCodec(NonNull<ffi::AMediaCodec>);

// SAFETY: MediaCodec may be used from any thread
unsafe impl Send for MediaCodec {}

impl Drop for MediaCodec {
    fn drop(&mut self) {
        // SAFETY: ours, and not used any more
        unsafe {
            // Android 11 crashes in its software encoder without this; fails
            // if it was not started
            ffi::AMediaCodec_stop(self.0.as_ptr());
            ffi::AMediaCodec_delete(self.0.as_ptr());
        }
    }
}

/// Settings for MediaCodec, by the names in `MediaFormat`.
struct Format(NonNull<ffi::AMediaFormat>);

impl Format {
    fn new() -> Self {
        // SAFETY: no arguments; fails only without memory
        Self(NonNull::new(unsafe { ffi::AMediaFormat_new() }).expect("no memory"))
    }

    fn int(&self, name: &CStr, value: i32) {
        // SAFETY: valid pointers; the name is copied
        unsafe { ffi::AMediaFormat_setInt32(self.0.as_ptr(), name.as_ptr(), value) };
    }
}

impl Drop for Format {
    fn drop(&mut self) {
        // SAFETY: ours
        unsafe { ffi::AMediaFormat_delete(self.0.as_ptr()) };
    }
}

fn check(status: ffi::media_status_t, what: &str) -> Result<()> {
    ensure!(status == 0, "MediaCodec cannot {what} (error {status})");
    Ok(())
}

fn mime(codec: Codec) -> &'static CStr {
    match codec {
        Codec::H264 => c"video/avc",
        Codec::H265 => c"video/hevc",
    }
}

fn format(cfg: &VideoConfig, codec: Codec) -> Format {
    const SURFACE_INPUT: i32 = 0x7f00_0789;
    let format = Format::new();
    let interval = cfg.keyframe_interval.div_ceil(cfg.fps.max(1)).max(1);
    let ints = [
        (c"width", cfg.width as i32),
        (c"height", cfg.height as i32),
        (c"color-format", SURFACE_INPUT),
        (c"bitrate", cfg.bitrate_kbps as i32 * 1000),
        (c"bitrate-mode", 2), // constant
        (c"frame-rate", cfg.fps as i32),
        (c"i-frame-interval", interval as i32),
        (c"max-bframes", 0),
        (c"latency", 1),
        (c"priority", 0),       // real time
        (c"color-standard", 1), // BT.709
        (c"color-range", 2),    // 16-235
        (c"color-transfer", 3), // SDR
    ];
    for (name, value) in ints {
        format.int(name, value);
    }
    let raw = format.0.as_ptr();
    // SAFETY: valid pointers; the strings are copied
    unsafe {
        ffi::AMediaFormat_setString(raw, c"mime".as_ptr(), mime(codec).as_ptr());
        // The screen may be faster
        ffi::AMediaFormat_setFloat(raw, c"max-fps-to-encoder".as_ptr(), cfg.fps as f32);
        // Microseconds; the last pictures before a pause would look bad
        let period = 1_000_000 / i64::from(cfg.fps.max(1));
        ffi::AMediaFormat_setInt64(raw, c"repeat-previous-frame-after".as_ptr(), period);
    }
    format
}

impl MediaCodec {
    fn new(codec: Codec) -> Result<Self> {
        // SAFETY: a C string
        let raw = unsafe { ffi::AMediaCodec_createEncoderByType(mime(codec).as_ptr()) };
        let name = codec.name();
        Ok(Self(NonNull::new(raw).with_context(|| {
            format!("this device has no {name} encoder")
        })?))
    }

    /// Start to encode what is drawn into the surface.
    fn start(&self, cfg: &VideoConfig, codec: Codec) -> Result<Surface> {
        const ENCODE: u32 = 1;
        let format = format(cfg, codec);
        let raw = self.0.as_ptr();
        let mut window = null_mut();
        // SAFETY: valid pointers, called in the order that MediaCodec wants
        unsafe {
            let status =
                ffi::AMediaCodec_configure(raw, format.0.as_ptr(), null_mut(), null_mut(), ENCODE);
            check(status, "use these settings")?;
            check(
                ffi::AMediaCodec_createInputSurface(raw, &mut window),
                "create a surface",
            )?;
            let surface = Surface(NonNull::new(window).context("no surface")?);
            check(ffi::AMediaCodec_start(raw), "start")?;
            Ok(surface)
        }
    }

    fn request_keyframe(&self) -> Result<()> {
        let format = Format::new();
        format.int(c"request-sync", 0);
        // SAFETY: valid pointers
        let status = unsafe { ffi::AMediaCodec_setParameters(self.0.as_ptr(), format.0.as_ptr()) };
        check(status, "make a keyframe")
    }

    /// Hand the next output to `take`, with its time and flags; `None` if
    /// there is none within `timeout`.
    fn output<T>(
        &self,
        timeout: Duration,
        take: impl FnOnce(&[u8], Duration, u32) -> T,
    ) -> Result<Option<T>> {
        let raw = self.0.as_ptr();
        let end = Instant::now() + timeout;
        loop {
            let left = end.saturating_duration_since(Instant::now()).as_micros() as i64;
            let mut info = ffi::AMediaCodecBufferInfo::default();
            // SAFETY: valid pointers
            let index = unsafe { ffi::AMediaCodec_dequeueOutputBuffer(raw, &mut info, left) };
            let index = match index {
                0.. => index as usize,
                ffi::TRY_AGAIN_LATER => return Ok(None),
                ffi::OUTPUT_FORMAT_CHANGED | ffi::OUTPUT_BUFFERS_CHANGED => continue,
                e => bail!("the encoder failed (error {e})"),
            };
            let mut size = 0;
            // SAFETY: the buffer is ours until it is released, and `take`
            // cannot keep it
            let taken = unsafe {
                let start = ffi::AMediaCodec_getOutputBuffer(raw, index, &mut size);
                let (offset, len) = (info.offset.max(0) as usize, info.size.max(0) as usize);
                let valid = !start.is_null() && offset.checked_add(len).is_some_and(|n| n <= size);
                let time = Duration::from_micros(info.time.max(0) as u64);
                let taken = valid.then(|| {
                    let data = std::slice::from_raw_parts(start.add(offset), len);
                    take(data, time, info.flags)
                });
                check(
                    ffi::AMediaCodec_releaseOutputBuffer(raw, index, false),
                    "take back a buffer",
                )?;
                taken
            };
            return Ok(Some(taken.context("invalid buffer of the encoder")?));
        }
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
    if cfg.source != VideoSource::Screen {
        bail!("there is no test pattern on Android");
    }
    if cfg.part != Part::All || cfg.zoom != Zoom::Fit {
        bail!("on Android only the whole screen can be sent, with black bars");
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

pub struct Video {
    codec: MediaCodec,
    /// Kept as long as the encoder: the app draws into it.
    _surface: Surface,
    pool: Pool,
    /// Never set: the caller itself holds the buffers.
    stop: AtomicBool,
    /// Parameter sets, if the encoder delivers them apart from the frames.
    config: Vec<u8>,
    /// Room to put them before a keyframe.
    joined: Vec<u8>,
    /// The keyframe found by [`Self::fill_queues`].
    first: Option<Unit>,
}

impl Video {
    pub fn start(cfg: &VideoConfig, attempt: &Attempt) -> Result<Self> {
        let codec = MediaCodec::new(attempt.codec)?;
        let surface = codec.start(cfg, attempt.codec)?;
        offer(surface.clone());
        Ok(Self {
            codec,
            _surface: surface,
            pool: Pool::new(UNIT_BUFFERS, FRAME_BUFFER),
            stop: AtomicBool::new(false),
            config: Vec::with_capacity(1024),
            joined: Vec::with_capacity(FRAME_BUFFER),
            first: None,
        })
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
                    return pool.unit(data, time, keyframe, stop);
                }
                joined.clear();
                joined.extend_from_slice(config);
                joined.extend_from_slice(data);
                pool.unit(joined, time, keyframe, stop)
            })?;
            match unit {
                Some(None) => {}
                Some(unit) => return Ok(unit),
                None => return Ok(None),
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

pub struct Audio(());

impl Audio {
    pub fn start(_: &AudioConfig) -> Result<Self> {
        bail!("UxCast cannot send sound from Android yet, use --no-audio")
    }

    pub fn next(&mut self, _: Duration) -> Result<Option<Unit>> {
        Ok(None)
    }

    pub fn output_delay(&mut self) -> Duration {
        Duration::ZERO
    }
}
