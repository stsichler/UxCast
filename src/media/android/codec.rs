//! Encoding with MediaCodec.

use std::ffi::CStr;
use std::ptr::{NonNull, null_mut};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use super::ffi::{self, ANativeWindow};
use crate::media::bitstream::Codec;
use crate::media::video::VideoConfig;

/// A reference to a surface into which pictures are drawn.
pub struct Surface(NonNull<ANativeWindow>);

// SAFETY: windows are thread-safe and count their references
unsafe impl Send for Surface {}

impl Surface {
    /// Takes over the reference; `None` if the pointer is null.
    ///
    /// # Safety
    /// The pointer must be null or a window whose reference is ours.
    pub unsafe fn from_raw(window: *mut ANativeWindow) -> Option<Self> {
        NonNull::new(window).map(Self)
    }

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
    // SAFETY: valid pointers; the strings are copied
    unsafe {
        let name = c"mime".as_ptr();
        ffi::AMediaFormat_setString(format.0.as_ptr(), name, mime(codec).as_ptr());
    }
    format
}

fn check(status: ffi::media_status_t, what: &str) -> Result<()> {
    ensure!(status == 0, "MediaCodec cannot {what} (error {status})");
    Ok(())
}

/// An encoder of the device.
pub struct MediaCodec {
    codec: NonNull<ffi::AMediaCodec>,
    /// Asks for a keyframe.
    sync: Format,
}

// SAFETY: MediaCodec may be used from any thread
unsafe impl Send for MediaCodec {}

impl Drop for MediaCodec {
    fn drop(&mut self) {
        // Android 11 crashes in its software encoder without this
        self.stop();
        // SAFETY: ours, and not used any more
        unsafe { ffi::AMediaCodec_delete(self.codec.as_ptr()) };
    }
}

impl MediaCodec {
    pub fn new(codec: Codec) -> Result<Self> {
        // SAFETY: a C string
        let raw = unsafe { ffi::AMediaCodec_createEncoderByType(mime(codec).as_ptr()) };
        let raw = NonNull::new(raw);
        let codec = raw.with_context(|| format!("this device has no {} encoder", codec.name()))?;
        let sync = Format::new();
        sync.int(c"request-sync", 0);
        Ok(Self { codec, sync })
    }

    /// Start to encode what is drawn into the surface.
    pub fn start(&self, cfg: &VideoConfig, codec: Codec) -> Result<Surface> {
        const ENCODE: u32 = 1;
        let format = format(cfg, codec);
        let (raw, settings) = (self.codec.as_ptr(), format.0.as_ptr());
        let mut window = null_mut();
        // SAFETY: valid pointers, called in the order that MediaCodec wants
        unsafe {
            let status = ffi::AMediaCodec_configure(raw, settings, null_mut(), null_mut(), ENCODE);
            check(status, "use these settings")?;
            let status = ffi::AMediaCodec_createInputSurface(raw, &mut window);
            check(status, "create a surface")?;
            let surface = Surface::from_raw(window).context("no surface")?;
            check(ffi::AMediaCodec_start(raw), "start")?;
            Ok(surface)
        }
    }

    /// Whoever draws into the surface does not wait for the encoder any more.
    pub fn stop(&self) {
        // SAFETY: valid pointer; fails if it does not run
        unsafe { ffi::AMediaCodec_stop(self.codec.as_ptr()) };
    }

    pub fn request_keyframe(&self) -> Result<()> {
        let (raw, sync) = (self.codec.as_ptr(), self.sync.0.as_ptr());
        // SAFETY: valid pointers
        let status = unsafe { ffi::AMediaCodec_setParameters(raw, sync) };
        check(status, "make a keyframe")
    }

    /// Hand the next output to `take`, with its time and flags; `None` if
    /// there is none within `timeout`.
    pub fn output<T>(
        &self,
        timeout: Duration,
        take: impl FnOnce(&[u8], Duration, u32) -> T,
    ) -> Result<Option<T>> {
        let raw = self.codec.as_ptr();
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
                let status = ffi::AMediaCodec_releaseOutputBuffer(raw, index, false);
                check(status, "take back a buffer")?;
                taken
            };
            return Ok(Some(taken.context("invalid buffer of the encoder")?));
        }
    }
}
