//! Pictures of the screen: the app lets Android draw it into the surface of
//! an `AImageReader`.
//!
//! Android scales the screen into that surface with black bars. To fill the
//! video or to distort the picture we need the screen without them, whichever
//! way the device is held: then the surface is a square, and [`part`] cuts out
//! what is wanted.

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};

use super::codec::Surface;
use super::ffi;
use super::gl::{Part, WHOLE};
use crate::media::video::Zoom;
use crate::sync::lock;

/// Size of the surface for a video of this size.
pub fn surface_size(zoom: Zoom, (width, height): (u32, u32)) -> (u32, u32) {
    let side = width.max(height);
    match zoom {
        Zoom::Fit => (width, height),
        Zoom::Fill | Zoom::Stretch => (side, side),
    }
}

/// The part of the surface (see [`surface_size`]) for the whole video.
pub fn part(zoom: Zoom, (width, height): (u32, u32), screen: Option<(u32, u32)>) -> Part {
    let Some((w, h)) = screen.filter(|&(w, h)| w > 0 && h > 0) else {
        return WHOLE;
    };
    let (w, h) = (w as f32, h as f32);
    let longer = w.max(h);
    // Size of the screen within the square
    let mut size = [w / longer, h / longer];
    match zoom {
        Zoom::Fit => return WHOLE,
        Zoom::Stretch => {}
        Zoom::Fill => {
            let wanted = width as f32 / height as f32;
            size = [size[0].min(size[1] * wanted), size[1].min(size[0] / wanted)];
        }
    }
    // Without the outermost pixels, which may be mixed with the black bars
    let pixel = 1.0 / width.max(height) as f32;
    let [x, y] = size.map(|s| (1.0 - s) / 2.0 + pixel);
    [x, y, 1.0 - x, 1.0 - y]
}

/// Size of the screen as it is held now; the app tells it. Width in the upper
/// half; 0: unknown.
static SCREEN: AtomicU64 = AtomicU64::new(0);

pub fn set_screen_size(width: u32, height: u32) {
    SCREEN.store(u64::from(width) << 32 | u64::from(height), Relaxed);
}

pub fn screen_size() -> Option<(u32, u32)> {
    let size = SCREEN.load(Relaxed);
    (size != 0).then_some(((size >> 32) as u32, size as u32))
}

/// Whether to send black instead of the screen; the app tells it.
static HIDDEN: AtomicBool = AtomicBool::new(false);

pub fn set_hidden(hidden: bool) {
    HIDDEN.store(hidden, Relaxed);
}

pub fn hidden() -> bool {
    HIDDEN.load(Relaxed)
}

/// A surface for the screen, with its size.
pub type Offer = (Surface, (u32, u32));

/// The surface of the newest capture, until the app takes it.
static OFFER: Mutex<Option<Offer>> = Mutex::new(None);
static OFFERED: Condvar = Condvar::new();

fn offer(new: Offer) {
    *lock(&OFFER) = Some(new);
    OFFERED.notify_all();
}

/// Wait for a capture that needs the screen; `None` if there is none within
/// `timeout`. A new surface replaces the one before.
pub fn next_surface(timeout: Duration) -> Option<Offer> {
    let lock = lock(&OFFER);
    let waited = OFFERED.wait_timeout_while(lock, timeout, |s| s.is_none());
    waited.unwrap_or_else(|e| e.into_inner()).0.take()
}

/// Tells the capture thread what happened.
#[derive(Default)]
pub struct Events {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    stop: bool,
    /// When the newest picture came that was not taken yet.
    arrived: Option<Duration>,
}

/// What [`Events::wait`] waited for.
#[derive(Debug, PartialEq)]
pub enum Woken {
    Stop,
    /// A picture came at this time, close to when it was due.
    Picture(Duration),
    /// None did, or only earlier.
    Due,
}

impl Events {
    fn set(&self, change: impl FnOnce(&mut State)) {
        change(&mut lock(&self.state));
        self.changed.notify_all();
    }

    pub fn stop(&self) {
        self.set(|s| s.stop = true);
    }

    pub fn stopped(&self) -> bool {
        lock(&self.state).stop
    }

    /// Wait for the first picture after `due - margin`, but not longer than
    /// until `due + margin`. So a constant share of the screen's pictures is
    /// taken, in step with the screen.
    pub fn wait(&self, due: Duration, margin: Duration) -> Woken {
        let mut state = lock(&self.state);
        loop {
            if state.stop {
                return Woken::Stop;
            }
            if let Some(t) = state.arrived.filter(|t| *t + margin >= due) {
                state.arrived = None;
                return Woken::Picture(t);
            }
            let left = (due + margin).saturating_sub(crate::clock::now());
            if left.is_zero() {
                state.arrived = None;
                return Woken::Due;
            }
            let waited = self.changed.wait_timeout(state, left);
            state = waited.unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

unsafe extern "C" fn on_image(events: *mut c_void, _: *mut ffi::AImageReader) {
    // SAFETY: `Screen` keeps the events until the reader is gone
    let events = unsafe { &*events.cast::<Events>() };
    let now = crate::clock::now();
    events.set(|s| s.arrived = Some(now));
}

/// Holds one picture, one can be on its way to us and one with Android.
const IMAGES: i32 = 4;

pub struct Screen {
    reader: *mut ffi::AImageReader,
    /// The newest picture; also drawn again while there is no other.
    current: *mut ffi::AImage,
    /// Used by the reader.
    _events: Arc<Events>,
}

impl Screen {
    /// Ask the app for the screen.
    pub fn open(size: (u32, u32), events: Arc<Events>) -> Result<Self> {
        const RGBA: i32 = 1;
        const SAMPLED_BY_GPU: u64 = 1 << 8;
        let (width, height) = (size.0 as i32, size.1 as i32);
        let mut reader = null_mut();
        // SAFETY: valid pointers; the reader is deleted on drop, before the
        // events. Its window belongs to it, so ours needs its own reference.
        unsafe {
            let status = ffi::AImageReader_newWithUsage(
                width,
                height,
                RGBA,
                SAMPLED_BY_GPU,
                IMAGES,
                &mut reader,
            );
            ensure!(status == 0, "no buffers for the screen (error {status})");
            let screen = Self {
                reader,
                current: null_mut(),
                _events: events.clone(),
            };
            let mut listener = ffi::AImageReader_ImageListener {
                context: Arc::as_ptr(&events).cast_mut().cast(),
                on_image: Some(on_image),
            };
            let status = ffi::AImageReader_setImageListener(reader, &mut listener);
            ensure!(status == 0, "no news of the screen (error {status})");
            let mut window = null_mut();
            ffi::AImageReader_getWindow(reader, &mut window);
            ensure!(!window.is_null(), "no surface for the screen");
            ffi::ANativeWindow_acquire(window);
            offer((Surface::from_raw(window).context("no surface")?, size));
            Ok(screen)
        }
    }

    /// The newest picture; `None` before the first one. Valid until the next
    /// call.
    pub fn picture(&mut self) -> Result<Option<*mut ffi::AHardwareBuffer>> {
        const NO_BUFFER: i32 = -30001;
        let mut image = null_mut();
        // SAFETY: valid pointers; each image is deleted once
        unsafe {
            let status = ffi::AImageReader_acquireLatestImage(self.reader, &mut image);
            if status == 0 && !image.is_null() {
                ffi::AImage_delete(self.current);
                self.current = image;
            } else {
                ensure!(status == NO_BUFFER, "no picture (error {status})");
            }
            if self.current.is_null() {
                return Ok(None);
            }
            let mut buffer = null_mut();
            let status = ffi::AImage_getHardwareBuffer(self.current, &mut buffer);
            ensure!(status == 0, "no buffer of a picture (error {status})");
            Ok(Some(buffer))
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        // SAFETY: ours; null is allowed for images
        unsafe {
            ffi::AImageReader_setImageListener(self.reader, null_mut());
            ffi::AImage_delete(self.current);
            ffi::AImageReader_delete(self.reader);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIDEO: (u32, u32) = (1920, 1080);

    fn close(a: Part, b: Part) -> bool {
        a.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.002)
    }

    #[test]
    fn parts_of_the_screen() {
        let part = |zoom, screen| part(zoom, VIDEO, Some(screen));
        assert_eq!(part(Zoom::Fit, (1080, 2160)), WHOLE);
        // upright, twice as high as wide: half of the square
        let [upright, lying] = [(1080, 2160), (2160, 1080)];
        assert!(close(part(Zoom::Stretch, upright), [0.25, 0.0, 0.75, 1.0]));
        assert!(close(part(Zoom::Stretch, lying), [0.0, 0.25, 1.0, 0.75]));
        // 0.5 wide, so 0.28 high; and 0.5 high, so 0.89 wide
        assert!(close(part(Zoom::Fill, upright), [0.25, 0.359, 0.75, 0.641]));
        assert!(close(part(Zoom::Fill, lying), [0.055, 0.25, 0.945, 0.75]));
        assert_eq!(super::part(Zoom::Fill, VIDEO, None), WHOLE);
    }

    #[test]
    fn takes_pictures_when_they_are_due() {
        let events = Events::default();
        let ms = Duration::from_millis;
        let now = crate::clock::now();
        let arrive = |t| events.set(|s| s.arrived = Some(t));
        arrive(now);
        assert_eq!(events.wait(now + ms(4), ms(8)), Woken::Picture(now));
        // too early: it is shown when the next one is due
        arrive(now);
        assert_eq!(events.wait(now + ms(30), ms(8)), Woken::Due);
        assert!(crate::clock::now() >= now + ms(38));
        events.stop();
        assert_eq!(events.wait(now, ms(8)), Woken::Stop);
    }
}
