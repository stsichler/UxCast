//! Screen capture and H.264 encoding.
//!
//! Output: one access unit per frame in AVCC form (4-byte big-endian length
//! before each NAL unit), as the AirPlay mirroring stream carries it, plus the
//! `avcC` record (SPS/PPS) for the codec packet. Access unit delimiters are
//! removed; UxPlay does not expect them.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use gstreamer as gst;

use super::{Pipeline, element_exists};

const NAL_AUD: u8 = 9;
/// Time the encoder gets to deliver its first frame before it counts as broken.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum VideoSource {
    /// X11 screen ($DISPLAY)
    X11,
    /// Moving test pattern
    Test,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Encoder {
    /// First one that works: nvenc, x264, openh264
    Auto,
    /// NVIDIA NVENC (nvcudah264enc)
    Nvenc,
    /// x264 (software)
    X264,
    /// OpenH264 (software, baseline profile)
    Openh264,
}

impl Encoder {
    const CANDIDATES: [Encoder; 3] = [Encoder::Nvenc, Encoder::X264, Encoder::Openh264];

    pub fn element(self) -> &'static str {
        match self {
            Encoder::Auto => "auto",
            Encoder::Nvenc => "nvcudah264enc",
            Encoder::X264 => "x264enc",
            Encoder::Openh264 => "openh264enc",
        }
    }

    fn pipeline_part(self, cfg: &VideoConfig) -> String {
        let gop = cfg.keyframe_interval.max(1);
        let kbps = cfg.bitrate_kbps;
        match self {
            Encoder::Nvenc => format!(
                "nvcudah264enc preset=p4 tune=ultra-low-latency rate-control=cbr \
                 zero-reorder-delay=true b-frames=0 aud=false bitrate={kbps} gop-size={gop} ! video/x-h264,profile=high"
            ),
            Encoder::X264 => format!(
                "x264enc tune=zerolatency speed-preset=veryfast bframes=0 aud=false \
                 bitrate={kbps} key-int-max={gop} ! video/x-h264,profile=high"
            ),
            Encoder::Openh264 => format!(
                "openh264enc usage-type=screen rate-control=bitrate complexity=low \
                 bitrate={} gop-size={gop}",
                u64::from(kbps) * 1000
            ),
            Encoder::Auto => unreachable!("auto is resolved before"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct VideoConfig {
    pub source: VideoSource,
    pub encoder: Encoder,
    /// Output size; the picture is scaled to fit, with borders if needed.
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Frames from one keyframe to the next.
    pub keyframe_interval: u32,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            source: VideoSource::X11,
            encoder: Encoder::Auto,
            width: 1920,
            height: 1080,
            fps: 30,
            bitrate_kbps: 6000,
            keyframe_interval: 60,
        }
    }
}

impl VideoConfig {
    fn pipeline(&self, encoder: Encoder) -> String {
        let (w, h, fps) = (self.width, self.height, self.fps);
        let src = match self.source {
            VideoSource::X11 => {
                format!(
                    "ximagesrc use-damage=false show-pointer=true ! video/x-raw,framerate={fps}/1"
                )
            }
            VideoSource::Test => format!(
                "videotestsrc is-live=true pattern=ball ! video/x-raw,width={w},height={h},framerate={fps}/1"
            ),
        };
        // the leaky queue drops raw frames when the encoder falls behind;
        // encoded frames are never dropped (that would break the stream)
        format!(
            "{src} ! queue leaky=downstream max-size-buffers=2 max-size-bytes=0 max-size-time=0 \
             ! videoscale add-borders=true ! videoconvert n-threads=0 \
             ! video/x-raw,width={w},height={h},pixel-aspect-ratio=1/1 \
             ! {} ! h264parse ! video/x-h264,stream-format=avc,alignment=au \
             ! appsink name=sink sync=false max-buffers=8 drop=false",
            encoder.pipeline_part(self)
        )
    }
}

#[derive(Clone, Debug)]
pub struct VideoFrame {
    /// One access unit: NAL units, each preceded by its 4-byte big-endian length.
    pub data: Vec<u8>,
    /// Capture time (CLOCK_MONOTONIC, see [`super::now`]).
    pub time: Duration,
    pub keyframe: bool,
    /// `avcC` record; set on the first frame and whenever it changes.
    pub codec_data: Option<Vec<u8>>,
}

#[cfg(test)]
impl VideoFrame {
    /// NAL unit types in this access unit.
    pub fn nal_types(&self) -> Vec<u8> {
        nal_units(&self.data).map(|n| n[0] & 0x1f).collect()
    }
}

pub struct VideoStream {
    pipeline: Pipeline,
    encoder: Encoder,
    codec_data: Option<Vec<u8>>,
    pending: Option<VideoFrame>,
}

impl VideoStream {
    /// Start capturing. With [`Encoder::Auto`] the first encoder that delivers
    /// a frame is used.
    pub fn start(cfg: &VideoConfig) -> Result<Self> {
        super::init()?;
        let candidates: Vec<Encoder> = match cfg.encoder {
            Encoder::Auto => Encoder::CANDIDATES
                .into_iter()
                .filter(|e| element_exists(e.element()))
                .collect(),
            e => vec![e],
        };
        if candidates.is_empty() {
            bail!("no H.264 encoder found (nvcudah264enc, x264enc, openh264enc)");
        }
        let mut error = None;
        for encoder in candidates {
            match Self::try_start(cfg, encoder) {
                Ok(s) => return Ok(s),
                Err(e) if cfg.encoder == Encoder::Auto => {
                    eprintln!(
                        "warning: encoder {} does not work: {e:#}",
                        encoder.element()
                    );
                    error = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(error.expect("at least one candidate"))
    }

    fn try_start(cfg: &VideoConfig, encoder: Encoder) -> Result<Self> {
        if !element_exists(encoder.element()) {
            bail!("GStreamer element {} not found", encoder.element());
        }
        let pipeline = Pipeline::start(&cfg.pipeline(encoder))?;
        let mut s = Self {
            pipeline,
            encoder,
            codec_data: None,
            pending: None,
        };
        let first = s
            .next(FIRST_FRAME_TIMEOUT)?
            .context("no video frame within 5 s")?;
        s.pending = Some(first);
        Ok(s)
    }

    /// The encoder in use.
    pub fn encoder(&self) -> Encoder {
        self.encoder
    }

    /// Next encoded frame, or `None` if none arrived within `timeout`.
    pub fn next(&mut self, timeout: Duration) -> Result<Option<VideoFrame>> {
        if let Some(f) = self.pending.take() {
            return Ok(Some(f));
        }
        let Some(sample) = self.pipeline.pull(timeout)? else {
            return Ok(None);
        };
        let caps_codec_data = sample
            .caps()
            .and_then(|c| c.structure(0))
            .and_then(|s| s.get::<gst::Buffer>("codec_data").ok())
            .map(|b| b.map_readable().map(|m| m.to_vec()))
            .transpose()?;
        let mut codec_data = None;
        if let Some(cd) = caps_codec_data
            && self.codec_data.as_ref() != Some(&cd)
        {
            parameter_sets(&cd).context("invalid avcC record")?;
            self.codec_data = Some(cd.clone());
            codec_data = Some(cd);
        }
        if self.codec_data.is_none() {
            bail!("H.264 stream without codec data");
        }
        let buffer = sample.buffer().context("video sample without buffer")?;
        let data = strip_aud(&buffer.map_readable()?)?;
        let time = self
            .pipeline
            .clock_time(&sample)
            .context("video frame without timestamp")?;
        let keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
        Ok(Some(VideoFrame {
            data,
            time,
            keyframe,
            codec_data,
        }))
    }
}

/// NAL units of a well-formed AVCC access unit.
fn nal_units(au: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = au;
    std::iter::from_fn(move || {
        let n = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let nal = rest.get(4..4 + n)?;
        rest = &rest[4 + n..];
        Some(nal)
    })
}

/// Check an AVCC access unit and drop access unit delimiters.
fn strip_aud(au: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(au.len());
    let mut rest = au;
    while !rest.is_empty() {
        let Some(len) = rest.get(..4) else {
            bail!("truncated NAL length")
        };
        let n = u32::from_be_bytes(len.try_into().unwrap()) as usize;
        let Some(nal) = rest.get(4..4 + n).filter(|n| !n.is_empty()) else {
            bail!("bad NAL unit length {n}");
        };
        if nal[0] & 0x1f != NAL_AUD {
            out.extend_from_slice(&rest[..4 + n]);
        }
        rest = &rest[4 + n..];
    }
    Ok(out)
}

/// SPS and PPS NAL units from an `avcC` record (4-byte NAL lengths required).
pub fn parameter_sets(avcc: &[u8]) -> Result<Vec<&[u8]>> {
    let bad = || anyhow::anyhow!("truncated avcC record");
    if avcc.first() != Some(&1) {
        bail!("unknown avcC version");
    }
    if avcc.get(4).ok_or_else(bad)? & 3 != 3 {
        bail!("NAL length size is not 4 bytes");
    }
    let mut sets = Vec::new();
    let mut pos = 5;
    for mask in [0x1f, 0xff] {
        let count = avcc.get(pos).ok_or_else(bad)? & mask;
        pos += 1;
        for _ in 0..count {
            let len =
                u16::from_be_bytes(avcc.get(pos..pos + 2).ok_or_else(bad)?.try_into().unwrap())
                    as usize;
            sets.push(avcc.get(pos + 2..pos + 2 + len).ok_or_else(bad)?);
            pos += 2 + len;
        }
    }
    Ok(sets)
}

/// Annex B byte stream of a frame (start codes; SPS/PPS before keyframes),
/// for writing a playable `.h264` file.
pub fn annex_b(avcc: &[u8], frame: &VideoFrame) -> Result<Vec<u8>> {
    const START: [u8; 4] = [0, 0, 0, 1];
    let mut out = Vec::with_capacity(frame.data.len() + 64);
    if frame.keyframe {
        for ps in parameter_sets(avcc)? {
            out.extend_from_slice(&START);
            out.extend_from_slice(ps);
        }
    }
    for nal in nal_units(&frame.data) {
        out.extend_from_slice(&START);
        out.extend_from_slice(nal);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn strip_aud_removes_delimiters_only() {
        let input = au(&[&[0x09, 0xf0], &[0x67, 1, 2], &[0x65, 3, 4, 5]]);
        assert_eq!(
            strip_aud(&input).unwrap(),
            au(&[&[0x67, 1, 2], &[0x65, 3, 4, 5]])
        );
    }

    #[test]
    fn strip_aud_rejects_bad_lengths() {
        assert!(strip_aud(&[0, 0, 0, 5, 0x65, 1]).is_err());
        assert!(strip_aud(&[0, 0, 0]).is_err());
        assert!(strip_aud(&[0, 0, 0, 0]).is_err());
    }

    #[test]
    fn avcc_parameter_sets() {
        let avcc = [
            1, 0x64, 0, 0x28, 0xff, 0xe1, 0, 3, 0x67, 0xaa, 0xbb, 1, 0, 2, 0x68, 0xcc,
        ];
        assert_eq!(
            parameter_sets(&avcc).unwrap(),
            vec![&[0x67, 0xaa, 0xbb][..], &[0x68, 0xcc][..]]
        );
        assert!(parameter_sets(&avcc[..10]).is_err());
        let mut two_byte_lengths = avcc;
        two_byte_lengths[4] = 0xfd;
        assert!(parameter_sets(&two_byte_lengths).is_err());
    }

    fn check_stream(encoder: Encoder) {
        let cfg = VideoConfig {
            source: VideoSource::Test,
            encoder,
            width: 640,
            height: 360,
            fps: 30,
            bitrate_kbps: 1000,
            keyframe_interval: 15,
        };
        let mut s = VideoStream::start(&cfg).unwrap();
        let mut frames = Vec::new();
        while frames.len() < 60 {
            frames.push(
                s.next(Duration::from_secs(2))
                    .unwrap()
                    .expect("frame within 2 s"),
            );
        }
        assert!(frames[0].keyframe && frames[0].codec_data.is_some());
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
        assert_eq!(keys, [0, 15, 30, 45], "keyframe every 15 frames");
        for f in &frames {
            let types = f.nal_types();
            assert!(!types.contains(&NAL_AUD));
            let slice = if f.keyframe { 5 } else { 1 };
            assert!(types.contains(&slice), "{types:?}");
        }
    }

    #[test]
    fn x264_test_pattern() {
        check_stream(Encoder::X264);
    }

    #[test]
    fn nvenc_test_pattern() {
        super::super::init().unwrap();
        if !element_exists("nvcudah264enc") {
            eprintln!("nvcudah264enc not available, skipped");
            return;
        }
        check_stream(Encoder::Nvenc);
    }

    #[test]
    fn openh264_test_pattern() {
        check_stream(Encoder::Openh264);
    }
}
