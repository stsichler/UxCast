//! Element `uxcastx11src`: the X11 screen at every n-th refresh, in step with it.
//!
//! Every copy locks the X server (`XGrabServer`), or it could show parts of
//! two pictures. On NVIDIA a locked copy ends only at the next refresh. The
//! compositor cannot draw meanwhile: if the lock comes too early after a
//! refresh, as it does now and then with the free-running `ximagesrc`, it
//! falls behind and many frames show the same picture. So this element
//!
//! - waits after each refresh (Present extension) until the compositor has
//!   drawn, then locks and copies ([`WAIT`]). Without refreshes (screen off)
//!   it copies at the wanted rate;
//! - copies through shared memory into a few fixed buffers, used again once
//!   the elements after it are done with them;
//! - draws the mouse pointer, which the server leaves out.
//!
//! It copies at every refresh, even if only each n-th frame is wanted: with
//! fewer locks the compositor draws now early, now late, and the frames show
//! uneven steps.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr::{self, NonNull};
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result, bail};
use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer::subclass::prelude::*;
use gstreamer_base as gst_base;
use gstreamer_base::prelude::*;
use gstreamer_base::subclass::base_src::CreateSuccess;
use gstreamer_base::subclass::prelude::*;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::present::{self, ConnectionExt as _};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, ImageOrder, Window};
use x11rb::rust_connection::RustConnection;

/// Make the element known to GStreamer.
pub fn register() -> Result<(), glib::BoolError> {
    gst::Element::register(None, "uxcastx11src", gst::Rank::NONE, X11Src::static_type())
}

/// Why the element cannot capture this X server's screen, if it cannot.
pub fn unusable() -> Option<String> {
    match Screen::open() {
        Ok(screen) if screen.present => None,
        Ok(_) => Some("the X server does not report refreshes".into()),
        Err(e) => Some(format!("{e:#}")),
    }
}

/// Frames in the queue after this element, in conversion, and the one being
/// copied.
const BUFFERS: usize = 5;

/// Part of the time between refreshes from a refresh to the copy, in percent.
/// Measured at 60 Hz (NVIDIA): 0 ms uneven, 2 to 11 ms all even.
const WAIT: u64 = 36;

/// Refresh times off by more than this from the clock (ns) come from another
/// clock.
const MAX_AGE: u64 = 500_000_000;

/// Cursor images up to this many pixels need no new memory.
const CURSOR_PIXELS: usize = 256 * 256;

/// Connection to the X server and what is known about its screen.
struct Screen {
    x: RustConnection,
    root: Window,
    width: u16,
    height: u16,
    /// Whether the server reports refreshes.
    present: bool,
}

impl Screen {
    fn open() -> Result<Self> {
        let (x, n) = RustConnection::connect(None).context("no X server")?;
        let setup = x.setup();
        let screen = &setup.roots[n];
        let root = screen.root;
        // BGRx: 24 bits of colour in 32, blue first
        let visual = (screen.allowed_depths.iter())
            .filter(|d| d.depth == screen.root_depth)
            .flat_map(|d| &d.visuals)
            .find(|v| v.visual_id == screen.root_visual);
        let bgrx = setup.image_byte_order == ImageOrder::LSB_FIRST
            && screen.root_depth == 24
            && (setup.pixmap_formats.iter()).any(|f| f.depth == 24 && f.bits_per_pixel == 32)
            && visual.is_some_and(|v| {
                (v.red_mask, v.green_mask, v.blue_mask) == (0xff_0000, 0xff00, 0xff)
            });
        if !bgrx {
            bail!("the screen has an unusual pixel format");
        }
        let shm = (x.shm_query_version().ok())
            .and_then(|c| c.reply().ok())
            .context("the X server has no MIT-SHM")?;
        if (shm.major_version, shm.minor_version) < (1, 2) {
            bail!("the X server has MIT-SHM older than 1.2");
        }
        (x.xfixes_query_version(4, 0).ok())
            .and_then(|c| c.reply().ok())
            .context("the X server has no XFIXES")?;
        let present = (x.extension_information(present::X11_EXTENSION_NAME).ok())
            .flatten()
            .is_some()
            && (x.present_query_version(1, 0).ok()).is_some_and(|c| c.reply().is_ok());
        let geometry = x.get_geometry(root)?.reply()?;
        Ok(Self {
            x,
            root,
            width: geometry.width,
            height: geometry.height,
            present,
        })
    }
}

impl Screen {
    /// Copy the picture to `seg`, with the server locked.
    fn copy(&self, seg: shm::Seg) -> Result<()> {
        let z_pixmap = ImageFormat::Z_PIXMAP.into();
        let (w, h) = (self.width, self.height);
        // All three requests at once: the lock lasts no longer than the copy
        self.x.grab_server()?;
        let copy = (self.x).shm_get_image(self.root, 0, 0, w, h, !0, z_pixmap, seg, 0)?;
        self.x.ungrab_server()?;
        copy.reply()
            .context("cannot copy the screen (has its size changed?)")?;
        Ok(())
    }
}

/// Memory for one frame, shared with the X server.
struct Segment {
    data: NonNull<u8>,
    len: usize,
}

// SAFETY: plain memory, owned by this object alone
unsafe impl Send for Segment {}

impl Segment {
    /// New memory of `len` bytes, and its file for the X server.
    fn new(len: usize) -> io::Result<(Self, OwnedFd)> {
        // SAFETY: valid name; the result is checked
        let fd = unsafe { libc::memfd_create(c"uxcast-x11".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new descriptor that nobody else owns
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        std::fs::File::from(fd.try_clone()?).set_len(len as u64)?;
        // SAFETY: maps the whole file; the result is checked
        let data = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if data == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let data = NonNull::new(data.cast()).ok_or(io::ErrorKind::OutOfMemory)?;
        Ok((Self { data, len }, fd))
    }
}

impl AsRef<[u8]> for Segment {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: mapped for `len` bytes while this object lives
        unsafe { std::slice::from_raw_parts(self.data.as_ptr(), self.len) }
    }
}

impl AsMut<[u8]> for Segment {
    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: mapped for `len` bytes while this object lives
        unsafe { std::slice::from_raw_parts_mut(self.data.as_ptr(), self.len) }
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        // SAFETY: mapped by `new`, and nobody uses it any more
        unsafe { libc::munmap(self.data.as_ptr().cast(), self.len) };
    }
}

/// The mouse pointer, as XFIXES reports it.
#[derive(Default)]
struct Cursor {
    /// ARGB, alpha premultiplied.
    pixels: Vec<u32>,
    width: usize,
    hot: (i32, i32),
    /// The shape changed since it was fetched.
    changed: bool,
}

impl Cursor {
    fn fetch(&mut self, x: &RustConnection) -> Result<()> {
        let image = x.xfixes_get_cursor_image()?.reply()?;
        self.pixels.clear();
        self.pixels.extend_from_slice(&image.cursor_image);
        self.width = image.width.into();
        self.hot = (image.xhot.into(), image.yhot.into());
        self.changed = false;
        Ok(())
    }

    /// Draw it with its hot spot at `at` into a BGRx `frame` of `width`
    /// pixels per row.
    fn draw(&self, frame: &mut [u8], width: usize, at: (i32, i32)) {
        if self.width == 0 {
            return;
        }
        let (left, top) = (at.0 - self.hot.0, at.1 - self.hot.1);
        let height = frame.len() / 4 / width;
        for (row, line) in self.pixels.chunks_exact(self.width).enumerate() {
            let Ok(y) = usize::try_from(top + row as i32) else {
                continue;
            };
            if y >= height {
                break;
            }
            for (col, &argb) in line.iter().enumerate() {
                let Ok(x) = usize::try_from(left + col as i32) else {
                    continue;
                };
                let alpha = argb >> 24;
                if x >= width || alpha == 0 {
                    continue;
                }
                let at = (y * width + x) * 4;
                let pixel: &mut [u8; 4] = (&mut frame[at..at + 4]).try_into().expect("4 bytes");
                // BGRx and ARGB in little-endian memory: blue first in both
                for (i, channel) in pixel.iter_mut().take(3).enumerate() {
                    let over = (argb >> (8 * i)) & 0xff;
                    let under = u32::from(*channel);
                    *channel = (over + under * (255 - alpha) / 255).min(255) as u8;
                }
            }
        }
    }
}

/// Copies frames from the X server.
struct Grabber {
    screen: Screen,
    /// The fixed buffers with their memory in the X server.
    frames: Vec<(shm::Seg, gst::Buffer)>,
    /// Refreshes per frame.
    every: u64,
    /// Number of the last refresh reported, and of the last one passed on.
    msc: Option<u64>,
    taken: Option<u64>,
    /// Number of the last refresh asked to be reported.
    asked: u64,
    /// Wanted time from frame to frame (ns).
    interval: u64,
    /// Clock time of the last frame (ns).
    last: u64,
    /// Base time of the pipeline (ns): clock time at running time 0.
    base: u64,
    cursor: Cursor,
    /// Reported once each: frames left out because all buffers were in use;
    /// refresh times from another clock.
    busy: bool,
    implausible: bool,
}

impl Grabber {
    fn new(fps: u32, every: u32) -> Result<Self> {
        let screen = Screen::open()?;
        let x = &screen.x;
        let len = usize::from(screen.width) * usize::from(screen.height) * 4;
        let mut frames = Vec::with_capacity(BUFFERS);
        for _ in 0..BUFFERS {
            let (segment, fd) = Segment::new(len).context("no shared memory")?;
            let seg = x.generate_id()?;
            x.shm_attach_fd(seg, fd, false)?.check()?;
            frames.push((seg, gst::Buffer::from_mut_slice(segment)));
        }
        x.xfixes_select_cursor_input(screen.root, xfixes::CursorNotifyMask::DISPLAY_CURSOR)?;
        if screen.present {
            let eid = x.generate_id()?;
            let complete = present::EventMask::COMPLETE_NOTIFY;
            x.present_select_input(eid, screen.root, complete)?
                .check()?;
            // Target 0 has passed: reported at once, then each next refresh
            x.present_notify_msc(screen.root, 0, 0, 0, 0)?;
        }
        x.flush()?;
        let interval = 1_000_000_000 / u64::from(fps.max(1));
        let mut pixels = Vec::new();
        pixels.reserve_exact(CURSOR_PIXELS);
        Ok(Self {
            screen,
            frames,
            every: every.max(1).into(),
            msc: None,
            taken: None,
            asked: 0,
            interval,
            last: 0,
            base: 0,
            cursor: Cursor {
                pixels,
                changed: true,
                ..Default::default()
            },
            busy: false,
            implausible: false,
        })
    }

    fn caps(&self, fps: u32) -> gst::Caps {
        gst::Caps::builder("video/x-raw")
            .field("format", "BGRx")
            .field("width", i32::from(self.screen.width))
            .field("height", i32::from(self.screen.height))
            .field("framerate", gst::Fraction::new(fps as i32, 1))
            .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
            .build()
    }

    /// The next frame. `clock` gives the clock time (ns); returns `None`
    /// when `wake` is signalled.
    fn next(&mut self, clock: impl Fn() -> u64, wake: &OwnedFd) -> Result<Option<gst::Buffer>> {
        loop {
            while let Some(event) = self.screen.x.poll_for_event()? {
                if let Some(frame) = self.event(event, &clock, wake)? {
                    return Ok(Some(frame));
                }
            }
            let now = clock();
            // Refreshes may pause (screen off); not mistaken for that
            let wait = if self.screen.present { 3 } else { 1 };
            let deadline = self.last + self.interval * wait;
            if now >= deadline {
                if let Some(frame) = self.grab(now, &clock)? {
                    return Ok(Some(frame));
                }
                continue;
            }
            self.screen.x.flush()?;
            if wait_for(Some(&self.screen.x), wake, deadline - now)? {
                return Ok(None);
            }
        }
    }

    fn event(
        &mut self,
        event: Event,
        clock: impl Fn() -> u64,
        wake: &OwnedFd,
    ) -> Result<Option<gst::Buffer>> {
        match event {
            Event::PresentCompleteNotify(e) if e.kind == present::CompleteKind::NOTIFY_MSC => {
                // The next two: the server may answer a request late, and
                // then reports a later refresh twice
                let x = &self.screen.x;
                for target in (self.asked.max(e.msc) + 1)..=e.msc + 2 {
                    x.present_notify_msc(self.screen.root, 0, target, 0, 0)?;
                    self.asked = target;
                }
                x.flush()?;
                if self.msc.is_some_and(|msc| e.msc <= msc) {
                    return Ok(None);
                }
                self.msc = Some(e.msc);
                let now = clock();
                // NVIDIA's driver reports no time; then that of the arrival
                let mut time = e.ust * 1000;
                if e.ust == 0 {
                    time = now;
                } else if !(now.saturating_sub(MAX_AGE)..=now + 1_000_000).contains(&time) {
                    if !self.implausible {
                        self.implausible = true;
                        eprintln!("warning: refresh times of the X server do not fit the clock");
                    }
                    time = now;
                }
                let copy = time + self.interval / self.every * WAIT / 100;
                if wait_for(None, wake, copy.saturating_sub(now))? {
                    return Ok(None); // `next` sees it, too
                }
                // By number: their arrival varies by a few ms
                let since = self.taken.map(|taken| e.msc.saturating_sub(taken));
                if since.is_some_and(|n| n < self.every) {
                    self.skip()?;
                    return Ok(None);
                }
                // Keep the beat when one was lost
                self.taken = Some(e.msc - since.map_or(0, |n| n % self.every));
                return self.grab(time, clock);
            }
            Event::XfixesCursorNotify(_) => self.cursor.changed = true,
            Event::Error(e) if e.extension_name.as_deref() == Some(present::X11_EXTENSION_NAME) => {
                // Copied at the wanted rate instead
                self.screen.present = false;
            }
            Event::Error(e) => bail!("X server: {e:?}"),
            _ => {}
        }
        Ok(None)
    }

    /// Copy the screen for nothing, only for the rhythm of the compositor.
    fn skip(&mut self) -> Result<()> {
        match self.frames.iter().find(|(_, b)| unused(b)) {
            Some((seg, _)) => self.screen.copy(*seg),
            None => Ok(()),
        }
    }

    /// Copy the screen, refreshed at `time`; `None` if all buffers are in use.
    fn grab(&mut self, time: u64, clock: impl Fn() -> u64) -> Result<Option<gst::Buffer>> {
        let before = std::mem::replace(&mut self.last, time);
        let Some((seg, buffer)) = self.frames.iter_mut().find(|(_, b)| unused(b)) else {
            if !self.busy {
                self.busy = true;
                eprintln!("warning: X11 frames left out, encoding falls behind");
            }
            return Ok(None);
        };
        let s = &self.screen;
        s.copy(*seg)?;
        // If the server waited for the next refresh, that is what it copied
        let refresh = self.interval / self.every;
        let time = if clock().saturating_sub(time) > refresh * 3 / 4 {
            time + refresh
        } else {
            time
        };
        let time = time.max(before + 1);
        self.last = time;
        if self.cursor.changed {
            self.cursor.fetch(&s.x)?;
        }
        let pointer = s.x.query_pointer(s.root)?.reply()?;
        let frame = buffer.get_mut().expect("unused");
        if pointer.same_screen {
            let mut map = frame.map_writable().context("cannot write to a frame")?;
            let at = (pointer.root_x.into(), pointer.root_y.into());
            self.cursor.draw(&mut map, s.width.into(), at);
        }
        frame.set_pts(gst::ClockTime::from_nseconds(
            time.saturating_sub(self.base),
        ));
        frame.set_duration(gst::ClockTime::from_nseconds(self.interval));
        Ok(Some(buffer.clone()))
    }
}

/// Whether nobody after this element holds `buffer` or its memory any more.
fn unused(buffer: &gst::Buffer) -> bool {
    let memory = buffer
        .peek_memory(0)
        .as_ptr()
        .cast::<gst::ffi::GstMiniObject>();
    // SAFETY: a valid memory object, held by the buffer
    buffer.is_writable() && unsafe { gst::ffi::gst_mini_object_is_writable(memory) } != 0
}

/// Wait up to `ns`, or for news from the X server `x`; true if `wake` is signalled.
fn wait_for(x: Option<&RustConnection>, wake: &OwnedFd, ns: u64) -> Result<bool> {
    let x = x.map_or(-1, |x| x.stream().as_raw_fd()); // -1: ignored
    let mut fds = [x, wake.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    let timeout = libc::timespec {
        tv_sec: (ns / 1_000_000_000) as libc::time_t,
        tv_nsec: (ns % 1_000_000_000) as libc::c_long,
    };
    // SAFETY: valid descriptors and times
    if unsafe { libc::ppoll(fds.as_mut_ptr(), 2, &timeout, ptr::null()) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e.into());
        }
    }
    Ok(fds[1].revents & libc::POLLIN != 0)
}

glib::wrapper! {
    pub struct X11Src(ObjectSubclass<imp::X11Src>)
        @extends gst_base::PushSrc, gst_base::BaseSrc, gst::Element, gst::Object;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

mod imp {
    use super::*;
    use std::sync::LazyLock;

    pub struct X11Src {
        fps: Mutex<u32>,
        every: Mutex<u32>,
        grabber: Mutex<Option<Grabber>>,
        /// Signalled to end waiting (eventfd).
        wake: OwnedFd,
    }

    impl X11Src {
        fn setting(&self, spec: &glib::ParamSpec) -> &Mutex<u32> {
            match spec.name() {
                "every" => &self.every,
                _ => &self.fps,
            }
        }

        fn clock_time(&self) -> u64 {
            let clock = self
                .obj()
                .clock()
                .unwrap_or_else(|| gst::SystemClock::obtain().upcast());
            clock.time().nseconds()
        }

        fn signal(&self, value: u64) {
            // SAFETY: writes 8 bytes to an eventfd
            unsafe { libc::write(self.wake.as_raw_fd(), (&raw const value).cast(), 8) };
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for X11Src {
        const NAME: &'static str = "UxCastX11Src";
        type Type = super::X11Src;
        type ParentType = gst_base::PushSrc;

        fn new() -> Self {
            // SAFETY: plain call; the result is checked
            let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
            assert!(fd >= 0, "no eventfd: {}", io::Error::last_os_error());
            Self {
                fps: Mutex::new(30),
                every: Mutex::new(1),
                grabber: Mutex::new(None),
                // SAFETY: a new descriptor that nobody else owns
                wake: unsafe { OwnedFd::from_raw_fd(fd) },
            }
        }
    }

    impl ObjectImpl for X11Src {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: LazyLock<[glib::ParamSpec; 2]> = LazyLock::new(|| {
                [("fps", 30), ("every", 1)].map(|(name, default)| {
                    glib::ParamSpecUInt::builder(name)
                        .minimum(1)
                        .default_value(default)
                        .build()
                })
            });
            &*PROPERTIES
        }

        fn set_property(&self, _id: usize, value: &glib::Value, spec: &glib::ParamSpec) {
            *lock(self.setting(spec)) = value.get().expect("checked by GLib");
        }

        fn property(&self, _id: usize, spec: &glib::ParamSpec) -> glib::Value {
            lock(self.setting(spec)).to_value()
        }

        fn constructed(&self) {
            self.parent_constructed();
            let src = self.obj();
            src.set_live(true);
            src.set_format(gst::Format::Time);
        }
    }

    impl GstObjectImpl for X11Src {}

    impl ElementImpl for X11Src {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
                gst::subclass::ElementMetadata::new(
                    "X11 screen",
                    "Source/Video",
                    "Copies the X11 screen after each refresh",
                    "UxCast",
                )
            });
            Some(&*METADATA)
        }

        fn pad_templates() -> &'static [gst::PadTemplate] {
            static TEMPLATES: LazyLock<[gst::PadTemplate; 1]> = LazyLock::new(|| {
                let caps = gst::Caps::builder("video/x-raw")
                    .field("format", "BGRx")
                    .build();
                [gst::PadTemplate::new(
                    "src",
                    gst::PadDirection::Src,
                    gst::PadPresence::Always,
                    &caps,
                )
                .expect("valid template")]
            });
            &*TEMPLATES
        }
    }

    impl BaseSrcImpl for X11Src {
        fn start(&self) -> Result<(), gst::ErrorMessage> {
            let grabber = Grabber::new(*lock(&self.fps), *lock(&self.every)).map_err(|e| {
                gst::error_msg!(gst::ResourceError::OpenRead, ["X11 screen: {e:#}"])
            })?;
            *lock(&self.grabber) = Some(grabber);
            Ok(())
        }

        fn stop(&self) -> Result<(), gst::ErrorMessage> {
            *lock(&self.grabber) = None;
            Ok(())
        }

        fn caps(&self, filter: Option<&gst::Caps>) -> Option<gst::Caps> {
            let caps = match &*lock(&self.grabber) {
                Some(g) => g.caps(*lock(&self.fps)),
                None => self.obj().src_pad().pad_template_caps(),
            };
            Some(match filter {
                Some(f) => f.intersect_with_mode(&caps, gst::CapsIntersectMode::First),
                None => caps,
            })
        }

        fn unlock(&self) -> Result<(), gst::ErrorMessage> {
            self.signal(1);
            Ok(())
        }

        fn unlock_stop(&self) -> Result<(), gst::ErrorMessage> {
            let mut count = 0u64;
            // SAFETY: reads 8 bytes from an eventfd (fails if none was written)
            unsafe { libc::read(self.wake.as_raw_fd(), (&raw mut count).cast(), 8) };
            Ok(())
        }
    }

    impl PushSrcImpl for X11Src {
        fn create(
            &self,
            _buffer: Option<&mut gst::BufferRef>,
        ) -> Result<CreateSuccess, gst::FlowError> {
            let mut grabber = lock(&self.grabber);
            let grabber = grabber.as_mut().ok_or(gst::FlowError::Flushing)?;
            grabber.base = self.obj().base_time().map_or(0, gst::ClockTime::nseconds);
            let buffer = match grabber.next(|| self.clock_time(), &self.wake) {
                Ok(Some(buffer)) => buffer,
                Ok(None) => return Err(gst::FlowError::Flushing),
                Err(e) => {
                    gst::element_imp_error!(self, gst::ResourceError::Read, ["{e:#}"]);
                    return Err(gst::FlowError::Error);
                }
            };
            Ok(CreateSuccess::NewBuffer(buffer))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gstreamer_app as gst_app;

    #[test]
    fn pointer_drawn_over_the_picture() {
        let cursor = Cursor {
            // opaque red, half transparent white (premultiplied), clear
            pixels: vec![0xffff_0000, 0x8080_8080, 0, 0xffff_0000],
            width: 2,
            hot: (1, 1),
            changed: false,
        };
        let mut frame = [0x10u8; 3 * 3 * 4];
        cursor.draw(&mut frame, 3, (2, 2));
        fn at(frame: &[u8], x: usize, y: usize) -> [u8; 3] {
            frame[(y * 3 + x) * 4..][..3].try_into().unwrap()
        }
        assert_eq!(at(&frame, 1, 1), [0, 0, 0xff], "BGR");
        assert_eq!(at(&frame, 2, 1), [0x87, 0x87, 0x87]);
        assert_eq!(at(&frame, 1, 2), [0x10, 0x10, 0x10]);
        assert_eq!(at(&frame, 0, 0), [0x10, 0x10, 0x10], "outside");
        // Partly off the picture
        cursor.draw(&mut frame, 3, (0, 0));
        assert_eq!(at(&frame, 0, 0), [0, 0, 0xff]);
    }

    /// Needs an X server; skipped without one.
    #[test]
    fn frames_in_step_with_the_screen() {
        crate::media::init().unwrap();
        if let Some(why) = unusable() {
            eprintln!("{why}, skipped");
            return;
        }
        let pipeline = gst::parse::launch("uxcastx11src fps=60 ! appsink name=sink sync=false")
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let sink = (pipeline.by_name("sink").unwrap())
            .downcast::<gst_app::AppSink>()
            .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let mut times = Vec::new();
        for _ in 0..31 {
            let sample = sink.try_pull_sample(gst::ClockTime::from_seconds(2));
            let sample = sample.expect("frame within 2 s");
            let caps = sample.caps().unwrap().structure(0).unwrap().to_owned();
            assert_eq!(caps.get::<&str>("format").unwrap(), "BGRx");
            times.push(sample.buffer().unwrap().pts().unwrap().nseconds());
        }
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(times.windows(2).all(|t| t[0] < t[1]), "{times:?}");
        let mean = (times[30] - times[0]) / 30;
        assert!(
            (3_000_000..42_000_000).contains(&mean),
            "{mean} ns per frame"
        );
    }
}
