//! Screen and sound capture on Linux (X11, Wayland, PulseAudio/PipeWire), and
//! ways through graphics memory for the encoders of Intel and AMD.

mod memdup;
mod outputs;
mod portal;
mod shared_pool;
mod speaker;
mod va_buffers;
mod window_crop;
mod x11;
mod x11part;
mod x11src;
mod x11wire;

pub use speaker::OutputDelay;

/// Make the own elements of this platform known to GStreamer.
pub fn register() -> Result<(), gst::glib::BoolError> {
    x11src::register()
}

use anyhow::{Context, Result, bail};
use gstreamer as gst;
use gstreamer::glib::translate::from_glib_none;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;

use super::video::{Encoder, Route, VideoConfig, VideoSource, crop_and_borders, scale};
use super::{answer_allocation, element_exists};
use crate::media::sources::{self, Choice, Part};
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

/// Monitors and windows to choose from; `None` on Wayland, where only the
/// desktop may show them.
pub fn list_sources() -> Result<Option<(Vec<sources::Monitor>, Vec<sources::Window>)>> {
    if is_wayland_session() {
        return Ok(None);
    }
    Ok(Some((x11part::monitors()?, x11part::windows()?)))
}

/// The screen to capture. Must stay open while the pipeline runs.
pub enum Screen {
    X11,
    /// A monitor.
    X11Area(x11part::Rect),
    X11Window(u32),
    Wayland(ScreenCast),
}

impl Screen {
    /// Wayland may ask the user what to share.
    pub fn open(source: VideoSource, part: &Part) -> Result<Self> {
        let wayland = match source {
            VideoSource::Wayland => true,
            VideoSource::X11 => false,
            _ => is_wayland_session(),
        };
        if wayland {
            return Ok(Self::Wayland(ScreenCast::open(part)?));
        }
        Ok(match part {
            Part::All => Self::X11,
            Part::Monitor(Choice::Named(name)) => {
                let all = x11part::monitors()?;
                let m = sources::monitor(&all, name)?;
                Self::X11Area(x11part::Rect {
                    x: m.x,
                    y: m.y,
                    width: m.width,
                    height: m.height,
                })
            }
            Part::Window(Choice::Named(title)) => {
                if let Some(why) = x11src::no_capture() {
                    bail!("cannot capture a window: {why}");
                }
                let all = x11part::windows()?;
                let id = &sources::window(&all, title)?.id;
                Self::X11Window(u32::from_str_radix(id.trim_start_matches("0x"), 16)?)
            }
            Part::Monitor(Choice::Ask) | Part::Window(Choice::Ask) => {
                bail!("only Wayland desktops ask; `uxcast sources` lists what there is")
            }
        })
    }

    /// Pipeline source with frames in system memory.
    pub fn source(&self, fps: u32) -> String {
        match self {
            // Has no refreshes to follow if none fits, but works all the same
            Self::X11Window(id) => format!("uxcastx11src fps={fps} window={id}"),
            Self::X11 | Self::X11Area(_) => {
                let area = match self {
                    Self::X11Area(area) => *area,
                    _ => x11part::Rect::default(),
                };
                let own = || {
                    let x11part::Rect {
                        x,
                        y,
                        width,
                        height,
                    } = area;
                    format!("uxcastx11src fps={fps} x={x} y={y} width={width} height={height}")
                };
                if x11::in_step(fps).is_some() {
                    let Some(why) = x11src::unusable() else {
                        return own();
                    };
                    static ONCE: std::sync::Once = std::sync::Once::new();
                    ONCE.call_once(|| crate::status::warning!("{why}; the picture can stutter"));
                }
                // Not in the runtimes of Flatpak; ours also works out of step
                if !element_exists("ximagesrc") && x11src::no_capture().is_none() {
                    return own();
                }
                x11_source(x11::frame_rate(fps), area)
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
        match self {
            Self::Wayland(cast) => cast.closed(wait),
            Self::X11Window(_) => x11src::window_closed(),
            _ => false,
        }
    }
}

fn x11_source(rate: gst::Fraction, area: x11part::Rect) -> String {
    // Written out: as text, 30/1 is 30, which is no frame rate for GStreamer
    let (n, d) = (rate.numer(), rate.denom());
    let mut part = String::new();
    if area != x11part::Rect::default() {
        // The last column and row, not the ones after
        let (x, y) = (i32::from(area.x), i32::from(area.y));
        let end = (
            x + i32::from(area.width) - 1,
            y + i32::from(area.height) - 1,
        );
        part = format!(" startx={x} starty={y} endx={} endy={}", end.0, end.1);
    }
    format!("ximagesrc use-damage=false show-pointer=true{part} ! video/x-raw,framerate={n}/{d}")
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
    if !matches!(encoder, Encoder::Va | Encoder::Qsv) || !element_exists("vapostproc") {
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
    if let Some(crop) = pipeline.by_name(window_crop::WINDOW) {
        window_crop::install(&crop)?;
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
            let source = x11_source(gst::Fraction::new(n, d), x11part::Rect::default());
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
