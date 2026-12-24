//! Capture and encoding with GStreamer.
//!
//! Each stream runs its own pipeline ending in an `appsink`. Both use the
//! GStreamer system clock (the same as [`crate::clock`]), so frame times of
//! audio and video are directly comparable.
//!
//! GStreamer's buffers are reused while streaming (see [`recycle`]).
//!
//! What depends on the operating system is in `platform`.

mod audio;
mod fill;
mod pace;
#[cfg(target_os = "linux")]
#[path = "linux/mod.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows/mod.rs"]
mod platform;
mod recycle;
mod video;

pub use audio::Audio;
#[cfg(target_os = "linux")]
pub use platform::list_sources;
pub use video::{Attempt, Capture, Encoder, Video, open};

use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

/// Initialise GStreamer; may be called more than once.
pub fn init() -> Result<()> {
    gst::init().context("cannot initialise GStreamer")?;
    recycle::install();
    pace::register().context("cannot set up GStreamer")?;
    platform::register().context("cannot set up GStreamer")?;
    Ok(())
}

fn clock_to_duration(t: gst::ClockTime) -> Duration {
    Duration::from_nanos(t.nseconds())
}

fn element_exists(name: &str) -> bool {
    gst::ElementFactory::find(name).is_some()
}

/// For tests that need an optional GStreamer element, e.g. one that some
/// distributions do not ship: whether to skip the test.
#[cfg(test)]
pub fn missing(element: &str) -> bool {
    init().unwrap();
    let missing = !element_exists(element);
    if missing {
        eprintln!("{element} not available, skipped");
    }
    missing
}

/// Name of the element that repeats raw frames (see [`pace`]).
const REPEAT: &str = "repeat";

/// Answer allocation queries at `pad` with `offer`, which returns `None` if it
/// has nothing to offer.
fn answer_allocation(
    pad: &gst::Pad,
    offer: impl Fn(&mut gst::query::Allocation) -> Option<()> + Send + Sync + 'static,
) {
    pad.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, move |_, info| {
        let offered = match info.query_mut().map(|q| q.view_mut()) {
            Some(gst::QueryViewMut::Allocation(q)) => offer(q),
            _ => None,
        };
        match offered {
            Some(()) => gst::PadProbeReturn::Handled,
            None => gst::PadProbeReturn::Ok,
        }
    });
}

/// Let the element before `pad` reuse its output frames. Without a buffer pool,
/// GStreamer 1.28 with a VA encoder allocated each frame (3 MB for 1080p) anew.
fn offer_buffer_pool(pad: &gst::Pad) {
    answer_allocation(pad, |q| {
        let video = gst_video::VideoInfo::from_caps(q.get().0?).ok()?;
        let pool = gst_video::VideoBufferPool::new();
        q.add_allocation_pool(Some(&pool), video.size() as u32, 4, 0);
        Some(())
    });
}

/// An encoded frame or a piece of sound.
pub struct Unit {
    sample: gst::Sample,
    /// Capture time (see [`crate::clock::now`]).
    pub time: Duration,
    pub keyframe: bool,
}

impl Unit {
    pub fn data(&self) -> Result<impl Deref<Target = [u8]> + '_> {
        let buffer = self.sample.buffer().context("sample without buffer")?;
        Ok(buffer.map_readable()?)
    }
}

/// A running pipeline with an `appsink` named `sink`; stopped on drop.
struct Pipeline {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    /// Buffers that reached `sink` and were not pulled yet. Its property
    /// `current-level-buffers` is missing in GStreamer 1.24.
    waiting: Arc<AtomicU64>,
}

impl Pipeline {
    fn start(description: &str) -> Result<Self> {
        Self::start_filling(description, None)
    }

    /// `fill`: output size whose shape the element [`fill::CROP`] gives to
    /// the frames.
    fn start_filling(description: &str, fill: Option<(u32, u32)>) -> Result<Self> {
        init()?;
        let pipeline = gst::parse::launch(description)
            .with_context(|| format!("invalid pipeline: {description}"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("not a pipeline: {description}"))?;
        pipeline.use_clock(Some(&gst::SystemClock::obtain()));
        let sink = pipeline
            .by_name("sink")
            .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
            .ok_or_else(|| anyhow!("pipeline has no appsink named 'sink'"))?;
        if let Some(output) = fill {
            let crop = pipeline.by_name(fill::CROP).context("no crop element")?;
            fill::install(&crop, output)?;
        }
        if let Some(repeat) = pipeline.by_name(REPEAT) {
            offer_buffer_pool(&repeat.static_pad("sink").context("no sink pad")?);
        }
        platform::prepare(&pipeline)?;
        let waiting = Arc::new(AtomicU64::new(0));
        let arrived = waiting.clone();
        let pad = sink.static_pad("sink").context("no sink pad")?;
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            arrived.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
        let p = Self {
            pipeline,
            sink,
            waiting,
        };
        if p.pipeline.set_state(gst::State::Playing).is_err() {
            p.check_bus()?;
            bail!("cannot start pipeline: {description}");
        }
        Ok(p)
    }

    /// Next sample, or `None` after `timeout`. Fails on pipeline errors and EOS.
    fn pull(&self, timeout: Duration) -> Result<Option<gst::Sample>> {
        let t = gst::ClockTime::from_nseconds(timeout.as_nanos().try_into().unwrap_or(u64::MAX));
        if let Some(s) = self.sink.try_pull_sample(t) {
            self.waiting.fetch_sub(1, Ordering::Relaxed);
            return Ok(Some(s));
        }
        self.check_bus()?;
        if self.sink.is_eos() {
            bail!("stream ended");
        }
        Ok(None)
    }

    /// Like [`Self::pull`], with what the streams need to know.
    fn next(&self, timeout: Duration) -> Result<Option<Unit>> {
        let Some(sample) = self.pull(timeout)? else {
            return Ok(None);
        };
        let buffer = sample.buffer().context("sample without buffer")?;
        Ok(Some(Unit {
            time: self.clock_time(&sample).context("no timestamp")?,
            keyframe: !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT),
            sample,
        }))
    }

    fn check_bus(&self) -> Result<()> {
        let Some(bus) = self.pipeline.bus() else {
            return Ok(());
        };
        while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
            if let gst::MessageView::Error(e) = msg.view() {
                let src = e.src().map(|s| s.name().to_string()).unwrap_or_default();
                let debug = e.debug().map(|d| format!(" ({d})")).unwrap_or_default();
                bail!("{src}: {}{debug}", e.error());
            }
        }
        Ok(())
    }

    /// Clock time of a sample's buffer (running time + base time). The
    /// running time comes from the segment: encoders shift timestamps (e.g.
    /// by 1000 hours) and move the segment start along.
    fn clock_time(&self, sample: &gst::Sample) -> Option<Duration> {
        let pts = sample.buffer()?.pts()?;
        let segment = sample.segment()?.downcast_ref::<gst::ClockTime>()?;
        let running = segment.to_running_time(pts)?;
        Some(clock_to_duration(running + self.pipeline.base_time()?))
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frame times are only comparable with protocol times if both use the
    /// same clock.
    #[test]
    fn gstreamer_uses_the_sender_clock() {
        init().unwrap();
        let gst_now = clock_to_duration(gst::SystemClock::obtain().time());
        let diff = gst_now.as_secs_f64() - crate::clock::now().as_secs_f64();
        assert!(diff.abs() < 0.01, "GStreamer clock differs by {diff} s");
    }
}
