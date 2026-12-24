//! Cut a window out of the frames of the compositor.
//!
//! A window can change its size while it is captured. Some compositors then
//! send frames of another size; others always send large frames and tell with
//! each where the window is in it (`GstVideoCropMeta`). This cuts it out, so
//! that the elements after it get frames of the window's size.

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;

/// Name of the `videocrop` element.
pub const WINDOW: &str = "window";

/// Left, top, width and height.
type Area = (u32, u32, u32, u32);

/// Let `crop` follow the window.
pub fn install(crop: &gst::Element) -> Result<()> {
    let pad = crop.static_pad("sink").context("no sink pad")?;
    let crop = crop.downgrade();
    let mut size = None;
    let mut last: Option<Area> = None;
    let state = std::sync::Mutex::new(move |info: &mut gst::PadProbeInfo| -> Option<()> {
        if let Some(gst::EventView::Caps(event)) = info.event().map(|e| e.view()) {
            let s = event.caps().structure(0)?;
            let get = |name| u32::try_from(s.get::<i32>(name).ok()?).ok();
            let new = (get("width")?, get("height")?);
            if size.replace(new) != Some(new) {
                last = Some((0, 0, new.0, new.1));
                cut(&crop.upgrade()?, new, (0, 0, new.0, new.1));
            }
            return None;
        }
        let buffer = info.buffer_mut()?;
        // None while there is no window to see: the last one stays
        let area = buffer.meta::<gst_video::VideoCropMeta>()?.rect();
        // `videocrop` would add it to its own
        let meta = buffer.make_mut().meta_mut::<gst_video::VideoCropMeta>()?;
        let _ = meta.remove();
        let area = within(area, size?)?;
        if last.replace(area) != Some(area) {
            cut(&crop.upgrade()?, size?, area);
        }
        None
    });
    let types = gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::BUFFER;
    pad.add_probe(types, move |_, info| {
        let mut follow = state.lock().unwrap_or_else(|e| e.into_inner());
        follow(info);
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

/// The part of `area` in a frame of `size`, if there is any.
fn within((x, y, w, h): Area, size: (u32, u32)) -> Option<Area> {
    let w = w.min(size.0.checked_sub(x)?);
    let h = h.min(size.1.checked_sub(y)?);
    (w > 0 && h > 0).then_some((x, y, w, h))
}

fn cut(crop: &gst::Element, size: (u32, u32), (x, y, w, h): Area) {
    let sides = [
        ("left", x),
        ("top", y),
        ("right", size.0 - x - w),
        ("bottom", size.1 - y - h),
    ];
    for (side, n) in sides {
        crop.set_property(side, n as i32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::gst::missing;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn area_within_a_frame() {
        assert_eq!(within((10, 20, 30, 40), (100, 100)), Some((10, 20, 30, 40)));
        assert_eq!(within((90, 20, 30, 40), (100, 50)), Some((90, 20, 10, 30)));
        assert_eq!(within((0, 0, 0, 0), (100, 100)), None);
        assert_eq!(within((200, 0, 10, 10), (100, 100)), None);
    }

    /// Each frame tells another place and size, one none at all: what comes
    /// out has the size told with that same frame.
    #[test]
    fn frames_follow_the_window() {
        if missing("videocrop") {
            return;
        }
        crate::media::init().unwrap();
        const AREAS: [Option<Area>; 6] = [
            Some((0, 0, 200, 100)),
            Some((40, 30, 501, 301)),
            None,
            Some((0, 0, 640, 360)),
            Some((600, 300, 500, 500)),
            Some((7, 9, 33, 35)),
        ];
        let sizes = [
            (200, 100),
            (501, 301),
            (501, 301),
            (640, 360),
            (40, 60),
            (33, 35),
        ];
        let description = "videotestsrc num-buffers=6 is-live=true \
             ! video/x-raw,format=BGRx,width=640,height=360 ! identity name=mark";
        let source = gst::parse::bin_from_description(description, true).unwrap();
        let mark = source.by_name("mark").unwrap();
        let n = AtomicUsize::new(0);
        let pad = mark.static_pad("src").unwrap();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let area = AREAS[n.fetch_add(1, Ordering::Relaxed)];
            if let (Some(area), Some(buffer)) = (area, info.buffer_mut()) {
                gst_video::VideoCropMeta::add(buffer.make_mut(), area);
            }
            gst::PadProbeReturn::Ok
        });
        let pipeline = gst::Pipeline::new();
        let make = |name| gst::ElementFactory::make(name).build().unwrap();
        let (crop, sink) = (make("videocrop"), make("appsink"));
        pipeline.add(&source).unwrap();
        pipeline.add_many([&crop, &sink]).unwrap();
        source.link(&crop).unwrap();
        crop.link(&sink).unwrap();
        install(&crop).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let sink = sink.downcast::<gstreamer_app::AppSink>().unwrap();
        for wanted in sizes {
            let timeout = gst::ClockTime::from_seconds(5);
            let sample = sink.try_pull_sample(timeout).expect("frame within 5 s");
            let caps = sample.caps().unwrap().structure(0).unwrap();
            let get = |name| caps.get::<i32>(name).unwrap();
            assert_eq!((get("width"), get("height")), wanted);
        }
        pipeline.set_state(gst::State::Null).unwrap();
    }
}
