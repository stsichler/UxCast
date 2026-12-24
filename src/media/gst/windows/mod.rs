//! Screen and sound capture on Windows (Direct3D 11, WASAPI), and the way
//! through graphics memory for hardware encoders.

mod clock;
mod speaker;

pub use speaker::OutputDelay;

use anyhow::{Result, bail};
use gstreamer as gst;
use gstreamer::prelude::*;

use crate::media::monitors::{Handle, Target};
use crate::media::sources::Part;

use super::element_exists;
use super::video::{Encoder, Route, VideoConfig, VideoSource, crop_and_borders};

/// Pipeline source for what the default output plays. Timestamps from the
/// clock on arrival, as on Linux: with the default (`slave-method=skew`),
/// `pulsesrc` stamps too late for good once the capture was held up, and
/// `wasapi2src` shares that code.
pub const SYSTEM_AUDIO: &str =
    "wasapi2src loopback=true low-latency=true slave-method=re-timestamp";

/// Caps feature of frames in graphics memory.
const D3D11_MEMORY: &str = "(memory:D3D11Memory)";

/// Name of the element that captures the screen.
const CAPTURE: &str = "capture";

/// The screen to capture: a monitor, by default the primary one.
pub struct Screen(Option<Handle>);

impl Screen {
    pub fn open(_source: VideoSource, part: &Part) -> Result<Self> {
        match Target::find(part)? {
            Target::Monitor(monitor) => Ok(Self(monitor)),
            // `d3d11screencapturesrc` delivers no pictures of them (1.28)
            Target::Window(_) => bail!("this version, with GStreamer, cannot capture windows"),
        }
    }

    /// Pipeline source with frames in system memory.
    pub fn source(&self, fps: u32) -> String {
        self.capture(fps, "")
    }

    /// `memory`: caps feature of the frames.
    fn capture(&self, fps: u32, memory: &str) -> String {
        let monitor = self
            .0
            .map_or(String::new(), |m| format!("monitor-handle={m} "));
        format!(
            "d3d11screencapturesrc name={CAPTURE} {monitor}show-cursor=true \
             ! video/x-raw{memory},framerate={fps}/1,pixel-aspect-ratio=1/1"
        )
    }

    /// Whether frames arrive only when the screen changes.
    pub fn only_changes(&self) -> bool {
        false
    }

    /// Whether the desktop has ended the capture.
    pub fn closed(&self, _wait: std::time::Duration) -> bool {
        false
    }
}

/// Make the own elements of this platform known to GStreamer: none.
pub fn register() -> Result<(), gst::glib::BoolError> {
    Ok(())
}

/// Ways for raw frames through graphics memory, best first, each with what it
/// means if it does not work. `screen` is the screen to capture.
pub fn gpu_routes(
    cfg: &VideoConfig,
    _src: &str,
    screen: Option<&Screen>,
    encoder: Encoder,
) -> Vec<(Route, &'static str)> {
    let Some(screen) = screen else {
        return Vec::new();
    };
    if !encoder.is_hardware() || !element_exists("d3d11convert") {
        return Vec::new();
    }
    // Frames stay in graphics memory; `videocrop` only marks the part to keep
    let (w, h) = (cfg.width, cfg.height);
    let (crop, borders) = crop_and_borders(cfg.zoom);
    let route = Route {
        source: screen.capture(cfg.fps, D3D11_MEMORY),
        convert: format!(
            "{crop}d3d11convert add-borders={borders} \
             ! video/x-raw{D3D11_MEMORY},format=NV12,width={w},height={h},pixel-aspect-ratio=1/1"
        ),
        memory: D3D11_MEMORY,
    };
    vec![(route, "copying the screen via the CPU")]
}

/// Capture in time with the screen, if the pipeline captures it.
pub fn prepare(pipeline: &gst::Pipeline) -> Result<()> {
    if pipeline.by_name(CAPTURE).is_some() {
        pipeline.use_clock(Some(&clock::ScreenClock::default()));
    }
    Ok(())
}
