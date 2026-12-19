//! Pipeline clock that ticks with the screen.
//!
//! `d3d11screencapturesrc` waits on the pipeline clock before it captures a
//! frame. GStreamer's system clock wakes up at ticks of the Windows timer
//! (15.6 ms) that have nothing to do with the screen, so movement stuttered.
//! This clock shows the same time, but waits for the desktop compositor to
//! finish a picture.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer::subclass::prelude::*;
use windows_sys::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmFlush, DwmGetCompositionTimingInfo};
use windows_sys::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer,
    TIMER_ALL_ACCESS, WaitForSingleObject,
};

glib::wrapper! {
    pub struct ScreenClock(ObjectSubclass<imp::ScreenClock>)
        @extends gst::SystemClock, gst::Clock, gst::Object;
}

impl Default for ScreenClock {
    fn default() -> Self {
        glib::Object::new()
    }
}

/// Time from one picture of the screen to the next, if known.
fn refresh_period() -> Option<Duration> {
    let mut info = DWM_TIMING_INFO {
        cbSize: size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    // SAFETY: valid pointer to a structure that knows its size
    let result = unsafe { DwmGetCompositionTimingInfo(std::ptr::null_mut(), &mut info) };
    let rate = info.rateRefresh;
    let nanos =
        (u64::from(rate.uiDenominator) * 1_000_000_000).checked_div(u64::from(rate.uiNumerator))?;
    (result >= 0 && nanos > 0).then(|| Duration::from_nanos(nanos))
}

/// A kernel object that wakes up a waiting thread at a given time, precise
/// unlike the timers of GStreamer.
struct Timer(OwnedHandle);

impl Timer {
    /// `None` if Windows is too old for precise timers.
    fn new() -> Option<Self> {
        // SAFETY: no pointers; the handle is ours if valid
        unsafe {
            let handle = CreateWaitableTimerExW(
                std::ptr::null(),
                std::ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            );
            (!handle.is_null()).then(|| Self(OwnedHandle::from_raw_handle(handle)))
        }
    }

    /// Not from several threads at once: they would share the time.
    fn wait(&self, time: Duration) {
        // relative times are negative, in units of 100 ns
        let due = -(time.as_nanos().div_ceil(100) as i64);
        let handle = self.0.as_raw_handle();
        // SAFETY: valid handle and pointer, no callback
        unsafe {
            if SetWaitableTimer(handle, &due, 0, None, std::ptr::null(), 0) != 0 {
                WaitForSingleObject(handle, INFINITE);
            }
        }
    }
}

/// Wait until `left` returns no more time, and for the closest picture.
/// `before`: whether the closest one came before that time. Near the middle
/// between two pictures this keeps its value: alternating between them would
/// make movement uneven.
fn wait(timer: &Timer, before: &AtomicBool, left: impl Fn() -> Option<Duration>) {
    if let Some(period) = refresh_period() {
        let limit = match before.load(Relaxed) {
            true => period * 3 / 4,
            false => period / 4,
        };
        // Without a screen, `DwmFlush` may return at once: not more often
        // than pictures fit in
        let most = left().unwrap_or_default().div_duration_f32(period) as u32 + 2;
        for _ in 0..most {
            // SAFETY: no arguments
            if left().is_none_or(|t| t < limit) || unsafe { DwmFlush() } < 0 {
                break;
            }
        }
    }
    // Never end early, the source would capture the same frame again
    let rest = left();
    before.store(rest.is_some(), Relaxed);
    if let Some(t) = rest {
        timer.wait(t);
    }
}

mod imp {
    use super::*;

    pub struct ScreenClock {
        timer: Option<Timer>,
        before: AtomicBool,
    }

    impl Default for ScreenClock {
        fn default() -> Self {
            Self {
                timer: Timer::new(),
                before: AtomicBool::new(false),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ScreenClock {
        const NAME: &'static str = "UxCastScreenClock";
        type Type = super::ScreenClock;
        type ParentType = gst::SystemClock;
    }

    impl ObjectImpl for ScreenClock {}
    impl GstObjectImpl for ScreenClock {}
    impl SystemClockImpl for ScreenClock {}

    impl ClockImpl for ScreenClock {
        fn wait(
            &self,
            id: &gst::ClockId,
        ) -> (
            Result<gst::ClockSuccess, gst::ClockError>,
            gst::ClockTimeDiff,
        ) {
            let Some(timer) = &self.timer else {
                return self.parent_wait(id);
            };
            let due = id.time().nseconds();
            let now = || self.obj().time().nseconds();
            let late = now() as i64 - due as i64;
            wait(timer, &self.before, || {
                due.checked_sub(now())
                    .filter(|&t| t > 0)
                    .map(Duration::from_nanos)
            });
            (Ok(gst::ClockSuccess::Ok), late)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_end_in_time_but_not_early() {
        gst::init().unwrap();
        let clock = ScreenClock::default();
        let mut due = clock.time();
        let mut late: Vec<_> = (0..30)
            .map(|_| {
                due += gst::ClockTime::from_nseconds(33_333_333);
                let _ = clock.new_single_shot_id(due).wait();
                let now = clock.time();
                assert!(now >= due, "{} early", due - now);
                Duration::from(now - due)
            })
            .collect();
        late.sort();
        let period = refresh_period().unwrap_or_default();
        assert!(late[15] < period + Duration::from_millis(2), "{late:?}");
    }
}
