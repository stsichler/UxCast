//! Screen capture and H.264/H.265 encoding.
//!
//! Output: one access unit per frame with a 4-byte big-endian length before
//! each NAL unit, as the AirPlay mirroring stream carries it, plus the
//! `avcC`/`hvcC` record (parameter sets) for the codec packet. Access unit
//! delimiters are removed; UxPlay does not expect them.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;

use super::h264;
use super::platform::{self, Screen};
use super::{Pipeline, REPEAT, element_exists, fill};

/// Time the encoder gets to deliver its first frame before it counts as broken.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// Limit for filling all queues at the start.
const FILL_TIMEOUT: Duration = Duration::from_secs(2);

/// Encoded frames that can wait for the network.
const ENCODED_QUEUE: u64 = 8;

/// Raw frames that can wait for the encoder.
const RAW_QUEUE: u32 = 2;

/// Initial size of reused buffers for one encoded frame; enough for usual
/// keyframes, so that they do not grow while streaming.
pub const FRAME_BUFFER: usize = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum VideoSource {
    #[cfg_attr(
        target_os = "linux",
        doc = "The screen: Wayland in a Wayland session, else X11"
    )]
    #[cfg_attr(windows, doc = "The primary monitor")]
    Screen,
    /// X11 screen ($DISPLAY)
    #[cfg(target_os = "linux")]
    X11,
    /// Wayland screen via the desktop's ScreenCast portal (PipeWire)
    #[cfg(target_os = "linux")]
    Wayland,
    /// Moving test pattern
    Test,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Codec {
    /// H.264
    H264,
    /// H.265 (HEVC); hardware encoders only
    H265,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::H265 => "H.265",
        }
    }

    /// Encoder output; parameter sets come before every keyframe.
    fn caps(self) -> &'static str {
        match self {
            Codec::H264 => "video/x-h264,stream-format=byte-stream,alignment=au",
            Codec::H265 => "video/x-h265,stream-format=byte-stream,alignment=au",
        }
    }

    /// NAL unit types of the parameter sets, in record order.
    fn parameter_sets(self) -> &'static [u8] {
        match self {
            Codec::H264 => &[h264::SPS, 8],
            Codec::H265 => &[32, 33, 34],
        }
    }

    /// NAL unit type from the first header byte.
    pub fn nal_type(self, first: u8) -> u8 {
        match self {
            Codec::H264 => first & 0x1f,
            Codec::H265 => (first >> 1) & 0x3f,
        }
    }

    fn aud(self) -> u8 {
        match self {
            Codec::H264 => 9,
            Codec::H265 => 35,
        }
    }
}

/// Codec choice; `Auto` takes H.265 when a hardware encoder for it works.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum CodecChoice {
    Auto,
    H264,
    H265,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Encoder {
    #[cfg_attr(
        target_os = "linux",
        doc = "First one that works: nvenc, va, x264, openh264"
    )]
    #[cfg_attr(windows, doc = "First one that works: nvenc, qsv, mf, x264, openh264")]
    Auto,
    #[cfg_attr(
        target_os = "linux",
        doc = "NVIDIA NVENC (nvcudah264enc, nvcudah265enc)"
    )]
    #[cfg_attr(windows, doc = "NVIDIA NVENC (nvd3d11h264enc, nvd3d11h265enc)")]
    Nvenc,
    /// VA-API, e.g. Intel or AMD graphics (vah264enc, vah265enc)
    #[cfg(target_os = "linux")]
    Va,
    /// Intel Quick Sync Video (qsvh264enc, qsvh265enc)
    #[cfg(windows)]
    Qsv,
    /// Media Foundation: the graphics driver's encoder, e.g. AMD (mfh264enc,
    /// mfh265enc)
    #[cfg(windows)]
    Mf,
    /// x264 (software, H.264 only)
    X264,
    /// OpenH264 (software, H.264 only, baseline profile)
    Openh264,
}

impl Encoder {
    const CANDIDATES: &[Encoder] = &[
        Encoder::Nvenc,
        #[cfg(target_os = "linux")]
        Encoder::Va,
        #[cfg(windows)]
        Encoder::Qsv,
        #[cfg(windows)]
        Encoder::Mf,
        Encoder::X264,
        Encoder::Openh264,
    ];

    pub fn is_hardware(self) -> bool {
        !matches!(self, Encoder::Auto | Encoder::X264 | Encoder::Openh264)
    }

    /// GStreamer element for a codec; `None` if this encoder cannot do it.
    pub fn element(self, codec: Codec) -> Option<&'static str> {
        Some(match (self, codec) {
            #[cfg(target_os = "linux")]
            (Encoder::Nvenc, Codec::H264) => "nvcudah264enc",
            #[cfg(target_os = "linux")]
            (Encoder::Nvenc, Codec::H265) => "nvcudah265enc",
            #[cfg(windows)]
            (Encoder::Nvenc, Codec::H264) => "nvd3d11h264enc",
            #[cfg(windows)]
            (Encoder::Nvenc, Codec::H265) => "nvd3d11h265enc",
            #[cfg(target_os = "linux")]
            (Encoder::Va, Codec::H264) => "vah264enc",
            #[cfg(target_os = "linux")]
            (Encoder::Va, Codec::H265) => "vah265enc",
            #[cfg(windows)]
            (Encoder::Qsv, Codec::H264) => "qsvh264enc",
            #[cfg(windows)]
            (Encoder::Qsv, Codec::H265) => "qsvh265enc",
            #[cfg(windows)]
            (Encoder::Mf, Codec::H264) => "mfh264enc",
            #[cfg(windows)]
            (Encoder::Mf, Codec::H265) => "mfh265enc",
            (Encoder::X264, Codec::H264) => "x264enc",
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
        let caps = codec.caps();
        let profile = match codec {
            Codec::H264 => "profile=high",
            Codec::H265 => "profile=main",
        };
        match self {
            #[cfg(target_os = "linux")]
            Encoder::Nvenc => format!(
                "{element} preset=p4 tune=ultra-low-latency rate-control=cbr \
                 zero-reorder-delay=true b-frames=0 aud=false bitrate={kbps} gop-size={gop} ! {caps},{profile}"
            ),
            // Same settings, older property names
            #[cfg(windows)]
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
            #[cfg(windows)]
            Encoder::Qsv => format!(
                "{element} rate-control=cbr low-latency=true b-frames=0 ref-frames=1 \
                 bitrate={kbps} gop-size={gop} ! {caps},{profile}"
            ),
            #[cfg(windows)]
            Encoder::Mf => format!(
                "{element} rc-mode=cbr low-latency=true ref=1 \
                 bitrate={kbps} gop-size={gop} ! {caps},{profile}"
            ),
            Encoder::X264 => format!(
                "x264enc tune=zerolatency speed-preset=veryfast bframes=0 aud=false \
                 bitrate={kbps} key-int-max={gop} ! {caps},{profile}"
            ),
            Encoder::Openh264 => format!(
                "openh264enc usage-type=screen rate-control=bitrate complexity=low \
                 bitrate={} gop-size={gop} ! {caps}",
                u64::from(kbps) * 1000
            ),
            Encoder::Auto => unreachable!("auto is resolved before"),
        }
    }
}

/// What to do if screen and video differ in shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Zoom {
    /// Show the whole screen, with black bars
    Fit,
    /// No black bars: cut off the edges of the screen
    Fill,
    /// No black bars: distort the picture
    Stretch,
}

#[derive(Clone, Debug)]
pub struct VideoConfig {
    pub source: VideoSource,
    pub codec: CodecChoice,
    pub encoder: Encoder,
    /// Output size.
    pub width: u32,
    pub height: u32,
    pub zoom: Zoom,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Frames from one keyframe to the next.
    pub keyframe_interval: u32,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            source: VideoSource::Screen,
            codec: CodecChoice::Auto,
            encoder: Encoder::Auto,
            width: 1920,
            height: 1080,
            zoom: Zoom::Fit,
            fps: 30,
            bitrate_kbps: 6000,
            keyframe_interval: 60,
        }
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
            let src = format!(
                "videotestsrc is-live=true pattern=ball ! video/x-raw,width={w},height={h},framerate={fps}/1"
            );
            return Ok((src, None));
        }
        let screen = Screen::open(self.source)?;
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
            let name = if memory.is_empty() { REPEAT } else { "freeze" };
            format!(
                " ! imagefreeze name={name} is-live=true allow-replace=true \
                 ! video/x-raw{memory},framerate={fps}/1"
            )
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

    /// Codec and encoder pairs to try, best first.
    fn candidates(&self) -> Result<Vec<(Codec, Encoder)>> {
        let encoders: &[Encoder] = match self.encoder {
            Encoder::Auto => Encoder::CANDIDATES,
            e => &[e],
        };
        let pairs = |codec: Codec, hardware_only: bool| {
            encoders
                .iter()
                .filter(move |e| !hardware_only || e.is_hardware())
                .filter(move |e| e.element(codec).is_some())
                .map(move |&e| (codec, e))
        };
        let list: Vec<_> = match self.codec {
            CodecChoice::H264 => pairs(Codec::H264, false).collect(),
            CodecChoice::H265 => pairs(Codec::H265, true).collect(),
            CodecChoice::Auto => pairs(Codec::H265, true)
                .chain(pairs(Codec::H264, false))
                .collect(),
        };
        if list.is_empty() {
            bail!("encoder {:?} cannot do H.265", self.encoder);
        }
        Ok(list)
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
/// upstream.
pub(super) fn scale(width: u32, height: u32, zoom: Zoom, extra_caps: &str) -> String {
    let (crop, borders) = crop_and_borders(zoom);
    format!(
        "{crop}videoscale add-borders={borders} ! videoconvert n-threads=0 \
         ! video/x-raw,width={width},height={height},pixel-aspect-ratio=1/1{extra_caps}"
    )
}

#[derive(Clone, Debug)]
pub struct VideoFrame {
    pub codec: Codec,
    /// One access unit: NAL units, each preceded by its 4-byte big-endian length.
    pub data: Vec<u8>,
    /// Capture time (see [`crate::clock::now`]).
    pub time: Duration,
    pub keyframe: bool,
    /// `avcC`/`hvcC` record; set on the first frame and whenever it changes.
    pub codec_data: Option<Vec<u8>>,
}

#[cfg(test)]
impl VideoFrame {
    /// NAL unit types in this access unit.
    pub fn nal_types(&self) -> Vec<u8> {
        nal_units(&self.data)
            .map(|n| self.codec.nal_type(n[0]))
            .collect()
    }
}

pub struct VideoStream {
    pipeline: Pipeline,
    /// The captured screen; dropped after the pipeline.
    screen: Option<Screen>,
    codec: Codec,
    encoder: Encoder,
    sps: SpsCache,
    sets: ParameterSets,
    /// The current frame; its buffer is reused.
    frame: VideoFrame,
    /// `frame` was not handed out yet.
    pending: bool,
}

impl VideoStream {
    /// Start capturing with the first codec and encoder that deliver a frame.
    pub fn start(cfg: &VideoConfig) -> Result<Self> {
        super::init()?;
        let all = cfg.candidates()?;
        let candidates: Vec<_> = all
            .iter()
            .copied()
            .filter(|(c, e)| element_exists(e.element(*c).unwrap()))
            .collect();
        #[cfg(windows)]
        let candidates = without_needless_mf(candidates);
        if candidates.is_empty() {
            let names: Vec<_> = all.iter().map(|(c, e)| e.element(*c).unwrap()).collect();
            bail!("no video encoder found (GStreamer: {})", names.join(", "));
        }
        let (src, mut screen) = cfg.source()?;
        let several = candidates.len() > 1;
        let repeat = screen.as_ref().is_some_and(Screen::only_changes);
        let mut error = None;
        for (codec, encoder) in candidates {
            for (route, warning) in platform::gpu_routes(cfg, &src, screen.as_ref(), encoder) {
                let pipeline = cfg.pipeline(&route, repeat, codec, encoder);
                match Self::try_start(cfg, &pipeline, codec, encoder) {
                    Ok(mut s) => {
                        s.screen = screen.take();
                        return Ok(s);
                    }
                    Err(e) => eprintln!("warning: {warning}: {e:#}"),
                }
            }
            let route = Route::system_memory(cfg, &src, encoder);
            let pipeline = cfg.pipeline(&route, repeat, codec, encoder);
            match Self::try_start(cfg, &pipeline, codec, encoder) {
                Ok(mut s) => {
                    s.screen = screen.take();
                    return Ok(s);
                }
                Err(e) if several => {
                    eprintln!(
                        "warning: encoder {} does not work: {e:#}",
                        encoder.element(codec).unwrap()
                    );
                    error = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(error.expect("at least one candidate"))
    }

    fn try_start(
        cfg: &VideoConfig,
        description: &str,
        codec: Codec,
        encoder: Encoder,
    ) -> Result<Self> {
        let fill = (cfg.zoom == Zoom::Fill).then_some((cfg.width, cfg.height));
        let pipeline = Pipeline::start_filling(description, fill)?;
        let mut s = Self {
            pipeline,
            screen: None,
            codec,
            encoder,
            sps: SpsCache::default(),
            sets: ParameterSets::new(),
            frame: VideoFrame {
                codec,
                data: Vec::with_capacity(FRAME_BUFFER),
                time: Duration::ZERO,
                keyframe: false,
                codec_data: None,
            },
            pending: false,
        };
        if s.next(FIRST_FRAME_TIMEOUT)?.is_none() {
            bail!("no video frame within 5 s");
        }
        s.fill_queues(cfg.fps)?;
        s.pending = true;
        Ok(s)
    }

    /// Let all queues fill up once, as if the network stalled. Then all
    /// buffers exist, also those of encoder and graphics driver, and memory
    /// use stays the same from now on. Starts over with a new keyframe.
    fn fill_queues(&mut self, fps: u32) -> Result<()> {
        let raw = self.pipeline.pipeline.by_name("raw");
        let raw = raw.context("no queue for raw frames")?;
        let start = Instant::now();
        let full = || {
            self.pipeline.sink.property::<u64>("current-level-buffers") >= ENCODED_QUEUE
                && raw.property::<u32>("current-level-buffers") >= RAW_QUEUE
        };
        // Raw frames may not queue up if the screen does not change
        while !full() && start.elapsed() < FILL_TIMEOUT {
            std::thread::sleep(Duration::from_millis(5));
        }
        // The source holds one more, and one is dropped for each new one
        std::thread::sleep(Duration::from_secs(2) / fps.max(1));
        while self.pipeline.pull(Duration::ZERO)?.is_some() {}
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
            let sample = self.pipeline.pull(FIRST_FRAME_TIMEOUT)?;
            let sample = sample.context("no keyframe within 5 s")?;
            let ours = announced.load(Ordering::Relaxed) || asked.elapsed() > FILL_TIMEOUT;
            if ours && sample.buffer().is_some_and(is_keyframe) {
                if let Some(probe) = probe {
                    pad.remove_probe(probe);
                }
                self.take(&sample)?;
                // Nobody has seen the first frame with the codec data, and
                // NVENC does not repeat it in this keyframe
                let record = codec_data(self.codec, &self.sets.current);
                self.frame.codec_data = Some(record.context("invalid parameter sets")?);
                return Ok(());
            }
        }
    }

    /// Whether the desktop has ended the capture; the last picture would be
    /// repeated forever.
    pub fn closed(&self) -> bool {
        self.screen.as_ref().is_some_and(Screen::closed)
    }

    /// The codec in use.
    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// The GStreamer encoder element in use.
    pub fn encoder_name(&self) -> &'static str {
        self.encoder.element(self.codec).unwrap()
    }

    /// Next encoded frame, or `None` if none arrived within `timeout`.
    /// Works on preallocated buffers unless the codec data changes.
    pub fn next(&mut self, timeout: Duration) -> Result<Option<&VideoFrame>> {
        if std::mem::take(&mut self.pending) {
            return Ok(Some(&self.frame));
        }
        let Some(sample) = self.pipeline.pull(timeout)? else {
            return Ok(None);
        };
        self.take(&sample)?;
        Ok(Some(&self.frame))
    }

    /// Make a sample the current frame.
    fn take(&mut self, sample: &gst::Sample) -> Result<()> {
        let buffer = sample.buffer().context("video sample without buffer")?;
        clean_au(
            self.codec,
            &buffer.map_readable()?,
            &mut self.sps,
            &mut self.frame.data,
        )?;
        self.frame.codec_data = None;
        if self.sets.update(self.codec, &self.frame.data) {
            let record = codec_data(self.codec, &self.sets.current);
            self.frame.codec_data = Some(record.context("invalid parameter sets")?);
        } else if self.sets.current.is_empty() {
            bail!("{} stream without parameter sets", self.codec.name());
        }
        self.frame.time = self
            .pipeline
            .clock_time(sample)
            .context("video frame without timestamp")?;
        self.frame.keyframe = is_keyframe(buffer);
        Ok(())
    }
}

fn is_keyframe(buffer: &gst::BufferRef) -> bool {
    !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT)
}

/// The parameter sets in use (4-byte lengths); encoders repeat the same ones
/// before every keyframe.
struct ParameterSets {
    current: Vec<u8>,
    found: Vec<u8>,
}

impl ParameterSets {
    fn new() -> Self {
        Self {
            current: Vec::with_capacity(1024),
            found: Vec::with_capacity(1024),
        }
    }

    /// Take over the parameter sets from an access unit (4-byte lengths);
    /// returns whether they are new.
    fn update(&mut self, codec: Codec, au: &[u8]) -> bool {
        self.found.clear();
        for nal in nal_units(au) {
            if codec.parameter_sets().contains(&codec.nal_type(nal[0])) {
                push_nal(&mut self.found, nal);
            }
        }
        let new = !self.found.is_empty() && self.found != self.current;
        if new {
            std::mem::swap(&mut self.found, &mut self.current);
        }
        new
    }
}

/// The last SPS and its fixed version (see [`h264`]): encoders repeat the
/// same one before every keyframe.
#[derive(Default)]
struct SpsCache {
    original: Vec<u8>,
    fixed: Option<Vec<u8>>,
}

impl SpsCache {
    /// The fixed SPS; `None` if it is fine as is.
    fn fix(&mut self, sps: &[u8]) -> Result<Option<&[u8]>> {
        if self.original != sps {
            self.fixed = h264::fix_sps(sps)?;
            self.original = sps.to_vec();
        }
        Ok(self.fixed.as_deref())
    }
}

/// NAL units of a well-formed access unit (4-byte lengths).
fn nal_units(au: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = au;
    std::iter::from_fn(move || {
        let n = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let nal = rest.get(4..4 + n)?;
        rest = &rest[4 + n..];
        Some(nal)
    })
}

/// Append a NAL unit with a 4-byte length.
fn push_nal(out: &mut Vec<u8>, nal: &[u8]) {
    out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
    out.extend_from_slice(nal);
}

/// Position of the next start code (00 00 01).
fn start_code(data: &[u8]) -> Option<usize> {
    data.windows(3).position(|w| w == [0, 0, 1])
}

/// NAL units of an Annex B byte stream (start codes).
fn annex_b_units(au: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = start_code(au).map(|i| &au[i + 3..]);
    std::iter::from_fn(move || {
        let data = rest?;
        let end = start_code(data);
        rest = end.map(|i| &data[i + 3..]);
        // zeros at the end are padding or belong to a 4-byte start code
        let mut nal = &data[..end.unwrap_or(data.len())];
        while let [head @ .., 0] = nal {
            nal = head;
        }
        Some(nal)
    })
}

/// Copy an access unit (start codes) to `out` with 4-byte lengths, without
/// access unit delimiters and with fixed H.264 SPS (see [`h264`]).
fn clean_au(codec: Codec, au: &[u8], sps: &mut SpsCache, out: &mut Vec<u8>) -> Result<()> {
    out.clear();
    if !matches!(au, [0, 0, 1, ..] | [0, 0, 0, 1, ..]) {
        bail!("encoded frame does not begin with a start code");
    }
    for nal in annex_b_units(au).filter(|n| !n.is_empty()) {
        let fixed = match codec {
            Codec::H264 if codec.nal_type(nal[0]) == h264::SPS => sps.fix(nal)?,
            _ => None,
        };
        if codec.nal_type(nal[0]) != codec.aud() {
            push_nal(out, fixed.unwrap_or(nal));
        }
    }
    if out.is_empty() {
        bail!("empty encoded frame");
    }
    Ok(())
}

/// Build the `avcC` or `hvcC` record from parameter sets (4-byte lengths).
fn codec_data(codec: Codec, sets: &[u8]) -> Result<Vec<u8>> {
    let of_type = |t: u8| -> Result<Vec<&[u8]>> {
        let nals: Vec<_> = nal_units(sets)
            .filter(|n| codec.nal_type(n[0]) == t)
            .collect();
        if nals.is_empty() || nals.len() > 31 {
            bail!("{} NAL units of type {t}", nals.len());
        }
        Ok(nals)
    };
    let add = |out: &mut Vec<u8>, nals: &[&[u8]]| -> Result<()> {
        for nal in nals {
            let len = u16::try_from(nal.len()).context("parameter set too long")?;
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(nal);
        }
        Ok(())
    };
    match codec {
        Codec::H264 => {
            let (sps, pps) = (of_type(h264::SPS)?, of_type(8)?);
            let [chroma, luma_depth, chroma_depth] = h264::format(sps[0])?;
            let profile = sps[0][1];
            // version; profile, constraints, level; 4-byte NAL lengths
            let mut out = vec![1, profile, sps[0][2], sps[0][3], 0xff];
            out.push(0xe0 | sps.len() as u8);
            add(&mut out, &sps)?;
            out.push(pps.len() as u8);
            add(&mut out, &pps)?;
            if ![66, 77, 88].contains(&profile) {
                // no SPS extensions
                out.extend([0xfc | chroma, 0xf8 | luma_depth, 0xf8 | chroma_depth, 0]);
            }
            Ok(out)
        }
        Codec::H265 => {
            let sps = of_type(33)?[0];
            let rbsp = h264::unescape(sps.get(2..).context("empty SPS")?);
            let mut r = h264::Bits {
                data: &rbsp,
                pos: 4, // sps_video_parameter_set_id
            };
            let sub_layers = r.u(3)? as u8; // sps_max_sub_layers_minus1
            let nesting = r.u(1)? as u8; // sps_temporal_id_nesting_flag
            if sub_layers > 0 {
                bail!("H.265 stream with temporal layers");
            }
            r.pos += 12 * 8; // profile, tier and level: copied below
            r.ue()?; // sps_seq_parameter_set_id
            let chroma = r.ue()? as u8;
            if chroma == 3 {
                r.u(1)?; // separate_colour_plane_flag
            }
            r.ue()?; // pic_width_in_luma_samples
            r.ue()?; // pic_height_in_luma_samples
            if r.u(1)? == 1 {
                for _ in 0..4 {
                    r.ue()?; // conformance window offsets
                }
            }
            let (luma_depth, chroma_depth) = (r.ue()? as u8, r.ue()? as u8);
            let mut out = vec![1];
            out.extend_from_slice(&rbsp[1..13]);
            // segmentation, parallelism: unknown
            out.extend([0xf0, 0, 0xfc]);
            out.extend([0xfc | chroma, 0xf8 | luma_depth, 0xf8 | chroma_depth]);
            // frame rate unknown; one layer, 4-byte NAL lengths
            out.extend([0, 0, 1 << 3 | nesting << 2 | 3]);
            out.push(codec.parameter_sets().len() as u8);
            for &t in codec.parameter_sets() {
                let nals = of_type(t)?;
                out.extend([t, 0, nals.len() as u8]);
                add(&mut out, &nals)?;
            }
            Ok(out)
        }
    }
}

/// Parameter set NAL units from an `avcC` (SPS, PPS) or `hvcC` record
/// (in record order, normally VPS, SPS, PPS). 4-byte NAL lengths required.
pub fn parameter_sets(codec: Codec, record: &[u8]) -> Result<Vec<&[u8]>> {
    let bad = || anyhow::anyhow!("truncated codec data");
    if record.first() != Some(&1) {
        bail!("unknown codec data version");
    }
    let mut reader = Reader {
        data: record,
        pos: 0,
    };
    let mut sets = Vec::new();
    match codec {
        Codec::H264 => {
            if record.get(4).ok_or_else(bad)? & 3 != 3 {
                bail!("NAL length size is not 4 bytes");
            }
            reader.pos = 5;
            for mask in [0x1f, 0xff] {
                let count = reader.u8()? & mask;
                for _ in 0..count {
                    let len = reader.u16()?;
                    sets.push(reader.bytes(len)?);
                }
            }
        }
        Codec::H265 => {
            if record.get(21).ok_or_else(bad)? & 3 != 3 {
                bail!("NAL length size is not 4 bytes");
            }
            reader.pos = 22;
            for _ in 0..reader.u8()? {
                reader.u8()?; // completeness flag and NAL unit type
                for _ in 0..reader.u16()? {
                    let len = reader.u16()?;
                    sets.push(reader.bytes(len)?);
                }
            }
        }
    }
    Ok(sets)
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let b = self
            .data
            .get(self.pos..self.pos + n)
            .context("truncated codec data")?;
        self.pos += n;
        Ok(b)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Result<usize> {
        Ok(u16::from_be_bytes(self.bytes(2)?.try_into().unwrap()) as usize)
    }
}

/// Write a frame as Annex B byte stream (start codes; parameter sets before
/// keyframes), for a playable `.h264`/`.h265` file.
pub fn write_annex_b(w: &mut impl Write, codec_data: &[u8], frame: &VideoFrame) -> Result<()> {
    const START: [u8; 4] = [0, 0, 0, 1];
    if frame.keyframe {
        for ps in parameter_sets(frame.codec, codec_data)? {
            w.write_all(&START)?;
            w.write_all(ps)?;
        }
    }
    for nal in nal_units(&frame.data) {
        w.write_all(&START)?;
        w.write_all(nal)?;
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::media::missing;
    use std::sync::{Mutex, MutexGuard};

    /// One test at a time with hardware encoders: GeForce cards allow only a
    /// few encoding sessions.
    fn hardware_encoder() -> MutexGuard<'static, ()> {
        static HARDWARE: Mutex<()> = Mutex::new(());
        HARDWARE.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn au(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter()
            .flat_map(|n| {
                (n.len() as u32)
                    .to_be_bytes()
                    .into_iter()
                    .chain(n.iter().copied())
            })
            .collect()
    }

    /// The same as byte stream, with both kinds of start codes.
    fn byte_stream(nals: &[&[u8]]) -> Vec<u8> {
        let codes: [&[u8]; 2] = [&[0, 0, 0, 1], &[0, 0, 1]];
        nals.iter()
            .zip(codes.iter().cycle())
            .flat_map(|(n, code)| [code, *n].concat())
            .collect()
    }

    fn cleaned(codec: Codec, au: &[u8]) -> Result<Vec<u8>> {
        let mut out = vec![0xee; 3]; // left over from the last frame
        clean_au(codec, au, &mut SpsCache::default(), &mut out)?;
        Ok(out)
    }

    #[test]
    fn strip_aud_removes_delimiters_only() {
        let input = byte_stream(&[&[0x09, 0xf0], &[0x68, 1, 2], &[0x65, 3, 0, 0, 3, 1]]);
        let expected = au(&[&[0x68, 1, 2], &[0x65, 3, 0, 0, 3, 1]]);
        assert_eq!(cleaned(Codec::H264, &input).unwrap(), expected);
        let padded = [input, vec![0; 5]].concat();
        assert_eq!(cleaned(Codec::H264, &padded).unwrap(), expected);
    }

    #[test]
    fn rejects_frames_without_start_code() {
        assert!(cleaned(Codec::H264, &au(&[&[0x65, 1]])).is_err());
        assert!(cleaned(Codec::H264, &[]).is_err());
        assert!(cleaned(Codec::H264, &[0, 0, 1]).is_err());
    }

    #[test]
    fn parameter_sets_are_new_once() {
        let mut sets = ParameterSets::new();
        let key = au(&[&[0x67, 1], &[0x68, 2], &[0x65, 3]]);
        assert!(!sets.update(Codec::H264, &au(&[&[0x41, 3]])));
        assert!(sets.update(Codec::H264, &key));
        assert_eq!(sets.current, au(&[&[0x67, 1], &[0x68, 2]]));
        assert!(!sets.update(Codec::H264, &au(&[&[0x41, 3]])));
        assert!(!sets.update(Codec::H264, &key));
        assert!(sets.update(Codec::H264, &au(&[&[0x67, 9], &[0x68, 2], &[0x65, 3]])));
    }

    #[test]
    fn avcc_parameter_sets() {
        let avcc = [
            1, 0x64, 0, 0x28, 0xff, 0xe1, 0, 3, 0x67, 0xaa, 0xbb, 1, 0, 2, 0x68, 0xcc,
        ];
        assert_eq!(
            parameter_sets(Codec::H264, &avcc).unwrap(),
            vec![&[0x67, 0xaa, 0xbb][..], &[0x68, 0xcc][..]]
        );
        assert!(parameter_sets(Codec::H264, &avcc[..10]).is_err());
        let mut two_byte_lengths = avcc;
        two_byte_lengths[4] = 0xfd;
        assert!(parameter_sets(Codec::H264, &two_byte_lengths).is_err());
    }

    /// SPS with `pic_struct_present_flag` set (see `h264` tests) and the
    /// same SPS fixed.
    fn sps_pair() -> (Vec<u8>, Vec<u8>) {
        let sps: Vec<u8> = (0..64)
            .step_by(2)
            .map(|i| {
                u8::from_str_radix(
                    &"27640028ac72201e0089f97ff0001000110000030001000003003c9da08042e0"[i..i + 2],
                    16,
                )
                .unwrap()
            })
            .collect();
        let fixed = h264::fix_sps(&sps).unwrap().unwrap();
        (sps, fixed)
    }

    #[test]
    fn clean_au_fixes_sps() {
        let (sps, fixed) = sps_pair();
        let input = byte_stream(&[&sps, &[0x28, 0xee], &[0x65, 1, 2]]);
        let expected = au(&[&fixed, &[0x28, 0xee], &[0x65, 1, 2]]);
        let (mut cache, mut out) = (SpsCache::default(), Vec::new());
        for _ in 0..2 {
            clean_au(Codec::H264, &input, &mut cache, &mut out).unwrap();
            assert_eq!(out, expected);
        }
        // another SPS, fine as is, must not get the cached fix
        let input = byte_stream(&[&fixed, &[0x65, 1, 2]]);
        clean_au(Codec::H264, &input, &mut cache, &mut out).unwrap();
        assert_eq!(out, au(&[&fixed, &[0x65, 1, 2]]));
    }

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
        let before = crate::media::recycle::allocated();
        std::thread::sleep(Duration::from_secs(2));
        frames(90);
        let after = crate::media::recycle::allocated();
        assert_eq!(before, after, "{wanted}");
    }

    #[test]
    fn codec_data_records() {
        let (_, sps) = sps_pair();
        let mut avcc = vec![1, 0x64, 0, 0x28, 0xff, 0xe1];
        avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&sps);
        avcc.extend_from_slice(&[1, 0, 2, 0x28, 0xee, 0xfd, 0xf8, 0xf8, 0]);
        let sets = au(&[&sps, &[0x28, 0xee]]);
        assert_eq!(codec_data(Codec::H264, &sets).unwrap(), avcc);
        assert!(codec_data(Codec::H264, &au(&[&sps])).is_err(), "no PPS");

        let hvcc = hvcc();
        let sets = au(&parameter_sets(Codec::H265, &hvcc).unwrap());
        assert_eq!(codec_data(Codec::H265, &sets).unwrap(), hvcc);
    }

    /// The records are the same as those of GStreamer's parsers.
    #[test]
    fn codec_data_like_gstreamer() {
        check_codec_data(&[
            (Codec::H264, Encoder::X264, "h264parse"),
            (Codec::H264, Encoder::Openh264, "h264parse"),
            (Codec::H264, Encoder::Nvenc, "h264parse"),
            (Codec::H265, Encoder::Nvenc, "h265parse"),
            #[cfg(target_os = "linux")]
            (Codec::H264, Encoder::Va, "h264parse"),
            #[cfg(target_os = "linux")]
            (Codec::H265, Encoder::Va, "h265parse"),
            #[cfg(windows)]
            (Codec::H264, Encoder::Qsv, "h264parse"),
            #[cfg(windows)]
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

    // from h265parse after nvcudah265enc (640x360): VPS 23, SPS 49, PPS 9 bytes
    const HVCC: &str = "0104080000009c08000000003ff000fcfffafa00000f03200001001740010c01ffff\
        0408000003009c0800000300003f97024021000100314201010408000003009c0800000300003f9000a0\
        40303e196cb2e94842322ffc602d418181810000030001000003001e0822000100094401c093318300cc90";

    pub fn hvcc() -> Vec<u8> {
        (0..HVCC.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&HVCC[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn hvcc_parameter_sets() {
        let hvcc = hvcc();
        let sets = parameter_sets(Codec::H265, &hvcc).unwrap();
        let types: Vec<_> = sets.iter().map(|s| Codec::H265.nal_type(s[0])).collect();
        assert_eq!(types, [32, 33, 34]);
        assert_eq!(
            sets.iter().map(|s| s.len()).collect::<Vec<_>>(),
            [23, 49, 9]
        );
        assert!(parameter_sets(Codec::H265, &hvcc[..hvcc.len() - 1]).is_err());
    }

    #[test]
    fn strip_aud_h265() {
        // AUD is type 35: header byte 0x46
        let input = byte_stream(&[&[0x46, 0x01, 0x50], &[0x26, 0x01, 0xaa]]);
        assert_eq!(
            cleaned(Codec::H265, &input).unwrap(),
            au(&[&[0x26, 0x01, 0xaa]])
        );
    }

    #[test]
    fn candidates() {
        #[cfg(target_os = "linux")]
        const HARDWARE: &[Encoder] = &[Encoder::Nvenc, Encoder::Va];
        #[cfg(windows)]
        const HARDWARE: &[Encoder] = &[Encoder::Nvenc, Encoder::Qsv, Encoder::Mf];
        let with = |codec| move |&e| (codec, e);
        let cfg = |codec, encoder| VideoConfig {
            codec,
            encoder,
            ..Default::default()
        };
        let auto = cfg(CodecChoice::Auto, Encoder::Auto).candidates().unwrap();
        let expected: Vec<_> = (HARDWARE.iter().map(with(Codec::H265)))
            .chain(HARDWARE.iter().map(with(Codec::H264)))
            .chain([
                (Codec::H264, Encoder::X264),
                (Codec::H264, Encoder::Openh264),
            ])
            .collect();
        assert_eq!(auto, expected);
        assert_eq!(
            cfg(CodecChoice::Auto, Encoder::X264).candidates().unwrap(),
            [(Codec::H264, Encoder::X264)]
        );
        assert!(cfg(CodecChoice::H265, Encoder::X264).candidates().is_err());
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
        let pipeline = cfg.pipeline(&route, true, Codec::H264, Encoder::X264);
        let mut s = VideoStream::try_start(&cfg, &pipeline, Codec::H264, Encoder::X264).unwrap();
        // scaling gets a buffer pool
        let repeat = s.pipeline.pipeline.by_name(REPEAT).unwrap();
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
            (1400..1600).contains(&span.as_millis()),
            "45 frames at 30 fps, got {span:?}"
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
            (1900..2050).contains(&span.as_millis()),
            "59 frames at 30 fps, got {span:?}"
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

    #[test]
    fn x264_test_pattern() {
        check_stream(Codec::H264, Encoder::X264);
    }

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

    #[cfg(windows)]
    #[test]
    fn qsv_h264_test_pattern() {
        check_stream(Codec::H264, Encoder::Qsv);
    }

    #[cfg(windows)]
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
