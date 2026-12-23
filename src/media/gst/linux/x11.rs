//! Frame rate in step with the screen on X11.
//!
//! `ximagesrc` captures at a fixed rate. At exactly that of the screen, or a
//! whole fraction of it, each frame shows the next picture; at any other rate
//! the two drift, and movement stutters now and then.
//!
//! Not for a frame at every refresh, where many frames would show an old
//! picture: that is for `uxcastx11src` (see `x11src.rs`), if the X server has
//! what it needs.

use anyhow::Result;
use gstreamer as gst;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{ConnectionExt, ModeFlag};

use crate::media::gst::pace;

/// Refresh rates of all screens in use, in Hz.
fn refresh_rates() -> Result<Vec<f64>> {
    let (x, screen) = x11rb::connect(None)?;
    let root = x.setup().roots[screen].root;
    let resources = x.randr_get_screen_resources_current(root)?.reply()?;
    let mut rates = Vec::new();
    for crtc in resources.crtcs {
        let mode = x.randr_get_crtc_info(crtc, 0)?.reply()?.mode;
        let Some(mode) = resources.modes.iter().find(|m| m.id == mode) else {
            continue; // not in use
        };
        let mut lines = f64::from(mode.vtotal);
        if mode.mode_flags.contains(ModeFlag::DOUBLE_SCAN) {
            lines *= 2.0;
        }
        if mode.mode_flags.contains(ModeFlag::INTERLACE) {
            lines /= 2.0;
        }
        let hz = f64::from(mode.dot_clock) / (f64::from(mode.htotal) * lines);
        if hz.is_normal() {
            rates.push(hz);
        }
    }
    Ok(rates)
}

/// Frame rate to capture with for `fps` wanted frames per second: in step with
/// the screen if that fits.
pub fn frame_rate(fps: u32) -> gst::Fraction {
    rate_for(&refresh_rates().unwrap_or_default(), fps)
}

/// Whether `fps` wanted frames per second are one at every refresh.
pub fn every_refresh(fps: u32) -> bool {
    every_for(&refresh_rates().unwrap_or_default(), fps)
}

fn every_for(rates: &[f64], fps: u32) -> bool {
    let Some(&hz) = rates.first() else {
        return false;
    };
    rates.iter().all(|r| (r - hz).abs() <= hz / 1e4)
        && pace::fits(hz, fps)
        && (hz / f64::from(fps)).round() < 2.0
}

fn rate_for(rates: &[f64], fps: u32) -> gst::Fraction {
    let wanted = gst::Fraction::new(fps as i32, 1);
    let Some(&hz) = rates.first() else {
        return wanted;
    };
    // All screens are captured as one picture
    if rates.iter().any(|r| (r - hz).abs() > hz / 1e4) || !pace::fits(hz, fps) {
        return wanted;
    }
    let refreshes = (hz / f64::from(fps)).round();
    if refreshes < 2.0 {
        return wanted;
    }
    gst::Fraction::new((hz / refreshes * 1e3).round() as i32, 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_in_step_with_the_screen() {
        let f = gst::Fraction::new;
        assert_eq!(rate_for(&[59.95], 30), f(29975, 1000));
        assert_eq!(rate_for(&[59.95, 59.95], 30), f(29975, 1000));
        assert_eq!(rate_for(&[119.88], 60), f(59940, 1000));
        assert_eq!(rate_for(&[59.95], 60), f(60, 1));
        assert_eq!(rate_for(&[120.0], 30), f(30, 1));
        assert_eq!(rate_for(&[144.0], 30), f(30, 1));
        assert_eq!(rate_for(&[59.95, 75.0], 30), f(30, 1));
        assert_eq!(rate_for(&[], 30), f(30, 1));
    }

    #[test]
    fn every_refresh_if_it_fits() {
        assert!(every_for(&[59.95], 60));
        assert!(every_for(&[59.95, 59.95], 60));
        assert!(!every_for(&[59.95], 30));
        assert!(!every_for(&[144.0], 60));
        assert!(!every_for(&[59.95, 75.0], 60));
        assert!(!every_for(&[], 60));
    }
}
