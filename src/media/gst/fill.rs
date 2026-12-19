//! Fill the whole output: cut off what does not fit instead of adding bars.
//!
//! `videocrop` only marks the visible part of a frame, so frames can stay in
//! graphics memory. (`aspectratiocrop` cannot handle that memory.) The screen
//! size is known only when the stream starts, and may change.

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;

/// Name of the `videocrop` element.
pub const CROP: &str = "crop";

/// Let `crop` cut frames of any size to the shape of `output` (width, height).
pub fn install(crop: &gst::Element, output: (u32, u32)) -> Result<()> {
    let pad = crop.static_pad("sink").context("no sink pad")?;
    let crop = crop.downgrade();
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let Some(gst::EventView::Caps(event)) = info.event().map(|e| e.view()) {
            if let (Some(crop), Some((x, y))) = (crop.upgrade(), surplus_of(event.caps(), output)) {
                crop.set_property("left", x / 2);
                crop.set_property("right", x - x / 2);
                crop.set_property("top", y / 2);
                crop.set_property("bottom", y - y / 2);
            }
        }
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

fn surplus_of(caps: &gst::CapsRef, output: (u32, u32)) -> Option<(i32, i32)> {
    let s = caps.structure(0)?;
    let size = (s.get("width").ok()?, s.get("height").ok()?);
    let pixel = s.get::<gst::Fraction>("pixel-aspect-ratio");
    let pixel = pixel.map_or((1, 1), |p| (p.numer(), p.denom()));
    surplus(size, pixel, output)
}

/// Columns and rows to cut off from a frame of `size` with this pixel aspect
/// ratio so that it gets the shape of `output`; one of them is 0.
fn surplus(size: (i32, i32), pixel: (i32, i32), output: (u32, u32)) -> Option<(i32, i32)> {
    let positive = |n: i32| u128::try_from(n).ok().filter(|&n| n > 0);
    let (w, h) = (positive(size.0)?, positive(size.1)?);
    // shape of the output in pixels of the frame
    let x = u128::from(output.0) * positive(pixel.1)?;
    let y = u128::from(output.1) * positive(pixel.0)?;
    let rounded = |a: u128, b: u128| (a + b / 2).checked_div(b);
    let cut = |all: u128, keep: u128| i32::try_from(all - keep.clamp(1, all)).ok();
    Some((cut(w, rounded(h * x, y)?)?, cut(h, rounded(w * y, x)?)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surplus_gives_the_shape_of_the_output() {
        let hd = (1920, 1080);
        let square = |w, h| surplus((w, h), (1, 1), hd).unwrap();
        assert_eq!(square(1920, 1080), (0, 0));
        assert_eq!(square(2880, 1800), (0, 180)); // 16:10
        assert_eq!(square(1024, 768), (0, 192)); // 4:3
        assert_eq!(square(3440, 1440), (880, 0)); // 21:9
        assert_eq!(square(1080, 1920), (0, 1312)); // upright
        assert_eq!(square(1366, 768), (1, 0)); // not exactly 16:9
        assert_eq!(surplus((1440, 1080), (4, 3), hd), Some((0, 0)));
        assert_eq!(surplus((2880, 1800), (1, 1), (800, 800)), Some((1080, 0)));
    }

    #[test]
    fn surplus_of_odd_input() {
        assert_eq!(surplus((0, 0), (1, 1), (1920, 1080)), None);
        assert_eq!(surplus((100, 100), (0, 1), (1920, 1080)), None);
        assert_eq!(surplus((100, 100), (1, 1), (0, 1080)), None);
        assert_eq!(surplus((1, 1), (1, 1), (1920, 1080)), Some((0, 0)));
    }
}
