//! Pipeline clock that ticks with the screen.
//!
//! `d3d11screencapturesrc` waits on the pipeline clock before it captures a
//! frame. GStreamer's system clock wakes up at ticks of the Windows timer
//! (15.6 ms) that have nothing to do with the screen, so movement stuttered.
//! This clock shows the same time, but waits like
//! [`crate::media::screen_clock`].

use std::sync::Mutex;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer::subclass::prelude::*;

use crate::media::screen_clock;

glib::wrapper! {
    pub struct ScreenClock(ObjectSubclass<imp::ScreenClock>)
        @extends gst::SystemClock, gst::Clock, gst::Object;
}

impl Default for ScreenClock {
    fn default() -> Self {
        glib::Object::new()
    }
}

mod imp {
    use super::*;

    pub struct ScreenClock {
        clock: Option<Mutex<screen_clock::ScreenClock>>,
    }

    impl Default for ScreenClock {
        fn default() -> Self {
            Self {
                clock: screen_clock::ScreenClock::new().map(Mutex::new),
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
            let Some(clock) = &self.clock else {
                return self.parent_wait(id);
            };
            let due = id.time().nseconds();
            let now = || self.obj().time().nseconds();
            let late = now() as i64 - due as i64;
            let mut clock = clock.lock().unwrap_or_else(|e| e.into_inner());
            clock.wait(|| {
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
        let period = screen_clock::refresh_period().unwrap_or_default();
        assert!(late[15] < period + Duration::from_millis(2), "{late:?}");
    }
}
