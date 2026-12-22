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
}

impl ScreenClock {
    /// `None` if Windows is too old for precise timers.
    pub fn new() -> Option<Self> {
        Some(Self {
            timer: Timer::new()?,
            before: false,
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
    #[cfg(not(feature = "gstreamer"))]
    pub fn wait_until(&mut self, due: Duration) {
        self.wait(|| {
            due.checked_sub(crate::clock::now())
                .filter(|t| !t.is_zero())
        });
    }
}
