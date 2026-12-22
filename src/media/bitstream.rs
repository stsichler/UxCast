//! H.264/H.265 data: from the encoder's byte stream (start codes) to access
//! units as the AirPlay mirroring stream carries them, with a 4-byte
//! big-endian length before each NAL unit, plus the `avcC`/`hvcC` record
//! (parameter sets) for the codec packet. Access unit delimiters are removed;
//! UxPlay does not expect them.

use std::io::Write;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;

use super::h264;
use super::video::VideoFrame;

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

    /// NAL unit types of the parameter sets, in record order.
    pub fn parameter_sets(self) -> &'static [u8] {
        match self {
            Codec::H264 => &[h264::SPS, 8],
            Codec::H265 => &[32, 33, 34],
        }
    }

    /// NAL unit type of the SPS.
    fn sps(self) -> u8 {
        match self {
            Codec::H264 => h264::SPS,
            Codec::H265 => 33,
        }
    }

    /// NAL unit type from the first header byte.
    pub fn nal_type(self, first: u8) -> u8 {
        match self {
            Codec::H264 => first & 0x1f,
            Codec::H265 => (first >> 1) & 0x3f,
        }
    }

    pub fn aud(self) -> u8 {
        match self {
            Codec::H264 => 9,
            Codec::H265 => 35,
        }
    }
}

/// The parameter sets in use (4-byte lengths); encoders repeat the same ones
/// before every keyframe.
pub struct ParameterSets {
    pub current: Vec<u8>,
    found: Vec<u8>,
}

impl ParameterSets {
    pub fn new() -> Self {
        Self {
            current: Vec::with_capacity(1024),
            found: Vec::with_capacity(1024),
        }
    }

    /// Take over the parameter sets from an access unit (4-byte lengths);
    /// returns whether they are new. Types that it lacks stay as they are:
    /// Intel's H.264 encoder repeats only the PPS before other frames.
    pub fn update(&mut self, codec: Codec, au: &[u8]) -> bool {
        self.found.clear();
        for nal in nal_units(au) {
            if codec.parameter_sets().contains(&codec.nal_type(nal[0])) {
                push_nal(&mut self.found, nal);
            }
        }
        let known = |nal| nal_units(&self.current).any(|n| n == nal);
        if nal_units(&self.found).all(known) {
            return false;
        }
        for nal in nal_units(&self.current) {
            let kind = codec.nal_type(nal[0]);
            if !nal_units(&self.found).any(|n| codec.nal_type(n[0]) == kind) {
                push_nal(&mut self.found, nal);
            }
        }
        std::mem::swap(&mut self.found, &mut self.current);
        true
    }
}

/// The SPS as receivers need it; `None` if it is fine as is.
fn fix_sps(codec: Codec, sps: &[u8]) -> Result<Option<Vec<u8>>> {
    let fixed = match codec {
        Codec::H264 => h264::fix_sps(sps)?,
        Codec::H265 => None,
    };
    // Encoders of Media Foundation often keep quiet about the colours. An SPS
    // that we do not understand is better than none.
    #[cfg(not(feature = "gstreamer"))]
    {
        let sps = fixed.as_deref().unwrap_or(sps);
        let described = match codec {
            Codec::H264 => h264::describe_colours(sps),
            Codec::H265 => super::h265::describe_colours(sps),
        };
        if let Ok(Some(described)) = described {
            return Ok(Some(described));
        }
    }
    Ok(fixed)
}

/// The last SPS and its fixed version (see [`fix_sps`]): encoders repeat the
/// same one before every keyframe.
#[derive(Default)]
pub struct SpsCache {
    original: Vec<u8>,
    fixed: Option<Vec<u8>>,
}

impl SpsCache {
    /// The fixed SPS; `None` if it is fine as is.
    fn fix(&mut self, codec: Codec, sps: &[u8]) -> Result<Option<&[u8]>> {
        if self.original != sps {
            self.fixed = fix_sps(codec, sps)?;
            self.original = sps.to_vec();
        }
        Ok(self.fixed.as_deref())
    }
}

/// NAL units of a well-formed access unit (4-byte lengths).
pub fn nal_units(au: &[u8]) -> impl Iterator<Item = &[u8]> {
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
pub fn clean_au(codec: Codec, au: &[u8], sps: &mut SpsCache, out: &mut Vec<u8>) -> Result<()> {
    out.clear();
    if !matches!(au, [0, 0, 1, ..] | [0, 0, 0, 1, ..]) {
        bail!("encoded frame does not begin with a start code");
    }
    for nal in annex_b_units(au).filter(|n| !n.is_empty()) {
        let fixed = if codec.nal_type(nal[0]) == codec.sps() {
            sps.fix(codec, nal)?
        } else {
            None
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
pub fn codec_data(codec: Codec, sets: &[u8]) -> Result<Vec<u8>> {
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

    pub fn au(nals: &[&[u8]]) -> Vec<u8> {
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
        // the SPS stays if only a PPS comes
        assert!(!sets.update(Codec::H264, &au(&[&[0x68, 2], &[0x41, 3]])));
        assert!(sets.update(Codec::H264, &au(&[&[0x68, 4], &[0x41, 3]])));
        assert_eq!(sets.current, au(&[&[0x68, 4], &[0x67, 9]]));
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
        let fixed = fix_sps(Codec::H264, &sps).unwrap().unwrap();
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
}
