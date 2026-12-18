//! Screen capture and H.264/H.265 encoding.
//!
//! Output: one access unit per frame with a 4-byte big-endian length before
//! each NAL unit, as the AirPlay mirroring stream carries it, plus the
//! `avcC`/`hvcC` record (parameter sets) for the codec packet. Access unit
//! delimiters are removed; UxPlay does not expect them.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use gstreamer as gst;

use super::h264;
use super::portal::{self, ScreenCast};
use super::{Pipeline, element_exists};

/// Time the encoder gets to deliver its first frame before it counts as broken.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum VideoSource {
    /// The screen: Wayland in a Wayland session, else X11
    Screen,
    /// X11 screen ($DISPLAY)
    X11,
    /// Wayland screen via the desktop's ScreenCast portal (PipeWire)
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

    fn parser(self) -> &'static str {
        match self {
            Codec::H264 => "h264parse ! video/x-h264,stream-format=avc,alignment=au",
            Codec::H265 => "h265parse ! video/x-h265,stream-format=hvc1,alignment=au",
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
    /// First one that works: nvenc, va, x264, openh264
    Auto,
    /// NVIDIA NVENC (nvcudah264enc, nvcudah265enc)
    Nvenc,
    /// VA-API, e.g. Intel or AMD graphics (vah264enc, vah265enc)
    Va,
    /// x264 (software, H.264 only)
    X264,
    /// OpenH264 (software, H.264 only, baseline profile)
    Openh264,
}

impl Encoder {
    const CANDIDATES: [Encoder; 4] = [
        Encoder::Nvenc,
        Encoder::Va,
        Encoder::X264,
        Encoder::Openh264,
    ];

    pub fn is_hardware(self) -> bool {
        matches!(self, Encoder::Nvenc | Encoder::Va)
    }

    /// GStreamer element for a codec; `None` if this encoder cannot do it.
    pub fn element(self, codec: Codec) -> Option<&'static str> {
        Some(match (self, codec) {
            (Encoder::Nvenc, Codec::H264) => "nvcudah264enc",
            (Encoder::Nvenc, Codec::H265) => "nvcudah265enc",
            (Encoder::Va, Codec::H264) => "vah264enc",
            (Encoder::Va, Codec::H265) => "vah265enc",
            (Encoder::X264, Codec::H264) => "x264enc",
            (Encoder::Openh264, Codec::H264) => "openh264enc",
            _ => return None,
        })
    }

    /// Raw input format: 8-bit 4:2:0 for the hardware encoders; otherwise
    /// they may pick a 10-bit 4:4:4 profile that receivers cannot decode.
    fn input_caps(self) -> &'static str {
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
        let profile = match codec {
            Codec::H264 => "video/x-h264,profile=high",
            Codec::H265 => "video/x-h265,profile=main",
        };
        match self {
            Encoder::Nvenc => format!(
                "{element} preset=p4 tune=ultra-low-latency rate-control=cbr \
                 zero-reorder-delay=true b-frames=0 aud=false bitrate={kbps} gop-size={gop} ! {profile}"
            ),
            Encoder::Va => format!(
                "{element} rate-control=cbr target-usage=7 b-frames=0 ref-frames=1 aud=false \
                 bitrate={kbps} key-int-max={gop} ! {profile}"
            ),
            Encoder::X264 => format!(
                "x264enc tune=zerolatency speed-preset=veryfast bframes=0 aud=false \
                 bitrate={kbps} key-int-max={gop} ! {profile}"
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
    pub codec: CodecChoice,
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
            source: VideoSource::Screen,
            codec: CodecChoice::Auto,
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
    /// Source part of the pipeline. A Wayland screen cast must stay open
    /// while the pipeline runs.
    fn source(&self) -> Result<(String, Option<ScreenCast>)> {
        let (w, h, fps) = (self.width, self.height, self.fps);
        let source = match self.source {
            VideoSource::Screen if portal::is_wayland_session() => VideoSource::Wayland,
            VideoSource::Screen => VideoSource::X11,
            s => s,
        };
        Ok(match source {
            VideoSource::X11 => (
                format!(
                    "ximagesrc use-damage=false show-pointer=true ! video/x-raw,framerate={fps}/1"
                ),
                None,
            ),
            VideoSource::Wayland => {
                let cast = ScreenCast::open()?;
                (cast.source(fps), Some(cast))
            }
            VideoSource::Test => (
                format!(
                    "videotestsrc is-live=true pattern=ball ! video/x-raw,width={w},height={h},framerate={fps}/1"
                ),
                None,
            ),
            VideoSource::Screen => unreachable!(),
        })
    }

    /// `repeat`: the source sends frames only on changes; repeat the last one
    /// to keep the frame rate.
    fn pipeline(&self, src: &str, repeat: bool, codec: Codec, encoder: Encoder) -> String {
        // after scaling: holds a small copy instead of the source's buffer
        let repeat = if repeat {
            format!(
                "! imagefreeze is-live=true allow-replace=true ! video/x-raw,framerate={}/1 ",
                self.fps
            )
        } else {
            String::new()
        };
        // the leaky queue drops raw frames when the encoder falls behind;
        // encoded frames are never dropped (that would break the stream)
        format!(
            "{src} ! queue leaky=downstream max-size-buffers=2 max-size-bytes=0 max-size-time=0 \
             ! {} {repeat}! {} ! {} ! appsink name=sink sync=false max-buffers=8 drop=false",
            scale(self.width, self.height, encoder.input_caps()),
            encoder.pipeline_part(codec, self),
            codec.parser()
        )
    }

    /// Codec and encoder pairs to try, best first.
    fn candidates(&self) -> Result<Vec<(Codec, Encoder)>> {
        let encoders: &[Encoder] = match self.encoder {
            Encoder::Auto => &Encoder::CANDIDATES,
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

/// Scale to the output size without distortion: black bars fill the rest
/// (left/right or top/bottom). Needs a correct pixel aspect ratio upstream.
fn scale(width: u32, height: u32, extra_caps: &str) -> String {
    format!(
        "videoscale add-borders=true ! videoconvert n-threads=0 \
         ! video/x-raw,width={width},height={height},pixel-aspect-ratio=1/1{extra_caps}"
    )
}

#[derive(Clone, Debug)]
pub struct VideoFrame {
    pub codec: Codec,
    /// One access unit: NAL units, each preceded by its 4-byte big-endian length.
    pub data: Vec<u8>,
    /// Capture time (CLOCK_MONOTONIC, see [`crate::clock::now`]).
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
    /// Wayland screen cast; dropped after the pipeline.
    _cast: Option<ScreenCast>,
    codec: Codec,
    encoder: Encoder,
    codec_data: Option<Vec<u8>>,
    pending: Option<VideoFrame>,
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
        if candidates.is_empty() {
            let names: Vec<_> = all.iter().map(|(c, e)| e.element(*c).unwrap()).collect();
            bail!("no video encoder found (GStreamer: {})", names.join(", "));
        }
        let (src, mut cast) = cfg.source()?;
        let several = candidates.len() > 1;
        let mut error = None;
        for (codec, encoder) in candidates {
            let pipeline = cfg.pipeline(&src, cast.is_some(), codec, encoder);
            match Self::try_start(&pipeline, codec, encoder) {
                Ok(mut s) => {
                    s._cast = cast.take();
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

    fn try_start(description: &str, codec: Codec, encoder: Encoder) -> Result<Self> {
        let pipeline = Pipeline::start(description)?;
        let mut s = Self {
            pipeline,
            _cast: None,
            codec,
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

    /// The codec in use.
    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// The GStreamer encoder element in use.
    pub fn encoder_name(&self) -> &'static str {
        self.encoder.element(self.codec).unwrap()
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
        let caps_codec_data = caps_codec_data
            .map(|cd| fix_codec_data(self.codec, cd))
            .transpose()
            .context("invalid codec data")?;
        let mut codec_data = None;
        if let Some(cd) = caps_codec_data
            && self.codec_data.as_ref() != Some(&cd)
        {
            parameter_sets(self.codec, &cd).context("invalid codec data")?;
            self.codec_data = Some(cd.clone());
            codec_data = Some(cd);
        }
        if self.codec_data.is_none() {
            bail!("{} stream without codec data", self.codec.name());
        }
        let buffer = sample.buffer().context("video sample without buffer")?;
        let data = clean_au(self.codec, &buffer.map_readable()?)?;
        let time = self
            .pipeline
            .clock_time(&sample)
            .context("video frame without timestamp")?;
        let keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
        Ok(Some(VideoFrame {
            codec: self.codec,
            data,
            time,
            keyframe,
            codec_data,
        }))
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

/// Check an access unit (4-byte lengths), drop access unit delimiters and
/// fix H.264 SPS (see [`h264`]).
fn clean_au(codec: Codec, au: &[u8]) -> Result<Vec<u8>> {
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
        let fixed = match codec {
            Codec::H264 if codec.nal_type(nal[0]) == h264::SPS => h264::fix_sps(nal)?,
            _ => None,
        };
        if let Some(sps) = fixed {
            out.extend_from_slice(&(sps.len() as u32).to_be_bytes());
            out.extend_from_slice(&sps);
        } else if codec.nal_type(nal[0]) != codec.aud() {
            out.extend_from_slice(&rest[..4 + n]);
        }
        rest = &rest[4 + n..];
    }
    Ok(out)
}

/// The `avcC` record with each SPS fixed (see [`h264`]); other records as is.
fn fix_codec_data(codec: Codec, record: Vec<u8>) -> Result<Vec<u8>> {
    if codec != Codec::H264 {
        return Ok(record);
    }
    parameter_sets(codec, &record)?; // checks the layout
    let mut reader = Reader {
        data: &record,
        pos: 5,
    };
    let count_byte = reader.u8()?;
    let mut out = record[..6].to_vec();
    for _ in 0..count_byte & 0x1f {
        let len = reader.u16()?;
        let sps = reader.bytes(len)?;
        let sps = h264::fix_sps(sps)?.unwrap_or_else(|| sps.to_vec());
        let len = u16::try_from(sps.len()).context("SPS too long")?;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&sps);
    }
    out.extend_from_slice(&record[reader.pos..]);
    Ok(out)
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

/// Annex B byte stream of a frame (start codes; parameter sets before
/// keyframes), for writing a playable `.h264`/`.h265` file.
pub fn annex_b(codec_data: &[u8], frame: &VideoFrame) -> Result<Vec<u8>> {
    const START: [u8; 4] = [0, 0, 0, 1];
    let mut out = Vec::with_capacity(frame.data.len() + 64);
    if frame.keyframe {
        for ps in parameter_sets(frame.codec, codec_data)? {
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
pub mod tests {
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
        let input = au(&[&[0x09, 0xf0], &[0x68, 1, 2], &[0x65, 3, 4, 5]]);
        assert_eq!(
            clean_au(Codec::H264, &input).unwrap(),
            au(&[&[0x68, 1, 2], &[0x65, 3, 4, 5]])
        );
    }

    #[test]
    fn strip_aud_rejects_bad_lengths() {
        assert!(clean_au(Codec::H264, &[0, 0, 0, 5, 0x65, 1]).is_err());
        assert!(clean_au(Codec::H264, &[0, 0, 0]).is_err());
        assert!(clean_au(Codec::H264, &[0, 0, 0, 0]).is_err());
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
        let input = au(&[&sps, &[0x28, 0xee], &[0x65, 1, 2]]);
        assert_eq!(
            clean_au(Codec::H264, &input).unwrap(),
            au(&[&fixed, &[0x28, 0xee], &[0x65, 1, 2]])
        );
    }

    #[test]
    fn avcc_sps_fixed() {
        let (sps, fixed) = sps_pair();
        let record = |sps: &[u8]| {
            let mut r = vec![1, 0x64, 0, 0x28, 0xff, 0xe1];
            r.extend_from_slice(&(sps.len() as u16).to_be_bytes());
            r.extend_from_slice(sps);
            r.extend_from_slice(&[1, 0, 2, 0x28, 0xee, 0xfd, 0xf8, 0xf8, 0]);
            r
        };
        assert_eq!(
            fix_codec_data(Codec::H264, record(&sps)).unwrap(),
            record(&fixed)
        );
        let hvcc = hvcc();
        assert_eq!(fix_codec_data(Codec::H265, hvcc.clone()).unwrap(), hvcc);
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
        let input = au(&[&[0x46, 0x01, 0x50], &[0x26, 0x01, 0xaa]]);
        assert_eq!(
            clean_au(Codec::H265, &input).unwrap(),
            au(&[&[0x26, 0x01, 0xaa]])
        );
    }

    #[test]
    fn candidates() {
        let cfg = |codec, encoder| VideoConfig {
            codec,
            encoder,
            ..Default::default()
        };
        let auto = cfg(CodecChoice::Auto, Encoder::Auto).candidates().unwrap();
        assert_eq!(
            auto,
            [
                (Codec::H265, Encoder::Nvenc),
                (Codec::H265, Encoder::Va),
                (Codec::H264, Encoder::Nvenc),
                (Codec::H264, Encoder::Va),
                (Codec::H264, Encoder::X264),
                (Codec::H264, Encoder::Openh264),
            ]
        );
        assert_eq!(
            cfg(CodecChoice::Auto, Encoder::X264).candidates().unwrap(),
            [(Codec::H264, Encoder::X264)]
        );
        assert!(cfg(CodecChoice::H265, Encoder::X264).candidates().is_err());
        assert_eq!(
            cfg(CodecChoice::H265, Encoder::Auto).candidates().unwrap(),
            [(Codec::H265, Encoder::Nvenc), (Codec::H265, Encoder::Va)]
        );
    }

    /// Scale a white picture of `w`x`h` to 320x180; gray values of the
    /// first column, middle column, first row and middle row.
    fn scaled_white(w: u32, h: u32) -> [u8; 4] {
        super::super::init().unwrap();
        let p = Pipeline::start(&format!(
            "videotestsrc num-buffers=1 pattern=white ! video/x-raw,width={w},height={h},pixel-aspect-ratio=1/1 \
             ! {} ! appsink name=sink",
            scale(320, 180, ",format=GRAY8")
        ))
        .unwrap();
        let sample = p.pull(Duration::from_secs(5)).unwrap().unwrap();
        let map = sample.buffer().unwrap().map_readable().unwrap();
        let stride = map.len() / 180;
        let px = |x: usize, y: usize| map[y * stride + x];
        [px(0, 90), px(160, 90), px(160, 0), px(160, 90)]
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
        let cfg = VideoConfig {
            width: 320,
            height: 180,
            ..Default::default()
        };
        let src = "videotestsrc is-live=true ! video/x-raw,width=640,height=400,framerate=4/1 \
                   ! capssetter caps=video/x-raw,framerate=30/1";
        let pipeline = cfg.pipeline(src, true, Codec::H264, Encoder::X264);
        let mut s = VideoStream::try_start(&pipeline, Codec::H264, Encoder::X264).unwrap();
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
        super::super::init().unwrap();
        let element = encoder.element(codec).unwrap();
        if encoder.is_hardware() && !element_exists(element) {
            eprintln!("{element} not available, skipped");
            return;
        }
        let cfg = VideoConfig {
            source: VideoSource::Test,
            codec: match codec {
                Codec::H264 => CodecChoice::H264,
                Codec::H265 => CodecChoice::H265,
            },
            encoder,
            width: 640,
            height: 360,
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
                    .expect("frame within 2 s"),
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
        assert_eq!(keys, [0, 15, 30, 45], "keyframe every 15 frames");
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

    #[test]
    fn va_h264_test_pattern() {
        check_stream(Codec::H264, Encoder::Va);
    }

    #[test]
    fn va_h265_test_pattern() {
        check_stream(Codec::H265, Encoder::Va);
    }
}
