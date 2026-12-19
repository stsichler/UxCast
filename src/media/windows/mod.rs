//! Screen and sound capture on Windows (Direct3D 11, WASAPI).

use anyhow::Result;
use gstreamer as gst;

use super::video::{Encoder, Route, VideoConfig, VideoSource};

/// Pipeline source for what the default output plays.
pub const SYSTEM_AUDIO: &str = "wasapi2src loopback=true low-latency=true";

/// The screen to capture: the primary monitor.
pub struct Screen;

impl Screen {
    pub fn open(_source: VideoSource) -> Result<Self> {
        Ok(Self)
    }

    /// Pipeline source with frames in system memory.
    pub fn source(&self, fps: u32) -> String {
        format!(
            "d3d11screencapturesrc show-cursor=true \
             ! video/x-raw,framerate={fps}/1,pixel-aspect-ratio=1/1"
        )
    }

    /// Whether frames arrive only when the screen changes.
    pub fn only_changes(&self) -> bool {
        false
    }

    /// Whether the desktop has ended the capture.
    pub fn closed(&self) -> bool {
        false
    }
}

/// Ways for raw frames through graphics memory, best first, each with what it
/// means if it does not work. None yet.
pub fn gpu_routes(
    _cfg: &VideoConfig,
    _src: &str,
    _screen: Option<&Screen>,
    _encoder: Encoder,
) -> Vec<(Route, &'static str)> {
    Vec::new()
}

/// Set up the elements of [`gpu_routes`], if the pipeline has them.
pub fn prepare(_pipeline: &gst::Pipeline) -> Result<()> {
    Ok(())
}
