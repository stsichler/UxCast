//! Screen and sound capture on Linux (X11, Wayland, PulseAudio/PipeWire), and
//! ways through graphics memory for VA-API encoders.

mod memdup;
mod outputs;
mod portal;
mod shared_pool;
mod speaker;
mod va_buffers;
mod x11;
mod x11src;

pub use speaker::OutputDelay;

/// Make the own elements of this platform known to GStreamer.
pub fn register() -> Result<(), gst::glib::BoolError> {
    x11src::register()
}

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::glib::translate::from_glib_none;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;

use super::video::{Encoder, Route, VideoConfig, VideoSource, crop_and_borders, scale};
use super::{answer_allocation, element_exists};
use crate::os::is_wayland_session;
use portal::ScreenCast;

/// Pipeline source for what the default output plays. Timestamps from the
/// clock on arrival: with the default (`slave-method=skew`) they stay
/// `buffer-time` too late after the capture was held up once, and the sound
/// with them.
pub const SYSTEM_AUDIO: &str = "pulsesrc device=@DEFAULT_MONITOR@ buffer-time=100000 \
     latency-time=10000 slave-method=re-timestamp";

/// Name of the element that brings raw frames from shared to graphics memory.
const UPLOAD: &str = "upload";

/// Name of the element that takes the compositor's frames in graphics memory.
const IMPORT: &str = "import";

/// Caps feature of frames in graphics memory.
const VA_MEMORY: &str = "(memory:VAMemory)";

/// The screen to capture. Must stay open while the pipeline runs.
pub enum Screen {
    X11,
    Wayland(ScreenCast),
}

impl Screen {
    /// Wayland may ask the user which screen to share.
    pub fn open(source: VideoSource) -> Result<Self> {
        let wayland = match source {
            VideoSource::Wayland => true,
            VideoSource::X11 => false,
            _ => is_wayland_session(),
        };
        Ok(if wayland {
            Self::Wayland(ScreenCast::open()?)
        } else {
            Self::X11
        })
    }

    /// Pipeline source with frames in system memory.
    pub fn source(&self, fps: u32) -> String {
        match self {
            Self::X11 => {
                let every = x11::refreshes_per_frame(fps);
                match every.map(|n| (n, x11src::unusable())) {
                    Some((n, None)) => return format!("uxcastx11src fps={fps} every={n}"),
                    Some((_, Some(why))) => {
                        static ONCE: std::sync::Once = std::sync::Once::new();
                        ONCE.call_once(|| eprintln!("warning: {why}; the picture can stutter"));
                    }
                    None => {}
                }
                x11_source(x11::frame_rate(fps))
            }
            Self::Wayland(cast) => cast.source(fps, false),
        }
    }

    /// Whether frames arrive only when the screen changes.
    pub fn only_changes(&self) -> bool {
        matches!(self, Self::Wayland(_))
    }

    /// Whether the desktop has ended the capture; waits for that up to `wait`.
    pub fn closed(&self, wait: std::time::Duration) -> bool {
        matches!(self, Self::Wayland(cast) if cast.closed(wait))
    }
}

fn x11_source(rate: gst::Fraction) -> String {
    // Written out: as text, 30/1 is 30, which is no frame rate for GStreamer
    let (n, d) = (rate.numer(), rate.denom());
    format!("ximagesrc use-damage=false show-pointer=true ! video/x-raw,framerate={n}/{d}")
}

/// Ways for raw frames through graphics memory, best first, each with what it
/// means if it does not work. `src` is the source with frames in system
/// memory, `screen` the screen it captures.
pub fn gpu_routes(
    cfg: &VideoConfig,
    src: &str,
    screen: Option<&Screen>,
    encoder: Encoder,
) -> Vec<(Route, &'static str)> {
    let mut routes = Vec::new();
    if encoder != Encoder::Va || !element_exists("vapostproc") {
        return routes;
    }
    let (w, h) = (cfg.width, cfg.height);
    if let Some(Screen::Wayland(cast)) = screen {
        // Frames stay in graphics memory
        let (crop, borders) = crop_and_borders(cfg.zoom);
        let route = Route {
            source: cast.source(cfg.fps, true),
            convert: format!(
                "{crop}vapostproc name={IMPORT} add-borders={borders} \
                 ! video/x-raw{VA_MEMORY},format=NV12,width={w},height={h},pixel-aspect-ratio=1/1"
            ),
            memory: VA_MEMORY,
        };
        routes.push((route, "copying the screen via the CPU"));
    }
    if shared_pool::available() {
        // Scaled by the CPU into shared memory, which the GPU reads. From
        // ordinary memory, the Intel driver allocates a buffer of several MB
        // per frame, which can make the kernel swap and the whole desktop
        // stutter.
        let scale = scale(w, h, cfg.zoom, encoder.input_caps());
        let route = Route {
            source: src.to_owned(),
            convert: format!(
                "{scale} ! vapostproc name={UPLOAD} ! video/x-raw{VA_MEMORY},format=NV12"
            ),
            memory: VA_MEMORY,
        };
        routes.push((route, "encoding without shared memory"));
    }
    routes
}

/// Set up the elements of [`gpu_routes`], if the pipeline has them.
pub fn prepare(pipeline: &gst::Pipeline) -> Result<()> {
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
    Ok(())
}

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

#[cfg(test)]
mod tests {
    use super::*;

    /// Whole numbers, too.
    #[test]
    fn x11_source_with_any_rate() {
        crate::media::init().unwrap();
        for (n, d) in [(30, 1), (29975, 1000)] {
            let source = x11_source(gst::Fraction::new(n, d));
            gst::parse::launch(&format!("{source} ! fakesink")).unwrap();
        }
    }

    #[test]
    fn lasting_memory_replaces_shares_of_it() {
        crate::media::init().unwrap();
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
