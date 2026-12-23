//! Frame rate in step with the screen on X11.
//!
//! `ximagesrc` captures at a fixed rate. At exactly that of the screen, or a
//! whole fraction of it, each frame shows the next picture; at any other rate
//! the two drift, and movement stutters now and then.
//!
//! This is for rates that do not fit the screen, and X servers without what
//! `uxcastx11src` (see `x11src.rs`) needs. That one follows the refreshes
//! themselves.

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

/// Refreshes per frame for `fps` wanted frames per second, if a whole number
/// of them fits on all screens, and the time from one refresh to the next (ns).
pub fn in_step(fps: u32) -> Option<(u64, u64)> {
    in_step_with(&refresh_rates().unwrap_or_default(), fps)
}

fn in_step_with(rates: &[f64], fps: u32) -> Option<(u64, u64)> {
    let &hz = rates.first()?;
    let same = rates.iter().all(|r| (r - hz).abs() <= hz / 1e4);
    let every = (hz / f64::from(fps)).round().max(1.0) as u64;
    (same && pace::fits(hz, fps)).then_some((every, (1e9 / hz).round() as u64))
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
    fn each_nth_refresh_if_it_fits() {
        let every = |rates: &[f64], fps| in_step_with(rates, fps).map(|(every, _)| every);
        assert_eq!(in_step_with(&[50.0], 50), Some((1, 20_000_000)));
        assert_eq!(every(&[59.95], 60), Some(1));
        assert_eq!(every(&[59.95, 59.95], 30), Some(2));
        assert_eq!(every(&[144.0], 48), Some(3));
        assert_eq!(every(&[144.0], 60), None);
        assert_eq!(every(&[59.95, 75.0], 30), None);
        assert_eq!(every(&[], 30), None);
    }
}
