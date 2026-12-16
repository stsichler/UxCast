//! Capture and encoding with GStreamer: H.264 video, PCM audio for ALAC.
//!
//! Each stream runs its own pipeline ending in an `appsink`. Both use the
//! GStreamer system clock (CLOCK_MONOTONIC), so frame times of audio and video
//! are directly comparable.

pub mod alac;
mod audio;
mod video;

pub use audio::{AudioConfig, AudioSource, AudioStream};
pub use video::{Encoder, VideoConfig, VideoSource, VideoStream, annex_b};

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

/// Initialise GStreamer; may be called more than once.
pub fn init() -> Result<()> {
    gst::init().context("cannot initialise GStreamer")
}

/// Current time of the clock all frame times refer to.
#[allow(dead_code)] // used by the transport (phase 5/6)
pub fn now() -> Duration {
    clock_to_duration(gst::SystemClock::obtain().time())
}

fn clock_to_duration(t: gst::ClockTime) -> Duration {
    Duration::from_nanos(t.nseconds())
}

fn element_exists(name: &str) -> bool {
    gst::ElementFactory::find(name).is_some()
}

/// A running pipeline with an `appsink` named `sink`; stopped on drop.
struct Pipeline {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
}

impl Pipeline {
    fn start(description: &str) -> Result<Self> {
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

    /// Clock time of a buffer timestamp (running time + base time).
    fn clock_time(&self, pts: Option<gst::ClockTime>) -> Option<Duration> {
        Some(clock_to_duration(pts? + self.pipeline.base_time()?))
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
