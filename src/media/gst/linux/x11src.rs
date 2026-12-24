//! Element `uxcastx11src`: the X11 screen at every n-th refresh, in step with it.
//!
//! Every copy locks the X server (`XGrabServer`), or it could show parts of
//! two pictures. On NVIDIA a locked copy ends only at the next refresh. The
//! compositor cannot draw meanwhile: if the lock comes too early after a
//! refresh, as it does now and then with the free-running `ximagesrc`, it
//! falls behind and many frames show the same picture. So this element
//!
//! - keeps the beat of the screen ([`Beat`]), waits after each refresh until
//!   the compositor has drawn, then locks and copies ([`WAIT`]);
//! - copies through shared memory into a few fixed buffers, used again once
//!   the elements after it are done with them;
//! - draws the mouse pointer, which the server leaves out.
//!
//! It copies at every refresh, even if only each n-th frame is wanted: with
//! fewer locks the compositor draws now early, now late, and the frames show
//! uneven steps.
//!
//! Instead of the whole screen it can copy a part of it, i.e. a monitor, or
//! follow a window (see [`Tracker`]).

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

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
use x11rb::protocol::present::{self, ConnectionExt as _};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, Drawable, ImageOrder, Window};
use x11rb::rust_connection::RustConnection;

use super::x11;
use super::x11part::{Rect, Tracker};
use super::x11wire::{Opcodes, Refresh, Wire, poll};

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

/// Why the element cannot capture at all, even out of step, if it cannot.
pub fn no_capture() -> Option<String> {
    Screen::open().err().map(|e| format!("{e:#}"))
}

/// Frames in the queue after this element, in conversion, and the one being
/// copied.
const BUFFERS: usize = 5;

/// Part of the time between refreshes from a refresh to the copy, in percent.
/// Measured at 60 Hz (NVIDIA): 0 ms uneven, 2 to 11 ms all even.
const WAIT: u64 = 36;

/// Copies that ended only at the next refresh, or refreshes reported, that
/// must be off the beat in a row to start it anew.
const OFF_BEAT: u32 = 5;

/// After so many copies that ended only at the next refresh, all are taken to
/// show that one. Not judged one by one: without a new picture on the screen
/// the copy does not wait, and the times would jump.
const LATE_COPIES: u32 = 5;

/// Refresh times off by more than this from the clock (ns) come from another
/// clock.
const MAX_AGE: u64 = 500_000_000;

/// Cursor images up to this many pixels need no new memory.
const CURSOR_PIXELS: usize = 256 * 256;

/// A window that changes its size gets new buffers after this time without
/// another change (ns), not at every step while the user drags its edge.
const SETTLED: u64 = 100_000_000;

/// But at the latest after this time, if it keeps changing (ns).
const LATEST: u64 = 400_000_000;

/// The captured window was closed.
static WINDOW_CLOSED: AtomicBool = AtomicBool::new(false);

/// Whether the window that was captured last has been closed.
pub fn window_closed() -> bool {
    WINDOW_CLOSED.load(Ordering::Relaxed)
}

/// What to capture: `window`, or if that is 0 `area` of the screen, or if
/// that is empty all of it.
#[derive(Clone, Copy, Default)]
struct Target {
    window: Window,
    area: Rect,
}

/// Connection to the X server and what is known about its screen.
struct Screen {
    x: RustConnection,
    root: Window,
    width: u16,
    height: u16,
    /// Whether the server reports refreshes.
    present: bool,
    op: Opcodes,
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
        let extension = |name| x.extension_information(name).ok().flatten();
        let xfixes = extension(xfixes::X11_EXTENSION_NAME).context("the X server has no XFIXES")?;
        let op = Opcodes {
            shm: extension(shm::X11_EXTENSION_NAME).map_or(0, |e| e.major_opcode),
            present: extension(present::X11_EXTENSION_NAME).map_or(0, |e| e.major_opcode),
            xfixes: xfixes.major_opcode,
            xfixes_event: xfixes.first_event,
        };
        let geometry = x.get_geometry(root)?.reply()?;
        Ok(Self {
            x,
            root,
            width: geometry.width,
            height: geometry.height,
            present,
            op,
        })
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
}

impl Cursor {
    fn fetch(&mut self, wire: &mut Wire) -> Result<()> {
        (self.width, self.hot) = wire.cursor(&mut self.pixels)?;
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

/// When the screen refreshes: at its fixed rate, corrected by refreshes that
/// were noticed. The reports of the Present extension alone do not do: without
/// movement NVIDIA's driver makes them up, 16 ms apart, with gaps.
struct Beat {
    /// Time from one refresh to the next, and of the last one (ns).
    period: u64,
    last: u64,
    known: bool,
    /// Refreshes noticed off the beat in a row.
    off: u32,
}

impl Beat {
    fn new(period: u64, now: u64) -> Self {
        Self {
            period,
            last: now,
            known: false,
            off: 0,
        }
    }

    /// Go on to the last refresh before `time`; returns how many that are.
    fn advance(&mut self, time: u64) -> u64 {
        let n = time.saturating_sub(self.last) / self.period;
        self.last += n * self.period;
        n
    }

    /// The screen has refreshed at `time`.
    fn seen(&mut self, time: u64) {
        let period = self.period as i64;
        let late = (time as i64 - self.last as i64).rem_euclid(period);
        let error = if late > period / 2 {
            late - period
        } else {
            late
        };
        let shift = if !self.known || self.off + 1 >= OFF_BEAT {
            error
        } else if error.abs() <= period / 16 {
            error / 8
        } else {
            self.off += 1;
            return;
        };
        self.known = true;
        self.off = 0;
        self.last = self.last.saturating_add_signed(shift);
    }
}

/// Copies frames from the X server.
struct Grabber {
    wire: Wire,
    /// What is copied: the screen or the picture of a window, and which part.
    from: Drawable,
    part: Rect,
    /// The pointer's position is asked for in this window, and counts from
    /// this point there.
    pointer_in: Window,
    origin: (i32, i32),
    tracker: Option<Tracker>,
    /// Clock times of the window's first and last change that were not followed
    /// yet (ns).
    changed: Option<(u64, u64)>,
    /// The frames have another size than before.
    resized: bool,
    /// The fixed buffers with their memory in the X server.
    frames: Vec<(shm::Seg, gst::Buffer)>,
    beat: Beat,
    /// Refreshes per frame, and since the last frame.
    every: u64,
    since: u64,
    /// How long a copy takes that does not wait (ns).
    copy_time: u64,
    /// Clock time of the last frame (ns).
    last: u64,
    /// Base time of the pipeline (ns): clock time at running time 0.
    base: u64,
    cursor: Cursor,
    /// Copies that ended only at the next refresh.
    late: u32,
    /// Reported once each: frames left out because all buffers were in use;
    /// refresh times from another clock.
    busy: bool,
    implausible: bool,
}

impl Grabber {
    fn new(fps: u32, target: Target, clock: impl Fn() -> u64) -> Result<Self> {
        let screen = Screen::open()?;
        let x = &screen.x;
        let tracker = (target.window != 0)
            .then(|| Tracker::new(target.window))
            .transpose()?;
        let all = Rect {
            width: screen.width,
            height: screen.height,
            ..Default::default()
        };
        let area = if target.area == Rect::default() {
            all
        } else {
            target.area
        };
        let (from, part, pointer_in, origin) = match &tracker {
            Some(t) => (t.picture, t.part, t.window, t.origin),
            None => {
                let origin = (area.x.into(), area.y.into());
                (screen.root, area, screen.root, origin)
            }
        };
        let frames = new_frames(part, |fd| match &tracker {
            Some(t) => t.attach(fd),
            None => {
                let seg = x.generate_id()?;
                x.shm_attach_fd(seg, fd, false)?.check()?;
                Ok(seg)
            }
        })?;
        let eid = x.generate_id()?;
        let Screen {
            x,
            root,
            present,
            op,
            ..
        } = screen;
        // No request is on the way: all were checked
        let mut wire = Wire::new(x, op, root);
        wire.select_cursor()?;
        if present {
            wire.select_refreshes(eid)?;
            // Number 0 has passed: reported at once, then each next refresh
            wire.report_refresh(0)?;
        }
        let mut copy_time = u64::MAX;
        for (seg, _) in &frames {
            let start = clock();
            wire.copy(from, part, *seg, false)?;
            copy_time = copy_time.min(clock().saturating_sub(start));
        }
        let fps = u64::from(fps.max(1));
        let (every, period) = x11::in_step(fps as u32).unwrap_or((1, 1_000_000_000 / fps));
        let mut pixels = Vec::new();
        pixels.reserve_exact(CURSOR_PIXELS);
        Ok(Self {
            wire,
            from,
            part,
            pointer_in,
            origin,
            tracker,
            changed: None,
            resized: false,
            frames,
            beat: Beat::new(period, clock()),
            every,
            since: every, // the first one at once
            copy_time,
            last: 0,
            base: 0,
            cursor: Cursor {
                pixels,
                ..Default::default()
            },
            late: 0,
            busy: false,
            implausible: false,
        })
    }

    fn caps(&self, fps: u32) -> gst::Caps {
        gst::Caps::builder("video/x-raw")
            .field("format", "BGRx")
            .field("width", i32::from(self.part.width))
            .field("height", i32::from(self.part.height))
            .field("framerate", gst::Fraction::new(fps as i32, 1))
            .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
            .build()
    }

    /// The next frame. `clock` gives the clock time (ns); returns `None`
    /// when `wake` is signalled.
    fn next(&mut self, clock: impl Fn() -> u64, wake: &OwnedFd) -> Result<Option<gst::Buffer>> {
        loop {
            self.follow(clock())?;
            while let Some(refresh) = self.wire.refresh()? {
                self.reported(refresh, clock())?;
            }
            let wait = self.beat.period * WAIT / 100;
            let now = clock();
            let due = self.beat.last + self.beat.period + wait;
            if now < due {
                let left = Duration::from_nanos(due - now);
                if poll(self.wire.fd(), libc::POLLIN, Some(wake), left)?.1 {
                    return Ok(None);
                }
                continue;
            }
            self.since += self.beat.advance(now - wait);
            if self.since < self.every {
                self.skip(&clock)?;
                continue;
            }
            self.since %= self.every; // keeps the beat when one was missed
            if let Some(frame) = self.grab(&clock)? {
                return Ok(Some(frame));
            }
        }
    }

    /// Keep up with the window: its size, and whether it has another picture.
    fn follow(&mut self, now: u64) -> Result<()> {
        let Some(tracker) = &mut self.tracker else {
            return Ok(());
        };
        if tracker.changed()? {
            let first = self.changed.map_or(now, |(first, _)| first);
            self.changed = Some((first, now));
        }
        if tracker.gone {
            bail!("the window was closed");
        }
        let due = |(first, last)| now >= last + SETTLED || now >= first + LATEST;
        if !self.changed.is_some_and(due) {
            return Ok(());
        }
        self.changed = None;
        // Without a picture, e.g. minimized: the last one stays
        if !tracker.update()? {
            return Ok(());
        }
        (self.from, self.origin) = (tracker.picture, tracker.origin);
        let before = std::mem::replace(&mut self.part, tracker.part);
        if (before.width, before.height) != (self.part.width, self.part.height) {
            let frames = new_frames(self.part, |fd| tracker.attach(fd))?;
            for (seg, _) in std::mem::replace(&mut self.frames, frames) {
                tracker.detach(seg)?;
            }
            self.resized = true;
        }
        Ok(())
    }

    /// Whether the captured window no longer exists.
    fn window_closed(&self) -> bool {
        self.tracker.as_ref().is_some_and(|t| t.gone || !t.exists())
    }

    /// Take note of a refresh that the server reports, if it says when it was
    /// (NVIDIA's driver does not), and ask for the next.
    fn reported(&mut self, refresh: Refresh, now: u64) -> Result<()> {
        if refresh.ust == 0 {
            return Ok(());
        }
        let time = refresh.ust * 1000;
        if (now.saturating_sub(MAX_AGE)..=now + 1_000_000).contains(&time) {
            self.beat.seen(time);
        } else if !self.implausible {
            self.implausible = true;
            crate::status::warning!("refresh times of the X server do not fit the clock");
        }
        self.wire.report_refresh(refresh.msc + 1)
    }

    /// Copy the screen, with the server locked.
    fn copy(&mut self, seg: shm::Seg, clock: impl Fn() -> u64) -> Result<()> {
        let start = clock();
        self.wire.copy(self.from, self.part, seg, true)?;
        let end = clock();
        // Much longer than it takes: the server has waited for the refresh
        if end.saturating_sub(start) > 2 * self.copy_time + self.beat.period / 16 {
            self.late = self.late.saturating_add(1);
            self.beat.seen(end);
        }
        Ok(())
    }

    /// Copy the screen for nothing, only for the rhythm of the compositor.
    fn skip(&mut self, clock: impl Fn() -> u64) -> Result<()> {
        match self.frames.iter().find(|(_, b)| unused(b)) {
            Some(&(seg, _)) => self.copy(seg, clock),
            None => Ok(()),
        }
    }

    /// Copy the screen into a frame; `None` if all buffers are in use.
    fn grab(&mut self, clock: impl Fn() -> u64) -> Result<Option<gst::Buffer>> {
        let Some(i) = self.frames.iter().position(|(_, b)| unused(b)) else {
            if !self.busy {
                self.busy = true;
                crate::status::warning!("X11 frames left out, encoding falls behind");
            }
            return Ok(None);
        };
        let refreshed = self.beat.last;
        self.copy(self.frames[i].0, clock)?;
        // If the server waits for the next refresh, that is what it copies
        let ahead = if self.late >= LATE_COPIES {
            self.beat.period
        } else {
            0
        };
        self.last = (refreshed + ahead).max(self.last + 1);
        if self.wire.cursor_changed {
            self.cursor.fetch(&mut self.wire)?;
        }
        let pointer = self.wire.pointer(self.pointer_in)?;
        let buffer = &mut self.frames[i].1;
        let frame = buffer.get_mut().expect("unused");
        if pointer.same_screen {
            let mut map = frame.map_writable().context("cannot write to a frame")?;
            let at = (pointer.at.0 - self.origin.0, pointer.at.1 - self.origin.1);
            self.cursor.draw(&mut map, self.part.width.into(), at);
        }
        frame.set_pts(gst::ClockTime::from_nseconds(
            self.last.saturating_sub(self.base),
        ));
        frame.set_duration(gst::ClockTime::from_nseconds(self.every * self.beat.period));
        Ok(Some(buffer.clone()))
    }
}

/// Buffers for frames of the size of `part`; `attach` makes their memory known
/// to the X server.
fn new_frames(
    part: Rect,
    attach: impl Fn(OwnedFd) -> Result<shm::Seg>,
) -> Result<Vec<(shm::Seg, gst::Buffer)>> {
    let len = usize::from(part.width) * usize::from(part.height) * 4;
    (0..BUFFERS)
        .map(|_| {
            let (segment, fd) = Segment::new(len).context("no shared memory")?;
            Ok((attach(fd)?, gst::Buffer::from_mut_slice(segment)))
        })
        .collect()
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
        target: Mutex<Target>,
        grabber: Mutex<Option<Grabber>>,
        /// Signalled to end waiting (eventfd).
        wake: OwnedFd,
    }

    impl X11Src {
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
                target: Mutex::default(),
                grabber: Mutex::new(None),
                // SAFETY: a new descriptor that nobody else owns
                wake: unsafe { OwnedFd::from_raw_fd(fd) },
            }
        }
    }

    impl ObjectImpl for X11Src {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: LazyLock<[glib::ParamSpec; 6]> = LazyLock::new(|| {
                let number = |name| glib::ParamSpecUInt::builder(name).build();
                [
                    glib::ParamSpecUInt::builder("fps")
                        .minimum(1)
                        .default_value(30)
                        .build(),
                    number("window"),
                    number("x"),
                    number("y"),
                    number("width"),
                    number("height"),
                ]
            });
            &*PROPERTIES
        }

        fn set_property(&self, _id: usize, value: &glib::Value, spec: &glib::ParamSpec) {
            let value: u32 = value.get().expect("checked by GLib");
            let mut target = lock(&self.target);
            let area = &mut target.area;
            match spec.name() {
                "window" => target.window = value,
                "x" => area.x = value as i16,
                "y" => area.y = value as i16,
                "width" => area.width = value as u16,
                "height" => area.height = value as u16,
                _ => *lock(&self.fps) = value,
            }
        }

        fn property(&self, _id: usize, spec: &glib::ParamSpec) -> glib::Value {
            let Target { window, area } = *lock(&self.target);
            let value = match spec.name() {
                "window" => window,
                "x" => area.x as u32,
                "y" => area.y as u32,
                "width" => area.width.into(),
                "height" => area.height.into(),
                _ => *lock(&self.fps),
            };
            value.to_value()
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
            WINDOW_CLOSED.store(false, Ordering::Relaxed);
            let (fps, target) = (*lock(&self.fps), *lock(&self.target));
            let grabber = Grabber::new(fps, target, || self.clock_time()).map_err(|e| {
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
            let mut guard = lock(&self.grabber);
            let grabber = guard.as_mut().ok_or(gst::FlowError::Flushing)?;
            grabber.base = self.obj().base_time().map_or(0, gst::ClockTime::nseconds);
            let buffer = match grabber.next(|| self.clock_time(), &self.wake) {
                Ok(Some(buffer)) => buffer,
                Ok(None) => return Err(gst::FlowError::Flushing),
                Err(e) => {
                    WINDOW_CLOSED.store(grabber.window_closed(), Ordering::Relaxed);
                    gst::element_imp_error!(self, gst::ResourceError::Read, ["{e:#}"]);
                    return Err(gst::FlowError::Error);
                }
            };
            if std::mem::take(&mut grabber.resized) {
                let caps = grabber.caps(*lock(&self.fps));
                drop(guard);
                (self.obj().set_caps(&caps)).map_err(|_| gst::FlowError::NotNegotiated)?;
            }
            Ok(CreateSuccess::NewBuffer(buffer))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gstreamer_app as gst_app;

    #[test]
    fn beat_follows_the_refreshes_seen() {
        let mut beat = Beat::new(1600, 10_000);
        beat.seen(10_500); // the first one counts at once
        assert_eq!(beat.last, 10_500);
        assert_eq!(beat.advance(10_500 + 2 * 1600 + 7), 2);
        assert_eq!(beat.last, 13_700);
        beat.seen(13_700 + 1600 + 80); // a little late: follows slowly
        assert_eq!(beat.last, 13_710);
        beat.seen(13_710 - 80);
        assert_eq!(beat.last, 13_700);
        for _ in 1..OFF_BEAT {
            beat.seen(13_700 + 700); // off the beat: ignored
            assert_eq!(beat.last, 13_700);
        }
        beat.seen(13_700 + 700); // unless it stays there
        assert_eq!(beat.last, 14_400);
    }

    #[test]
    fn pointer_drawn_over_the_picture() {
        let cursor = Cursor {
            // opaque red, half transparent white (premultiplied), clear
            pixels: vec![0xffff_0000, 0x8080_8080, 0, 0xffff_0000],
            width: 2,
            hot: (1, 1),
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
    fn no_heap_operations_while_copying() {
        gst::init().unwrap();
        if let Some(why) = unusable() {
            eprintln!("{why}, skipped");
            return;
        }
        // SAFETY: plain call; a new descriptor that nobody else owns
        let wake = unsafe { OwnedFd::from_raw_fd(libc::eventfd(0, libc::EFD_CLOEXEC)) };
        let clock = gst::SystemClock::obtain();
        let mut grabber = Grabber::new(60, Target::default(), || clock.time().nseconds()).unwrap();
        let mut frames = |n| {
            for _ in 0..n {
                let frame = grabber.next(|| clock.time().nseconds(), &wake).unwrap();
                assert!(frame.is_some());
            }
        };
        frames(10);
        assert_eq!(crate::heap_count::heap_operations(|| frames(30)), 0);
    }

    /// Needs an X server with Composite; skipped without one.
    #[test]
    fn window_copied_without_heap_operations() {
        use x11rb::protocol::xproto::{CreateWindowAux, WindowClass};
        gst::init().unwrap();
        if let Some(why) = unusable() {
            eprintln!("{why}, skipped");
            return;
        }
        let (x, screen) = x11rb::connect(None).unwrap();
        let root = x.setup().roots[screen].root;
        let window = x.generate_id().unwrap();
        // No window manager gets to see it
        let look = CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(0x0050_6070);
        let class = WindowClass::INPUT_OUTPUT;
        x.create_window(0, window, root, 0, 0, 64, 48, 0, class, 0, &look)
            .unwrap();
        x.map_window(window).unwrap().check().unwrap();
        // SAFETY: plain call; a new descriptor that nobody else owns
        let wake = unsafe { OwnedFd::from_raw_fd(libc::eventfd(0, libc::EFD_CLOEXEC)) };
        let clock = gst::SystemClock::obtain();
        let target = Target {
            window,
            ..Default::default()
        };
        let mut grabber = match Grabber::new(60, target, || clock.time().nseconds()) {
            Err(e) if e.to_string().contains("Composite") => {
                eprintln!("{e}, skipped");
                return;
            }
            grabber => grabber.unwrap(),
        };
        let mut next = || {
            let frame = grabber.next(|| clock.time().nseconds(), &wake);
            frame.map(|f| f.unwrap().size())
        };
        (0..10).for_each(|_| assert_eq!(next().unwrap(), 64 * 48 * 4));
        let count = crate::heap_count::heap_operations(|| (0..30).for_each(|_| drop(next())));
        assert_eq!(count, 0);
        x.destroy_window(window).unwrap().check().unwrap();
        assert!((0..10).any(|_| next().is_err()), "the window is gone");
        assert!(grabber.window_closed());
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
