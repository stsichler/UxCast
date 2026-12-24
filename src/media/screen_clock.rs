//! Waiting in time with the screen (Windows).
//!
//! The timers of Windows wake up at ticks (15.6 ms) that have nothing to do
//! with the screen, so movement stuttered. This waits for the desktop
//! compositor to finish a picture, and a precise kernel timer bridges the
//! rest.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::Duration;

use windows_sys::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmFlush, DwmGetCompositionTimingInfo};
use windows_sys::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer,
    TIMER_ALL_ACCESS, WaitForSingleObject,
};

/// Time from one picture of the screen to the next, if known.
pub fn refresh_period() -> Option<Duration> {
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

/// Time from frame to frame that shows a whole number of the screen's pictures
/// each, if `fps` allows that, give or take 2 %: 29.975 per second at 59.95 Hz.
/// At any other rate the two drift, and movement stutters now and then.
#[cfg(any(test, not(gst)))]
pub fn in_step(refresh: Duration, fps: u32) -> Option<Duration> {
    let wanted = Duration::from_secs(1) / fps.max(1);
    let refreshes = wanted.div_duration_f64(refresh).round().max(1.0) as u32;
    let step = refresh * refreshes;
    (step.abs_diff(wanted) * 50 <= wanted).then_some(step)
}

/// How long after its time to give up on a timer.
const OVERDUE: Duration = Duration::from_secs(1);

/// A kernel object that wakes up a waiting thread at a given time, precise
/// unlike other timers.
pub struct Timer(OwnedHandle);

impl Timer {
    /// `None` if Windows is too old for precise timers.
    pub fn new() -> Option<Self> {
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
    pub fn wait(&self, time: Duration) {
        // relative times are negative, in units of 100 ns
        let due = -(time.as_nanos().div_ceil(100) as i64);
        let handle = self.0.as_raw_handle();
        // SAFETY: valid handle and pointer, no callback
        unsafe {
            if SetWaitableTimer(handle, &due, 0, None, std::ptr::null(), 0) != 0 {
                let limit = (time + OVERDUE).as_millis().min(u128::from(INFINITE - 1));
                WaitForSingleObject(handle, limit as u32);
            }
        }
    }
}

/// Waits for times on the screen's pictures; one per thread.
pub struct ScreenClock {
    timer: Timer,
    /// Whether the closest picture came before the time, last time.
    before: bool,
    /// When the screen last showed a picture that [`Self::wait_in_step`]
    /// waited for.
    #[cfg(not(gst))]
    picture: Option<Duration>,
}

/// Whether the screen's next picture is closer to `due` than the current one.
/// The time left does not tell: once a frame has taken more than half a
/// refresh, little is left, but the picture for the next one is yet to come.
#[cfg(any(test, not(gst)))]
fn next_is_closest(
    picture: Option<Duration>,
    now: Duration,
    due: Duration,
    refresh: Duration,
) -> bool {
    let next = picture.map_or(now + refresh, |p| {
        let shown = now.saturating_sub(p).div_duration_f64(refresh) as u32;
        p + refresh * shown.saturating_add(1)
    });
    next < due + refresh / 2
}

impl ScreenClock {
    /// `None` if Windows is too old for precise timers.
    pub fn new() -> Option<Self> {
        Some(Self {
            timer: Timer::new()?,
            before: false,
            #[cfg(not(gst))]
            picture: None,
        })
    }

    /// Wait until `left` returns no more time, and for the closest picture.
    /// Near the middle between two pictures this stays on the side it chose
    /// last time: alternating between them would make movement uneven.
    pub fn wait(&mut self, left: impl Fn() -> Option<Duration>) {
        if let Some(period) = refresh_period() {
            let limit = match self.before {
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
        // Never end early: the same picture would be taken again
        let rest = left();
        self.before = rest.is_some();
        if let Some(t) = rest {
            self.timer.wait(t);
        }
    }

    /// Wait until `due` (see [`crate::clock::now`]).
    #[cfg(not(gst))]
    pub fn wait_until(&mut self, due: Duration) {
        self.wait(|| {
            due.checked_sub(crate::clock::now())
                .filter(|t| !t.is_zero())
        });
    }

    /// Wait for the screen's picture closest to `due`. Returns `due`, moved a
    /// little towards that picture: in the long run it follows the screen, but
    /// not each late wake-up. For times that are [`in_step`].
    #[cfg(not(gst))]
    pub fn wait_in_step(&mut self, due: Duration, refresh: Duration) -> Duration {
        let left = || due.saturating_sub(crate::clock::now());
        // Not more often than pictures fit in, see `wait`
        let most = left().div_duration_f32(refresh) as u32 + 2;
        for _ in 0..most {
            let now = crate::clock::now();
            // SAFETY: no arguments
            if !next_is_closest(self.picture, now, due, refresh) || unsafe { DwmFlush() } < 0 {
                break;
            }
            self.picture = Some(crate::clock::now());
        }
        if left() >= refresh / 2 {
            // no pictures to wait for
            self.timer.wait(left());
            return due;
        }
        let now = crate::clock::now();
        match now.checked_sub(due) {
            Some(late) => due + late / 8,
            None => due - (due - now) / 8,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closest_picture() {
        let ms = Duration::from_millis;
        // Pictures at 100, 110, 120 ...
        let next = |now, due| next_is_closest(Some(ms(100)), ms(now), ms(due), ms(10));
        assert!(next(101, 110));
        assert!(next(108, 110), "the last frame took long");
        assert!(next(101, 130), "several to go");
        assert!(!next(111, 111), "it was there just now");
        assert!(!next(114, 110), "late");
        assert!(next(127, 128), "pictures that nobody waited for");
        assert!(next_is_closest(None, ms(101), ms(130), ms(10)));
        assert!(!next_is_closest(None, ms(101), ms(103), ms(10)));
    }

    #[test]
    fn frames_in_step_with_the_screen() {
        let step = |hz: f64, fps| {
            let refresh = Duration::from_secs_f64(1.0 / hz);
            in_step(refresh, fps).map(|t| (t.div_duration_f64(refresh)).round() as u32)
        };
        assert_eq!(step(59.95, 30), Some(2));
        assert_eq!(step(59.95, 60), Some(1));
        assert_eq!(step(143.9, 24), Some(6));
        assert_eq!(step(144.0, 30), None);
        assert_eq!(step(59.95, 25), None);
        assert_eq!(step(30.0, 60), None);
    }
}
