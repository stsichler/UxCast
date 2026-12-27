//! Screen capture and H.264/H.265 encoding.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;

use super::platform::{self, Screen};
use super::{Pipeline, REPEAT, Unit, element_exists, fill};
use crate::media::bitstream::Codec;
use crate::media::video::{FIRST_FRAME_TIMEOUT, Zoom};
pub(super) use crate::media::video::{VideoConfig, VideoSource};

/// Limit for filling all queues at the start.
const FILL_TIMEOUT: Duration = Duration::from_secs(2);

/// Encoded frames that can wait for the network.
const ENCODED_QUEUE: u64 = 8;

/// Raw frames that can wait for the encoder.
const RAW_QUEUE: u32 = 2;

/// Frames dropped while [`Video::fill_queues`] fills the queues.
const DROPPED_FRAMES: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Encoder {
    #[cfg_attr(
        target_os = "linux",
        doc = "First one that works: nvenc, va, qsv, x264, openh264"
    )]
    #[cfg_attr(
        all(windows, software_encoders),
        doc = "First one that works: nvenc, qsv, mf, x264, openh264"
    )]
    #[cfg_attr(
        all(windows, not(software_encoders)),
        doc = "First one that works: nvenc, qsv, mf"
    )]
    Auto,
    #[cfg_attr(
        target_os = "linux",
        doc = "NVIDIA NVENC (nvcudah264enc, nvcudah265enc; GStreamer 1.28: nvh264enc, nvh265enc)"
    )]
    #[cfg_attr(windows, doc = "NVIDIA NVENC (nvd3d11h264enc, nvd3d11h265enc)")]
    Nvenc,
    /// VA-API, e.g. Intel or AMD graphics (vah264enc, vah265enc)
    #[cfg(target_os = "linux")]
    Va,
    /// Intel Quick Sync Video (qsvh264enc, qsvh265enc)
    Qsv,
    /// Media Foundation: the graphics driver's encoder, e.g. AMD, or else the
    /// one of Windows (software, H.264 only) (mfh264enc, mfh265enc)
    #[cfg(windows)]
    Mf,
    /// x264 (software, H.264 only)
    #[cfg(software_encoders)]
    X264,
    /// OpenH264 (software, H.264 only, baseline profile)
    #[cfg(software_encoders)]
    Openh264,
}

impl Encoder {
    pub const CANDIDATES: &[Encoder] = &[
        Encoder::Nvenc,
        #[cfg(target_os = "linux")]
        Encoder::Va,
        Encoder::Qsv,
        #[cfg(windows)]
        Encoder::Mf,
        #[cfg(software_encoders)]
        Encoder::X264,
        #[cfg(software_encoders)]
        Encoder::Openh264,
    ];

    pub fn is_hardware(self) -> bool {
        match self {
            Encoder::Auto => false,
            #[cfg(software_encoders)]
            Encoder::X264 | Encoder::Openh264 => false,
            _ => true,
        }
    }

    /// Whether this computer has it.
    pub fn available(self) -> bool {
        self.element(Codec::H264).is_some_and(element_exists)
    }

    /// Name for users.
    pub fn label(self) -> &'static str {
        match self {
            Encoder::Auto => "auto",
            Encoder::Nvenc => "NVIDIA NVENC",
            #[cfg(target_os = "linux")]
            Encoder::Va => "VA-API",
            Encoder::Qsv => "Intel Quick Sync Video",
            #[cfg(windows)]
            Encoder::Mf => "Media Foundation",
            #[cfg(software_encoders)]
            Encoder::X264 => "x264 (CPU)",
            #[cfg(software_encoders)]
            Encoder::Openh264 => "OpenH264 (CPU)",
        }
    }

    /// Whether this is the software encoder of Windows, which Media Foundation
    /// offers if the graphics driver has none.
    fn is_from_windows(self, codec: Codec) -> bool {
        let name = self.name(codec);
        let software = |f: gst::ElementFactory| {
            let class = f.metadata("klass");
            class.is_some_and(|c| !c.contains("Hardware"))
        };
        name.starts_with("mf") && gst::ElementFactory::find(name).is_some_and(software)
    }

    pub fn supports(self, codec: Codec) -> bool {
        self.element(codec).is_some()
    }

    /// Name for a supported codec.
    pub fn name(self, codec: Codec) -> &'static str {
        self.element(codec).expect("supported codec")
    }

    /// GStreamer element for a codec; `None` if this encoder cannot do it.
    fn element(self, codec: Codec) -> Option<&'static str> {
        Some(match (self, codec) {
            #[cfg(target_os = "linux")]
            (Encoder::Nvenc, Codec::H264) => newest("nvcudah264enc", "nvh264enc"),
            #[cfg(target_os = "linux")]
            (Encoder::Nvenc, Codec::H265) => newest("nvcudah265enc", "nvh265enc"),
            #[cfg(windows)]
            (Encoder::Nvenc, Codec::H264) => "nvd3d11h264enc",
            #[cfg(windows)]
            (Encoder::Nvenc, Codec::H265) => "nvd3d11h265enc",
            #[cfg(target_os = "linux")]
            (Encoder::Va, Codec::H264) => "vah264enc",
            #[cfg(target_os = "linux")]
            (Encoder::Va, Codec::H265) => "vah265enc",
            (Encoder::Qsv, Codec::H264) => "qsvh264enc",
            (Encoder::Qsv, Codec::H265) => "qsvh265enc",
            #[cfg(windows)]
            (Encoder::Mf, Codec::H264) => "mfh264enc",
            #[cfg(windows)]
            (Encoder::Mf, Codec::H265) => "mfh265enc",
            #[cfg(software_encoders)]
            (Encoder::X264, Codec::H264) => "x264enc",
            #[cfg(software_encoders)]
            (Encoder::Openh264, Codec::H264) => "openh264enc",
            _ => return None,
        })
    }

    /// Raw input format: 8-bit 4:2:0 for the hardware encoders; otherwise
    /// they may pick a 10-bit 4:4:4 profile that receivers cannot decode.
    pub(super) fn input_caps(self) -> &'static str {
        if self.is_hardware() {
            ",format=NV12"
        } else {
            ""
        }
    }

    fn pipeline_part(self, codec: Codec, cfg: &VideoConfig) -> String {
        let gop = cfg.keyframe_interval.max(1);
        let kbps = cfg.bitrate_kbps;
        let element = self.element(codec).expect("supported codec");
        let caps = caps(codec);
        let profile = match codec {
            Codec::H264 => "profile=high",
            Codec::H265 => "profile=main",
        };
        // Else H.265 at 60 frames per second is too slow; not tried on Windows
        let speed = if cfg!(target_os = "linux") {
            "target-usage=7 "
        } else {
            ""
        };
        match self {
            #[cfg(target_os = "linux")]
            Encoder::Nvenc if element.starts_with("nvcuda") => format!(
                "{element} preset=p4 tune=ultra-low-latency rate-control=cbr \
                 zero-reorder-delay=true b-frames=0 aud=false bitrate={kbps} gop-size={gop} ! {caps},{profile}"
            ),
            // Same settings, older property names (Windows; Linux with
            // GStreamer 1.28, where the CUDA encoder is called nvh264enc)
            Encoder::Nvenc => format!(
                "{element} preset=p4 tune=ultra-low-latency rc-mode=cbr \
                 zerolatency=true bframes=0 aud=false bitrate={kbps} gop-size={gop} ! {caps},{profile}"
            ),
            #[cfg(target_os = "linux")]
            Encoder::Va => format!(
                "{element} rate-control=cbr target-usage=7 b-frames=0 ref-frames=1 aud=false \
                 bitrate={kbps} key-int-max={gop} ! {caps},{profile}"
            ),
            // Every keyframe is an IDR frame by default
            Encoder::Qsv => format!(
                "{element} rate-control=cbr low-latency=true b-frames=0 ref-frames=1 {speed}\
                 bitrate={kbps} gop-size={gop} ! {caps},{profile}"
            ),
            #[cfg(windows)]
            Encoder::Mf => format!(
                "{element} rc-mode=cbr low-latency=true ref=1 \
                 bitrate={kbps} gop-size={gop} ! {caps},{profile}"
            ),
            #[cfg(software_encoders)]
            Encoder::X264 => format!(
                "x264enc tune=zerolatency speed-preset=veryfast bframes=0 aud=false \
                 bitrate={kbps} key-int-max={gop} ! {caps},{profile}"
            ),
            #[cfg(software_encoders)]
            // Not usage-type=screen: a film then takes three times the bit rate
            Encoder::Openh264 => format!(
                "openh264enc usage-type=camera rate-control=bitrate complexity=low \
                 bitrate={} gop-size={gop} ! {caps}",
                u64::from(kbps) * 1000
            ),
            Encoder::Auto => unreachable!("auto is resolved before"),
        }
    }
}

/// `name`, or `before` if there is no element of that name: GStreamer 1.28
/// calls NVIDIA's CUDA encoders nvh264enc/nvh265enc again.
#[cfg(target_os = "linux")]
fn newest(name: &'static str, before: &'static str) -> &'static str {
    if gst::ElementFactory::find(name).is_some() {
        name
    } else {
        before
    }
}

/// Encoder output; parameter sets come before every keyframe.
fn caps(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "video/x-h264,stream-format=byte-stream,alignment=au",
        Codec::H265 => "video/x-h265,stream-format=byte-stream,alignment=au",
    }
}

/// How raw frames get from the source to the encoder.
pub(super) struct Route {
    /// Pipeline part that captures.
    pub source: String,
    /// Pipeline part that scales to the output size.
    pub convert: String,
    /// Caps feature of the memory the encoder gets; empty: system memory.
    pub memory: &'static str,
}

impl Route {
    /// Through system memory; works with every encoder.
    fn system_memory(cfg: &VideoConfig, src: &str, encoder: Encoder) -> Self {
        Self {
            source: src.to_owned(),
            convert: scale(cfg.width, cfg.height, cfg.zoom, encoder.input_caps()),
            memory: "",
        }
    }
}

impl VideoConfig {
    /// Source part of the pipeline. The screen must stay open while the
    /// pipeline runs.
    fn source(&self) -> Result<(String, Option<Screen>)> {
        let (w, h, fps) = (self.width, self.height, self.fps);
        if self.source == VideoSource::Test {
            #[cfg(target_os = "linux")]
            if self.part != Default::default() {
                bail!("the test pattern has no monitors or windows");
            }
            let src = format!(
                "videotestsrc is-live=true pattern=ball ! video/x-raw,width={w},height={h},framerate={fps}/1"
            );
            return Ok((src, None));
        }
        let screen = Screen::open(self.source, &self.part)?;
        Ok((screen.source(fps), Some(screen)))
    }

    /// `repeat`: the source sends frames only on changes; repeat the last one.
    fn pipeline(&self, route: &Route, repeat: bool, codec: Codec, encoder: Encoder) -> String {
        let Route {
            source,
            convert,
            memory,
        } = route;
        let fps = self.fps;
        // frames are repeated after scaling: holds a small copy instead of
        // the source's buffer
        let repeat = if repeat {
            // graphics memory brings its own buffer pool
            let name = if memory.is_empty() { REPEAT } else { "keep" };
            format!(" ! uxcastpace name={name} fps={fps} repeat=true")
        } else {
            String::new()
        };
        // the leaky queue drops raw frames when the encoder falls behind;
        // encoded frames are never dropped (that would break the stream)
        format!(
            "{source} ! queue name=raw leaky=downstream max-size-buffers={RAW_QUEUE} max-size-bytes=0 max-size-time=0 \
             ! {convert}{repeat} ! {} ! appsink name=sink sync=false max-buffers={ENCODED_QUEUE} drop=false",
            encoder.pipeline_part(codec, self)
        )
    }
}

/// A way to capture and encode.
pub struct Attempt {
    pub codec: Codec,
    pub encoder: Encoder,
    description: String,
    /// What it means if it does not work.
    pub warning: String,
}

/// What is captured.
pub struct Capture(Option<Screen>);

impl Capture {
    /// Whether the desktop has ended the capture; waits for that up to `wait`.
    pub fn closed(&self, wait: Duration) -> bool {
        self.0.as_ref().is_some_and(|s| s.closed(wait))
    }
}

/// Open the screen. Returns the ways to capture and encode it, best first.
pub fn open(cfg: &VideoConfig) -> Result<(Capture, Vec<Attempt>)> {
    super::init()?;
    let all = cfg.candidates()?;
    let candidates: Vec<_> = all
        .iter()
        .copied()
        .filter(|(c, e)| element_exists(e.name(*c)))
        // too slow in software
        .filter(|(c, e)| *c != Codec::H265 || !e.is_from_windows(*c))
        .collect();
    #[cfg(windows)]
    let candidates = without_needless_mf(candidates);
    if candidates.is_empty() {
        let names: Vec<_> = all.iter().map(|(c, e)| e.name(*c)).collect();
        bail!("no video encoder found (GStreamer: {})", names.join(", "));
    }
    let (src, screen) = cfg.source()?;
    let repeat = screen.as_ref().is_some_and(Screen::only_changes);
    let mut attempts = Vec::new();
    for (codec, encoder) in candidates {
        let mut add = |route: &Route, warning: String| {
            attempts.push(Attempt {
                codec,
                encoder,
                description: cfg.pipeline(route, repeat, codec, encoder),
                warning,
            })
        };
        if !encoder.is_from_windows(codec) {
            for (route, warning) in platform::gpu_routes(cfg, &src, screen.as_ref(), encoder) {
                add(&route, warning.to_owned());
            }
        }
        add(
            &Route::system_memory(cfg, &src, encoder),
            format!("encoder {} does not work", encoder.name(codec)),
        );
    }
    Ok((Capture(screen), attempts))
}

/// A running capture with encoder.
pub struct Video {
    pipeline: Pipeline,
    /// The keyframe found by [`Self::fill_queues`].
    first: Option<Unit>,
}

impl Video {
    pub fn start(cfg: &VideoConfig, attempt: &Attempt) -> Result<Self> {
        let fill = (cfg.zoom == Zoom::Fill).then_some((cfg.width, cfg.height));
        Ok(Self {
            pipeline: Pipeline::start_filling(&attempt.description, fill)?,
            first: None,
        })
    }

    /// Next encoded frame as a byte stream, or `None` after `timeout`.
    pub fn next(&mut self, timeout: Duration) -> Result<Option<Unit>> {
        match self.first.take() {
            Some(unit) => Ok(Some(unit)),
            None => self.pipeline.next(timeout),
        }
    }

    /// Let all queues fill up once, as if the network stalled. Then all
    /// buffers exist, also those of encoder and graphics driver, and memory
    /// use stays the same from now on. Starts over with a new keyframe.
    pub fn fill_queues(&mut self) -> Result<()> {
        let raw = self.pipeline.pipeline.by_name("raw");
        let raw = raw.context("no queue for raw frames")?;
        // The queue reports each raw frame that finds it full, and drops one
        let (tx, overruns) = std::sync::mpsc::channel();
        let waiting = self.pipeline.waiting.clone();
        let handler = raw.connect("overrun", false, move |_| {
            if waiting.load(Ordering::Relaxed) >= ENCODED_QUEUE {
                let _ = tx.send(());
            }
            None
        });
        // Dropped frames need buffers, too, so wait for some. There may be
        // none if the screen does not change.
        let end = Instant::now() + FILL_TIMEOUT;
        for _ in 0..DROPPED_FRAMES {
            let left = end.saturating_duration_since(Instant::now());
            if overruns.recv_timeout(left).is_err() {
                break;
            }
        }
        raw.disconnect(handler);
        while self.pipeline.pull(Duration::ZERO)?.is_some() {}
        let next = || {
            let unit = self.pipeline.next(FIRST_FRAME_TIMEOUT)?;
            unit.context("no video frame within 5 s")
        };
        // Skip what was captured before the dropped frames: no gap later on
        let drained = crate::clock::now();
        while next()?.time < drained {}
        // The encoder announces the keyframe we ask for; others may come first
        let announced = Arc::new(AtomicBool::new(false));
        let pad = self.pipeline.sink.static_pad("sink");
        let pad = pad.context("no sink pad")?;
        let seen = announced.clone();
        let probe = pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if info
                .event()
                .is_some_and(|e| gst_video::ForceKeyUnitEvent::is(e))
            {
                seen.store(true, Ordering::Relaxed);
            }
            gst::PadProbeReturn::Ok
        });
        let event = gst_video::UpstreamForceKeyUnitEvent::builder()
            .all_headers(true)
            .build();
        self.pipeline.sink.send_event(event);
        let asked = Instant::now();
        loop {
            let unit = next()?;
            let ours = announced.load(Ordering::Relaxed) || asked.elapsed() > FILL_TIMEOUT;
            if ours && unit.keyframe {
                if let Some(probe) = probe {
                    pad.remove_probe(probe);
                }
                self.first = Some(unit);
                return Ok(());
            }
        }
    }
}

/// Leave out Media Foundation if NVENC or QSV is there: it would drive the
/// same hardware, and after NVENC in the same process it made the process
/// crash on NVIDIA.
#[cfg(windows)]
fn without_needless_mf(candidates: Vec<(Codec, Encoder)>) -> Vec<(Codec, Encoder)> {
    let vendor = |e: &Encoder| matches!(e, Encoder::Nvenc | Encoder::Qsv);
    if !candidates.iter().any(|(_, e)| vendor(e)) {
        return candidates;
    }
    candidates
        .into_iter()
        .filter(|&(_, e)| e != Encoder::Mf)
        .collect()
}

/// Pipeline part that crops the picture (see [`fill`]), and whether scaling
/// adds borders. Not after cropping: it is exact only to a pixel.
pub(super) fn crop_and_borders(zoom: Zoom) -> (String, bool) {
    match zoom {
        Zoom::Fit => (String::new(), true),
        Zoom::Fill => (format!("videocrop name={} ! ", fill::CROP), false),
        Zoom::Stretch => (String::new(), false),
    }
}

/// Scale to the output size (see [`Zoom`]). Needs a correct pixel aspect ratio
/// upstream. Two threads take 2/3 of the time of one; many (0) are hardly
/// faster, but need several times the CPU time.
pub(super) fn scale(width: u32, height: u32, zoom: Zoom, extra_caps: &str) -> String {
    let (crop, borders) = crop_and_borders(zoom);
    format!(
        "{crop}videoscale add-borders={borders} n-threads=2 ! videoconvert n-threads=0 \
         ! video/x-raw,width={width},height={height},pixel-aspect-ratio=1/1{extra_caps}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::bitstream::tests::au;
    use crate::media::bitstream::{codec_data, parameter_sets};
    use crate::media::gst::{missing, recycle};
    use crate::media::{CodecChoice, VideoStream, h264};
    use std::sync::{Mutex, MutexGuard};

    /// One test at a time with hardware encoders: GeForce cards allow only a
    /// few encoding sessions.
    fn hardware_encoder() -> MutexGuard<'static, ()> {
        static HARDWARE: Mutex<()> = Mutex::new(());
        crate::sync::lock(&HARDWARE)
    }

    #[cfg(software_encoders)]
    #[test]
    fn no_heap_operations_while_streaming() {
        if missing("x264enc") {
            return;
        }
        let cfg = VideoConfig {
            source: VideoSource::Test,
            codec: CodecChoice::H264,
            encoder: Encoder::X264,
            width: 320,
            height: 180,
            keyframe_interval: 10,
            ..Default::default()
        };
        let mut s = VideoStream::start(&cfg).unwrap();
        let mut frames = |n| {
            for _ in 0..n {
                let frame = s.next(Duration::from_secs(2)).unwrap();
                assert!(frame.is_some(), "frame within 2 s");
            }
        };
        frames(15);
        let operations = crate::heap_count::heap_operations(|| frames(30));
        assert_eq!(operations, 0);
    }

    /// If the network stalls, all queues fill up; the buffers for that must
    /// exist already. Run alone, other tests allocate, too:
    /// `cargo test -- --ignored --test-threads=1 stall`.
    #[test]
    #[ignore]
    fn no_new_blocks_after_a_stall() {
        let wanted = std::env::var("STALL_ENCODER").unwrap_or("x264".into());
        let encoder = <Encoder as clap::ValueEnum>::from_str(&wanted, true).unwrap();
        let cfg = VideoConfig {
            encoder,
            ..Default::default()
        };
        let mut s = VideoStream::start(&cfg).unwrap();
        let mut frames = |n| {
            for _ in 0..n {
                let frame = s.next(Duration::from_secs(2)).unwrap();
                assert!(frame.is_some(), "frame within 2 s");
            }
        };
        frames(90);
        let before = recycle::allocated();
        std::thread::sleep(Duration::from_secs(2));
        frames(90);
        let after = recycle::allocated();
        assert_eq!(before, after, "{wanted}");
    }

    /// The records are the same as those of GStreamer's parsers.
    #[test]
    fn codec_data_like_gstreamer() {
        check_codec_data(&[
            #[cfg(software_encoders)]
            (Codec::H264, Encoder::X264, "h264parse"),
            #[cfg(software_encoders)]
            (Codec::H264, Encoder::Openh264, "h264parse"),
            (Codec::H264, Encoder::Nvenc, "h264parse"),
            (Codec::H265, Encoder::Nvenc, "h265parse"),
            #[cfg(target_os = "linux")]
            (Codec::H264, Encoder::Va, "h264parse"),
            #[cfg(target_os = "linux")]
            (Codec::H265, Encoder::Va, "h265parse"),
            (Codec::H264, Encoder::Qsv, "h264parse"),
            (Codec::H265, Encoder::Qsv, "h265parse"),
        ]);
    }

    /// Run alone (`cargo test -- --ignored mf`): after NVENC, Media
    /// Foundation on NVIDIA made the process crash later on.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn codec_data_like_gstreamer_mf() {
        check_codec_data(&[
            (Codec::H264, Encoder::Mf, "h264parse"),
            (Codec::H265, Encoder::Mf, "h265parse"),
        ]);
    }

    fn check_codec_data(cases: &[(Codec, Encoder, &str)]) {
        super::super::init().unwrap();
        let _hardware = hardware_encoder();
        for &(codec, encoder, parser) in cases {
            if !element_exists(encoder.element(codec).unwrap()) || !element_exists(parser) {
                eprintln!("{encoder:?} {codec:?} not available, skipped");
                continue;
            }
            let format = match codec {
                Codec::H264 => "video/x-h264,stream-format=avc",
                Codec::H265 => "video/x-h265,stream-format=hvc1",
            };
            let p = Pipeline::start(&format!(
                "videotestsrc num-buffers=1 ! video/x-raw,width=640,height=360{} \
                 ! {} ! {parser} ! {format} ! appsink name=sink",
                encoder.input_caps(),
                encoder.pipeline_part(codec, &VideoConfig::default())
            ))
            .unwrap();
            let sample = p.pull(Duration::from_secs(5)).unwrap().unwrap();
            let structure = sample.caps().unwrap().structure(0).unwrap();
            let record = structure.get::<gst::Buffer>("codec_data").unwrap();
            let record = record.map_readable().unwrap().to_vec();
            let sets = au(&parameter_sets(codec, &record).unwrap());
            let own = codec_data(codec, &sets).unwrap();
            // GStreamer 1.24 leaves out the last 4 bytes of `avcC`
            let like_1_24 = codec == Codec::H264 && own[..own.len() - 4] == record;
            assert!(
                own == record || like_1_24,
                "{encoder:?} {codec:?}: {own:x?} {record:x?}"
            );
        }
    }

    #[test]
    fn candidates() {
        #[cfg(target_os = "linux")]
        const HARDWARE: &[Encoder] = &[Encoder::Nvenc, Encoder::Va, Encoder::Qsv];
        #[cfg(windows)]
        const HARDWARE: &[Encoder] = &[Encoder::Nvenc, Encoder::Qsv, Encoder::Mf];
        #[cfg(software_encoders)]
        const SOFTWARE: &[Encoder] = &[Encoder::X264, Encoder::Openh264];
        #[cfg(not(software_encoders))]
        const SOFTWARE: &[Encoder] = &[];
        let with = |codec| move |&e| (codec, e);
        let cfg = |codec, encoder| VideoConfig {
            codec,
            encoder,
            ..Default::default()
        };
        let auto = cfg(CodecChoice::Auto, Encoder::Auto).candidates().unwrap();
        let expected: Vec<_> = (HARDWARE.iter().map(with(Codec::H265)))
            .chain(HARDWARE.iter().map(with(Codec::H264)))
            .chain(SOFTWARE.iter().map(with(Codec::H264)))
            .collect();
        assert_eq!(auto, expected);
        for &e in SOFTWARE {
            let auto = cfg(CodecChoice::Auto, e).candidates().unwrap();
            assert_eq!(auto, [(Codec::H264, e)]);
            assert!(cfg(CodecChoice::H265, e).candidates().is_err());
        }
        let h265: Vec<_> = HARDWARE.iter().map(with(Codec::H265)).collect();
        assert_eq!(
            cfg(CodecChoice::H265, Encoder::Auto).candidates().unwrap(),
            h265
        );
    }

    /// Scale a white picture of `w`x`h` to 320x180; gray values of the
    /// first column, middle column, first row and middle row.
    fn scaled_white(w: u32, h: u32) -> [u8; 4] {
        super::super::init().unwrap();
        let p = Pipeline::start(&format!(
            "videotestsrc num-buffers=1 pattern=white ! video/x-raw,width={w},height={h},pixel-aspect-ratio=1/1 \
             ! {} ! appsink name=sink",
            scale(320, 180, Zoom::Fit, ",format=GRAY8")
        ))
        .unwrap();
        let sample = p.pull(Duration::from_secs(5)).unwrap().unwrap();
        let map = sample.buffer().unwrap().map_readable().unwrap();
        let stride = map.len() / 180;
        let px = |x: usize, y: usize| map[y * stride + x];
        [px(0, 90), px(160, 90), px(160, 0), px(160, 90)]
    }

    /// Only the surplus is cut off, equally on both sides: a white 16:9 part
    /// in the middle of a black screen fills the output to its edges.
    #[test]
    fn filling_cuts_off_the_surplus() {
        if missing("videocrop") || missing("videobox") {
            return;
        }
        for (x, y) in [(0, 20), (40, 0), (0, 0)] {
            let description = format!(
                "videotestsrc num-buffers=1 pattern=white ! video/x-raw,format=BGRx,width=640,height=360 \
                 ! videobox left=-{x} right=-{x} top=-{y} bottom=-{y} ! video/x-raw,format=BGRx \
                 ! {} ! appsink name=sink",
                scale(320, 180, Zoom::Fill, ",format=GRAY8")
            );
            let p = Pipeline::start_filling(&description, Some((320, 180))).unwrap();
            let sample = p.pull(Duration::from_secs(5)).unwrap().unwrap();
            let map = sample.buffer().unwrap().map_readable().unwrap();
            let stride = map.len() / 180;
            for row in map.chunks(stride) {
                let darkest = row[..320].iter().min().unwrap();
                assert!(*darkest > 200, "{x}, {y}: black in the picture");
            }
        }
    }

    /// A 2:1 picture with black edges left and right: they stay visible, and
    /// there are no bars above and below.
    #[test]
    fn stretching_shows_everything_without_bars() {
        if missing("videobox") {
            return;
        }
        let p = Pipeline::start(&format!(
            "videotestsrc num-buffers=1 pattern=white ! video/x-raw,format=BGRx,width=640,height=360 \
             ! videobox left=-40 right=-40 ! video/x-raw,format=BGRx,width=720 \
             ! {} ! appsink name=sink",
            scale(320, 180, Zoom::Stretch, ",format=GRAY8")
        ))
        .unwrap();
        let sample = p.pull(Duration::from_secs(5)).unwrap().unwrap();
        let map = sample.buffer().unwrap().map_readable().unwrap();
        for row in map.chunks(map.len() / 180) {
            assert!(row[..14].iter().chain(&row[306..320]).all(|&p| p < 30));
            assert!(row[22..298].iter().all(|&p| p > 200));
        }
    }

    #[test]
    fn scaling_adds_bars_instead_of_stretching() {
        let [left, _, top, middle] = scaled_white(400, 300); // 4:3
        assert!(
            left < 30 && top > 200 && middle > 200,
            "bars left and right"
        );
        let [left, _, top, middle] = scaled_white(640, 200); // 16:5
        assert!(
            left > 200 && top < 30 && middle > 200,
            "bars top and bottom"
        );
    }

    /// A source that sends 4 frames per second, like a Wayland screen with
    /// few changes, still gives 30.
    #[cfg(software_encoders)]
    #[test]
    fn repeats_frames_of_a_slow_source() {
        if missing("x264enc") {
            return;
        }
        let cfg = VideoConfig {
            width: 320,
            height: 180,
            ..Default::default()
        };
        let src = "videotestsrc is-live=true ! video/x-raw,width=640,height=400,framerate=4/1 \
                   ! capssetter caps=video/x-raw,framerate=30/1";
        let route = Route::system_memory(&cfg, src, Encoder::X264);
        let attempt = Attempt {
            codec: Codec::H264,
            encoder: Encoder::X264,
            description: cfg.pipeline(&route, true, Codec::H264, Encoder::X264),
            warning: String::new(),
        };
        let mut s = VideoStream::try_start(&cfg, &attempt).unwrap();
        // scaling gets a buffer pool
        let repeat = s.source.pipeline.pipeline.by_name(REPEAT).unwrap();
        let pad = repeat.static_pad("sink").unwrap();
        let mut query = gst::query::Allocation::new(pad.current_caps().as_ref(), true);
        assert!(pad.query(&mut query));
        let pools: Vec<_> = query.allocation_pools().collect();
        assert!(matches!(pools[..], [(Some(_), 86400, 4, 0)]), "{pools:?}");

        let times: Vec<Duration> = (0..46)
            .map(|_| {
                let frame = s.next(Duration::from_secs(1)).unwrap();
                frame.expect("frame within 1 s").time
            })
            .collect();
        let span = times[45] - times[0];
        assert!(
            (1400..1700).contains(&span.as_millis()),
            "45 frames at almost 30 fps, got {span:?}"
        );
        assert!(times.windows(2).all(|t| t[1] > t[0]), "timestamps increase");
        let age = crate::clock::now().as_secs_f64() - times[45].as_secs_f64();
        assert!((0.0..0.5).contains(&age), "last frame is {age} s old");
    }

    fn check_stream(codec: Codec, encoder: Encoder) {
        if missing(encoder.element(codec).unwrap()) {
            return;
        }
        let _hardware = encoder.is_hardware().then(hardware_encoder);
        let cfg = VideoConfig {
            part: Default::default(),
            source: VideoSource::Test,
            codec: match codec {
                Codec::H264 => CodecChoice::H264,
                Codec::H265 => CodecChoice::H265,
            },
            encoder,
            width: 640,
            height: 360,
            zoom: Zoom::Fit,
            fps: 30,
            bitrate_kbps: 1000,
            keyframe_interval: 15,
        };
        let mut s = VideoStream::start(&cfg).unwrap();
        assert_eq!(s.codec(), codec);
        let mut frames = Vec::new();
        while frames.len() < 60 {
            frames.push(
                s.next(Duration::from_secs(2))
                    .unwrap()
                    .expect("frame within 2 s")
                    .clone(),
            );
        }
        assert!(frames[0].keyframe && frames[0].codec_data.is_some());
        if codec == Codec::H264 {
            let record = frames[0].codec_data.as_ref().unwrap();
            for ps in parameter_sets(codec, record).unwrap() {
                if codec.nal_type(ps[0]) == h264::SPS {
                    assert_eq!(h264::fix_sps(ps).unwrap(), None);
                }
            }
        }
        if codec == Codec::H265 {
            let profile = frames[0].codec_data.as_ref().unwrap()[1] & 0x1f;
            assert_eq!(profile, 1, "H.265 Main profile");
        }
        // frame times are capture times on the sender clock (encoders shift
        // buffer timestamps by 1000 hours; the segment undoes that)
        let age = crate::clock::now().as_secs_f64() - frames[59].time.as_secs_f64();
        assert!((0.0..1.0).contains(&age), "last frame is {age} s old");
        for pair in frames.windows(2) {
            assert!(pair[1].time > pair[0].time, "timestamps increase");
        }
        let span = frames[59].time - frames[0].time;
        assert!(
            (1900..2000).contains(&span.as_millis()),
            "59 frames at 30 fps without a gap, got {span:?}"
        );
        let keys: Vec<usize> = frames
            .iter()
            .enumerate()
            .filter(|(_, f)| f.keyframe)
            .map(|(i, _)| i)
            .collect();
        // Asked for a keyframe at the start, NVENC sends two in a row
        let twice = encoder == Encoder::Nvenc && keys == [0, 1, 16, 31, 46];
        assert!(
            twice || keys == [0, 15, 30, 45],
            "keyframe every 15 frames, got {keys:?}"
        );
        for f in &frames {
            let types = f.nal_types();
            assert!(!types.contains(&codec.aud()));
            let is_slice = |t: &u8| match (codec, f.keyframe) {
                (Codec::H264, true) => *t == 5,
                (Codec::H264, false) => *t == 1,
                (Codec::H265, true) => (16..=21).contains(t),
                (Codec::H265, false) => *t <= 9,
            };
            assert!(types.iter().any(is_slice), "{types:?}");
        }
    }

    #[cfg(software_encoders)]
    #[test]
    fn x264_test_pattern() {
        check_stream(Codec::H264, Encoder::X264);
    }

    #[cfg(software_encoders)]
    #[test]
    fn openh264_test_pattern() {
        check_stream(Codec::H264, Encoder::Openh264);
    }

    #[test]
    fn nvenc_h264_test_pattern() {
        check_stream(Codec::H264, Encoder::Nvenc);
    }

    #[test]
    fn nvenc_h265_test_pattern() {
        check_stream(Codec::H265, Encoder::Nvenc);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn va_h264_test_pattern() {
        check_stream(Codec::H264, Encoder::Va);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn va_h265_test_pattern() {
        check_stream(Codec::H265, Encoder::Va);
    }

    #[test]
    fn qsv_h264_test_pattern() {
        check_stream(Codec::H264, Encoder::Qsv);
    }

    #[test]
    fn qsv_h265_test_pattern() {
        check_stream(Codec::H265, Encoder::Qsv);
    }

    /// Alone, like [`codec_data_like_gstreamer_mf`].
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn mf_h264_test_pattern() {
        check_stream(Codec::H264, Encoder::Mf);
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn mf_h265_test_pattern() {
        check_stream(Codec::H265, Encoder::Mf);
    }
}
