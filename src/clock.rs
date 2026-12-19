//! The sender clock: the same monotonic clock GStreamer's system clock uses,
//! so media timestamps and protocol times agree.

use std::time::Duration;

pub use crate::os::monotonic_time as now;

/// Seconds from 1900 (NTP epoch) to 1970.
const NTP_EPOCH_OFFSET: u64 = 2_208_988_800;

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
