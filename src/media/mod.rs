//! Capture and encoding with GStreamer: H.264 video, PCM audio for ALAC.
//!
//! Each stream runs its own pipeline ending in an `appsink`. Both use the
//! GStreamer system clock (CLOCK_MONOTONIC, the same as [`crate::clock`]),
//! so frame times of audio and video are directly comparable.
//!
//! While streaming, our code works on preallocated buffers only; tests check
//! that there are no heap operations per frame. GStreamer's buffers are
//! reused, too (see [`recycle`]).

pub mod alac;
mod audio;
mod fill;
mod h264;
mod portal;
mod recycle;
mod shared_pool;
mod va_buffers;
pub mod video;

pub use audio::{AudioConfig, AudioFrame, AudioSource, AudioStream};
pub use portal::is_wayland_session;
pub use video::{
    Codec, CodecChoice, Encoder, FRAME_BUFFER, VideoConfig, VideoFrame, VideoSource, VideoStream,
    parameter_sets, write_annex_b,
};

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::glib::translate::from_glib_none;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

/// Initialise GStreamer; may be called more than once.
pub fn init() -> Result<()> {
    gst::init().context("cannot initialise GStreamer")?;
    recycle::install();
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
fn missing(element: &str) -> bool {
    init().unwrap();
    let missing = !element_exists(element);
    if missing {
        eprintln!("{element} not available, skipped");
    }
    missing
}

/// Name of the `imagefreeze` element that repeats raw frames.
const REPEAT: &str = "repeat";

/// Name of the element that brings raw frames from shared to graphics memory.
const UPLOAD: &str = "upload";

/// Name of the element that takes the compositor's frames in graphics memory.
const IMPORT: &str = "import";

/// `pipewiresrc` wraps the compositor's few buffers in new memory objects for
/// every frame. `vapostproc` keeps the GPU mapping with the memory object, so
/// it mapped and unmapped the whole screen each time, which locks the buffers
/// the compositor works with. Hand on the lasting objects instead.
fn use_lasting_memory(buffer: &mut gst::BufferRef) {
    for i in 0..buffer.n_memory() {
        let memory = buffer.peek_memory(i);
        let same = |p: &&gst::MemoryRef| p.offset() == memory.offset() && p.size() >= memory.size();
        if let Some(parent) = memory.parent().filter(same) {
            // SAFETY: a valid memory object; this takes a new reference
            let parent: gst::Memory = unsafe { from_glib_none(parent.as_ptr()) };
            buffer.replace_memory(i, parent);
        }
    }
}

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

/// Let the elements before `pad` write into shared memory.
fn offer_shared_pool(pad: &gst::Pad) {
    answer_allocation(pad, |q| {
        let layout = q.get().0.and_then(shared_pool::Layout::new)?;
        let pool = shared_pool::SharedPool::default();
        q.add_allocation_pool(Some(&pool), layout.size as u32, 4, 0);
        q.add_allocation_meta::<gst_video::VideoMeta>(None);
        Some(())
    });
}

/// Let the element before `pad` reuse its output frames. `imagefreeze` offers
/// no buffer pool; with GStreamer 1.28 and a VA encoder each frame (3 MB for
/// 1080p) was allocated anew.
fn offer_buffer_pool(pad: &gst::Pad) {
    answer_allocation(pad, |q| {
        let video = gst_video::VideoInfo::from_caps(q.get().0?).ok()?;
        let pool = gst_video::VideoBufferPool::new();
        q.add_allocation_pool(Some(&pool), video.size() as u32, 4, 0);
        Some(())
    });
}

/// A running pipeline with an `appsink` named `sink`; stopped on drop.
struct Pipeline {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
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
        if let Some(import) = pipeline.by_name(IMPORT) {
            let pad = import.static_pad("sink").context("no sink pad")?;
            pad.add_probe(gst::PadProbeType::BUFFER, |_, info| {
                if let Some(buffer) = info.buffer_mut() {
                    use_lasting_memory(buffer.make_mut());
                }
                gst::PadProbeReturn::Ok
            });
        }
        if let Some(upload) = pipeline.by_name(UPLOAD) {
            offer_shared_pool(&upload.static_pad("sink").context("no sink pad")?);
        }
        let p = Self { pipeline, sink };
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
            return Ok(Some(s));
        }
        self.check_bus()?;
        if self.sink.is_eos() {
            bail!("stream ended");
        }
        Ok(None)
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

    /// Frame times are only comparable with protocol times if GStreamer's
    /// system clock is CLOCK_MONOTONIC.
    #[test]
    fn system_clock_is_monotonic_clock() {
        init().unwrap();
        let gst_now = clock_to_duration(gst::SystemClock::obtain().time());
        let diff = gst_now.as_secs_f64() - crate::clock::now().as_secs_f64();
        assert!(diff.abs() < 0.01, "GStreamer clock differs by {diff} s");
    }

    #[test]
    fn lasting_memory_replaces_shares_of_it() {
        init().unwrap();
        let screen = gst::Memory::with_size(1000);
        for (share, replaced) in [(screen.share(..), true), (screen.share(100..), false)] {
            let mut buffer = gst::Buffer::new();
            let b = buffer.make_mut();
            b.append_memory(share);
            assert_ne!(b.peek_memory(0).as_ptr(), screen.as_ptr());
            use_lasting_memory(b);
            assert_eq!(b.peek_memory(0).as_ptr() == screen.as_ptr(), replaced);
        }
    }
}
