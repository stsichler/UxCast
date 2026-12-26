//! H.264 sequence parameter set fix-ups for the Raspberry Pi's hardware
//! decoder.
//!
//! - Some encoders (vah264enc) set `pic_struct_present_flag` in the VUI but
//!   send no picture timing SEI. The decoder then marks many frames as
//!   interlaced, which UxPlay's Wayland sink rejects. The flag is cleared.
//! - Some encoders (nvcudah264enc) do not say that frames are never
//!   reordered. The decoder then holds back 4 frames; they reach the sink
//!   too late, and it shows only one per second. The missing
//!   `bitstream_restriction` is added.

use anyhow::{Context, Result, bail};

/// NAL unit type of a sequence parameter set.
pub const SPS: u8 = 7;

/// The fixed SPS NAL unit (header byte included); `None` if it is fine as
/// is. Only for streams without B-frames.
pub fn fix_sps(nal: &[u8]) -> Result<Option<Vec<u8>>> {
    let rbsp = unescape(nal.get(1..).context("empty SPS")?);
    let layout = layout(&rbsp)?;
    let mut r = Bits {
        data: &rbsp,
        pos: layout.vui_flag,
    };
    let mut w = BitWriter::default();
    let restricted = match layout.pic_struct_flag {
        Some(pos) => {
            r.pos = pos;
            let pic_struct = r.u(1)? == 1;
            let restricted = r.u(1)? == 1;
            if restricted && !pic_struct {
                return Ok(None);
            }
            w.copy(&rbsp, 0..pos);
            restricted
        }
        None => {
            w.copy(&rbsp, 0..layout.vui_flag);
            w.bit(true); // vui_parameters_present_flag
            // aspect ratio, overscan, video signal, chroma location, timing,
            // NAL HRD, VCL HRD: not present
            for _ in 0..7 {
                w.bit(false);
            }
            false
        }
    };
    w.bit(false); // pic_struct_present_flag
    if restricted {
        w.copy(&rbsp, r.pos - 1..8 * rbsp.len());
    } else {
        w.bit(true); // bitstream_restriction_flag
        w.bit(true); // motion_vectors_over_pic_boundaries_flag
        w.ue(0); // max_bytes_per_pic_denom: no limit
        w.ue(0); // max_bits_per_mb_denom: no limit
        w.ue(16); // log2_max_mv_length_horizontal
        w.ue(16); // log2_max_mv_length_vertical
        w.ue(0); // max_num_reorder_frames
        w.ue(layout.max_num_ref_frames); // max_dec_frame_buffering
        w.bit(true); // stop bit; the last byte is already padded with zeros
    }
    let mut out = vec![nal[0]];
    escape(&w.data, &mut out);
    Ok(Some(out))
}

/// The SPS NAL unit with the colours described as BT.709, 16-235; `None` if
/// it describes colours already, or has no VUI (see [`fix_sps`]).
#[cfg(any(test, not(gst)))]
pub fn describe_colours(nal: &[u8]) -> Result<Option<Vec<u8>>> {
    let rbsp = unescape(nal.get(1..).context("empty SPS")?);
    let Some(flag) = layout(&rbsp)?.signal_flag else {
        return Ok(None);
    };
    let mut r = Bits {
        data: &rbsp,
        pos: flag,
    };
    let mut w = BitWriter::default();
    w.copy(&rbsp, 0..flag);
    if !w.video_signal_type(&mut r)? {
        return Ok(None);
    }
    w.copy(&rbsp, r.pos..end(&rbsp));
    let mut out = vec![nal[0]];
    escape(&w.data, &mut out);
    Ok(Some(out))
}

/// Position after the last bit that is set, the stop bit.
#[cfg(any(test, not(gst)))]
pub fn end(rbsp: &[u8]) -> usize {
    let last = rbsp.iter().rposition(|&b| b != 0);
    last.map_or(0, |i| i * 8 + 8 - rbsp[i].trailing_zeros() as usize)
}

/// `chroma_format_idc`, `bit_depth_luma_minus8` and `bit_depth_chroma_minus8`.
pub fn format(sps: &[u8]) -> Result<[u8; 3]> {
    let rbsp = unescape(sps.get(1..).context("empty SPS")?);
    Ok(layout(&rbsp)?.format.map(|v| v as u8))
}

/// What is needed from an SPS; positions are bits in the RBSP.
struct Layout {
    /// See [`format`].
    format: [u64; 3],
    max_num_ref_frames: u64,
    /// `vui_parameters_present_flag`
    vui_flag: usize,
    /// `video_signal_type_present_flag`; `None` without VUI
    #[cfg_attr(all(not(test), gst), expect(dead_code))]
    signal_flag: Option<usize>,
    /// `pic_struct_present_flag`; `None` without VUI
    pic_struct_flag: Option<usize>,
}

fn layout(rbsp: &[u8]) -> Result<Layout> {
    let mut r = Bits { data: rbsp, pos: 0 };
    let profile = r.u(8)?;
    r.u(16)?; // constraint flags, level
    r.ue()?; // seq_parameter_set_id
    let mut format = [1, 0, 0]; // 4:2:0, 8 bits
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile) {
        let chroma_format = r.ue()?;
        if chroma_format == 3 {
            r.u(1)?; // separate_colour_plane_flag
        }
        format = [chroma_format, r.ue()?, r.ue()?];
        r.u(1)?; // qpprime_y_zero_transform_bypass_flag
        if r.u(1)? == 1 {
            let lists = if chroma_format == 3 { 12 } else { 8 };
            for i in 0..lists {
                if r.u(1)? == 1 {
                    r.scaling_list(if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    match r.ue()? {
        0 => {
            r.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            r.u(1)?; // delta_pic_order_always_zero_flag
            r.se()?; // offset_for_non_ref_pic
            r.se()?; // offset_for_top_to_bottom_field
            for _ in 0..r.ue()? {
                r.se()?; // offset_for_ref_frame
            }
        }
        _ => {}
    }
    let max_num_ref_frames = r.ue()?;
    r.u(1)?; // gaps_in_frame_num_value_allowed_flag
    r.ue()?; // pic_width_in_mbs_minus1
    r.ue()?; // pic_height_in_map_units_minus1
    if r.u(1)? == 0 {
        r.u(1)?; // mb_adaptive_frame_field_flag
    }
    r.u(1)?; // direct_8x8_inference_flag
    if r.u(1)? == 1 {
        for _ in 0..4 {
            r.ue()?; // frame cropping offsets
        }
    }
    let vui_flag = r.pos;
    if r.u(1)? == 0 {
        return Ok(Layout {
            format,
            max_num_ref_frames,
            vui_flag,
            signal_flag: None,
            pic_struct_flag: None,
        });
    }
    if r.u(1)? == 1 && r.u(8)? == 255 {
        r.u(32)?; // sar_width, sar_height
    }
    if r.u(1)? == 1 {
        r.u(1)?; // overscan_appropriate_flag
    }
    let signal_flag = r.pos;
    if r.u(1)? == 1 {
        r.u(4)?; // video_format, video_full_range_flag
        if r.u(1)? == 1 {
            r.u(24)?; // colour primaries, transfer, matrix
        }
    }
    if r.u(1)? == 1 {
        r.ue()?; // chroma_sample_loc_type_top_field
        r.ue()?; // chroma_sample_loc_type_bottom_field
    }
    if r.u(1)? == 1 {
        r.u(32)?; // num_units_in_tick
        r.u(32)?; // time_scale
        r.u(1)?; // fixed_frame_rate_flag
    }
    let nal_hrd = r.u(1)? == 1;
    if nal_hrd {
        r.hrd()?;
    }
    let vcl_hrd = r.u(1)? == 1;
    if vcl_hrd {
        r.hrd()?;
    }
    if nal_hrd || vcl_hrd {
        r.u(1)?; // low_delay_hrd_flag
    }
    Ok(Layout {
        format,
        max_num_ref_frames,
        vui_flag,
        signal_flag: Some(signal_flag),
        pic_struct_flag: Some(r.pos),
    })
}

/// Writes bits; the last byte is padded with zeros.
#[derive(Default)]
pub struct BitWriter {
    pub data: Vec<u8>,
    len: usize,
}

impl BitWriter {
    /// VUI fields `video_signal_type_present_flag` up to `matrix_coeffs`, the
    /// same in H.264 and H.265: BT.709, 16-235 unless `old` states the range.
    /// Reads the `old` ones; returns false and writes nothing if they
    /// describe the colours already.
    #[cfg(any(test, not(gst)))]
    pub fn video_signal_type(&mut self, old: &mut Bits) -> Result<bool> {
        let present = old.u(1)? == 1;
        // Format (5: not specified) and full range; Intel writes only these
        let format = if present { old.u(4)? } else { 0b1010 };
        // All zero is reserved: Android's software encoder means nothing by it
        if present && old.u(1)? == 1 && old.u(24)? != 0 {
            return Ok(false);
        }
        self.bit(true);
        for i in (0..4).rev() {
            self.bit(format >> i & 1 == 1);
        }
        self.bit(true); // colour_description_present_flag
        for _ in 0..3 {
            for i in 0..8 {
                self.bit(i == 7); // primaries, transfer, matrix: 1
            }
        }
        Ok(true)
    }

    pub fn bit(&mut self, bit: bool) {
        if self.len % 8 == 0 {
            self.data.push(0);
        }
        if bit {
            self.data[self.len / 8] |= 0x80 >> (self.len % 8);
        }
        self.len += 1;
    }

    fn ue(&mut self, v: u64) {
        let bits = (v + 1).ilog2();
        for _ in 0..bits {
            self.bit(false);
        }
        for i in (0..=bits).rev() {
            self.bit((v + 1) >> i & 1 == 1);
        }
    }

    /// Append a range of bits of `data`.
    pub fn copy(&mut self, data: &[u8], bits: std::ops::Range<usize>) {
        for i in bits {
            self.bit(data[i / 8] & (0x80 >> (i % 8)) != 0);
        }
    }
}

pub struct Bits<'a> {
    pub data: &'a [u8],
    pub pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Result<u32> {
        let byte = *self.data.get(self.pos / 8).context("truncated SPS")?;
        let bit = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Ok(bit.into())
    }

    pub fn u(&mut self, n: u32) -> Result<u64> {
        let mut v = 0;
        for _ in 0..n {
            v = v << 1 | u64::from(self.bit()?);
        }
        Ok(v)
    }

    pub fn ue(&mut self) -> Result<u64> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                bail!("bad Exp-Golomb code in SPS");
            }
        }
        Ok((1 << zeros) - 1 + self.u(zeros)?)
    }

    fn se(&mut self) -> Result<i64> {
        let v = self.ue()? as i64;
        Ok(if v % 2 == 1 { (v + 1) / 2 } else { -v / 2 })
    }

    fn scaling_list(&mut self, size: usize) -> Result<()> {
        let (mut last, mut next) = (8i64, 8i64);
        for _ in 0..size {
            if next != 0 {
                next = (last + self.se()? + 256) % 256;
            }
            if next != 0 {
                last = next;
            }
        }
        Ok(())
    }

    fn hrd(&mut self) -> Result<()> {
        let count = self.ue()? + 1;
        self.u(8)?; // bit_rate_scale, cpb_size_scale
        for _ in 0..count {
            self.ue()?; // bit_rate_value_minus1
            self.ue()?; // cpb_size_value_minus1
            self.u(1)?; // cbr_flag
        }
        self.u(20)?; // four 5-bit lengths and delays
        Ok(())
    }
}

/// Remove emulation prevention bytes (00 00 03 → 00 00).
pub fn unescape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &b in data {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// Insert emulation prevention bytes.
pub fn escape(rbsp: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    if zeros > 0 {
        out.push(3);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    // vah264enc, 1920x1080: VUI with pic_struct_present_flag = 1 and
    // emulation prevention bytes
    const SPS_WITH_FLAG: &str = "27640028ac72201e0089f97ff0001000110000030001000003003c9da08042e0";
    // nvcudah264enc, 1920x1080: flag not set, no bitstream_restriction
    const SPS_UNRESTRICTED: &str = "67640028ac2b200f0044fcb80b5010101400000fa00003a98210";

    /// `max_num_reorder_frames` and `max_dec_frame_buffering`.
    fn restriction(sps: &[u8]) -> Option<(u64, u64)> {
        let rbsp = unescape(&sps[1..]);
        let pos = layout(&rbsp).unwrap().pic_struct_flag?;
        let mut r = Bits { data: &rbsp, pos };
        assert_eq!(r.u(1).unwrap(), 0, "pic_struct_present_flag");
        if r.u(1).unwrap() == 0 {
            return None;
        }
        r.u(1).unwrap();
        for _ in 0..4 {
            r.ue().unwrap();
        }
        let result = (r.ue().unwrap(), r.ue().unwrap());
        // stop bit, then zeros to the end of the last byte
        assert_eq!(r.u(1).unwrap(), 1);
        assert_eq!(r.pos.div_ceil(8), rbsp.len());
        while r.pos < 8 * rbsp.len() {
            assert_eq!(r.u(1).unwrap(), 0);
        }
        Some(result)
    }

    #[test]
    fn adds_missing_bitstream_restriction() {
        let sps = hex(SPS_UNRESTRICTED);
        assert_eq!(restriction(&sps), None);
        let fixed = fix_sps(&sps).unwrap().expect("restriction missing");
        assert_eq!(restriction(&fixed), Some((0, 3)));
        let (before, after) = (unescape(&sps[1..]), unescape(&fixed[1..]));
        let pos = layout(&before).unwrap().pic_struct_flag.unwrap();
        for i in 0..=pos {
            let bit = |d: &[u8]| d[i / 8] & (0x80 >> (i % 8));
            assert_eq!(bit(&before), bit(&after), "bit {i}");
        }
        assert_eq!(fix_sps(&fixed).unwrap(), None);
    }

    #[test]
    fn adds_vui_if_there_is_none() {
        let rbsp = unescape(&hex(SPS_UNRESTRICTED)[1..]);
        let mut w = BitWriter::default();
        w.copy(&rbsp, 0..layout(&rbsp).unwrap().vui_flag);
        w.bit(false);
        w.bit(true); // stop bit
        let mut sps = vec![0x67];
        escape(&w.data, &mut sps);
        let fixed = fix_sps(&sps).unwrap().expect("restriction missing");
        assert_eq!(restriction(&fixed), Some((0, 3)));
        assert_eq!(fix_sps(&fixed).unwrap(), None);
    }

    #[test]
    fn clears_flag_and_keeps_the_rest() {
        let sps = hex(SPS_WITH_FLAG);
        let fixed = fix_sps(&sps).unwrap().expect("flag was set");
        let (before, after) = (unescape(&sps[1..]), unescape(&fixed[1..]));
        let pos = layout(&before).unwrap().pic_struct_flag.unwrap();
        assert_eq!(layout(&after).unwrap().pic_struct_flag, Some(pos));
        assert_eq!(before.len(), after.len());
        let differing: Vec<usize> = (0..before.len() * 8)
            .filter(|&i| (before[i / 8] ^ after[i / 8]) & (0x80 >> (i % 8)) != 0)
            .collect();
        assert_eq!(differing, [pos], "only the flag changes");
        assert_eq!(fixed[0], sps[0]);
        assert_eq!(fix_sps(&fixed).unwrap(), None);
    }

    /// Encoders of Media Foundation (Intel, Windows) and of Android (software).
    #[test]
    fn describes_colours() {
        // Intel states the range, but no colours: 6 bits become 30. Windows
        // states nothing: 1 bit becomes 30. Android states colours that are all
        // zero: 30 bits stay 30.
        for (sps, old, format) in [
            (
                "27640028ac2b403c0113f2e02810000003001000000303ce840016e300005b8d9bdef81b438654",
                6,
                0b100001,
            ),
            (
                "67640028ac2b403c0113f2e022000003000200000300781b41108d40",
                1,
                0b110101,
            ),
            ("6742c0298d680780227e5908000003003c2211a8", 30, 0b100001),
        ] {
            let sps = hex(sps);
            let fixed = fix_sps(&sps).unwrap().unwrap_or(sps);
            let described = describe_colours(&fixed).unwrap().expect("no colours");
            let (before, after) = (unescape(&fixed[1..]), unescape(&described[1..]));
            let flag = layout(&before).unwrap().signal_flag.unwrap();
            let mut r = Bits {
                data: &after,
                pos: flag,
            };
            assert_eq!(r.u(6).unwrap(), format);
            assert_eq!(r.u(24).unwrap(), 0x010101);
            // everything else stays
            let added = 30 - old;
            assert_eq!(end(&after), end(&before) + added);
            let bit = |d: &[u8], i: usize| d[i / 8] >> (7 - i % 8) & 1;
            assert!((0..flag).all(|i| bit(&before, i) == bit(&after, i)));
            assert!((flag + old..end(&before)).all(|i| bit(&before, i) == bit(&after, i + added)));
            assert_eq!(restriction(&described), restriction(&fixed));
            assert_eq!(describe_colours(&described).unwrap(), None);
        }
    }

    #[test]
    fn rejects_truncated_sps() {
        let sps = hex(SPS_WITH_FLAG);
        assert!(fix_sps(&sps[..12]).is_err());
    }

    #[test]
    fn escaping_round_trips() {
        let rbsp = [0, 0, 0, 0, 1, 0, 0, 2, 0, 0, 3, 0, 0, 4, 0, 0];
        let mut escaped = Vec::new();
        escape(&rbsp, &mut escaped);
        assert_eq!(
            escaped,
            [
                0, 0, 3, 0, 0, 3, 1, 0, 0, 3, 2, 0, 0, 3, 3, 0, 0, 4, 0, 0, 3
            ]
        );
        assert_eq!(unescape(&escaped), rbsp);
    }
}
