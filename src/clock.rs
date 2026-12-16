//! The sender clock: CLOCK_MONOTONIC, the same clock GStreamer's system
//! clock uses, so media timestamps and protocol times agree.

use std::time::Duration;

/// Seconds from 1900 (NTP epoch) to 1970.
const NTP_EPOCH_OFFSET: u64 = 2_208_988_800;

pub fn now() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid pointer to a timespec; CLOCK_MONOTONIC always exists on Linux
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    assert_eq!(rc, 0, "clock_gettime(CLOCK_MONOTONIC) failed");
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// NTP timestamp (Q32.32) of a sender clock time. Like Apple senders, the
/// epoch is arbitrary (here: boot), shifted by 1900..1970.
pub fn ntp(t: Duration) -> u64 {
    q32(t) + (NTP_EPOCH_OFFSET << 32)
}

/// Time as Q32.32 seconds, without the NTP epoch shift (mirroring video
/// timestamps are sent like this).
pub fn q32(t: Duration) -> u64 {
    let frac = (u64::from(t.subsec_nanos()) << 32) / 1_000_000_000;
    (t.as_secs() << 32) | frac
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ntp_format() {
        assert_eq!(ntp(Duration::ZERO), NTP_EPOCH_OFFSET << 32);
        assert_eq!(
            ntp(Duration::from_millis(1500)),
            ((NTP_EPOCH_OFFSET + 1) << 32) | 0x8000_0000
        );
    }

    #[test]
    fn monotonic() {
        let a = now();
        assert!(now() >= a);
    }
}
