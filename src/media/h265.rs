//! H.265 sequence parameter set: describe the colours if the encoder does
//! not. Receivers have to guess otherwise.

use anyhow::{Context, Result, bail};

use super::h264::{BitWriter, Bits, end, escape, unescape};

/// The SPS NAL unit with the colours described as BT.709, 16-235; `None` if
/// it describes colours already.
pub fn describe_colours(nal: &[u8]) -> Result<Option<Vec<u8>>> {
    let rbsp = unescape(nal.get(2..).context("empty SPS")?);
    let mut r = Bits {
        data: &rbsp,
        pos: 0,
    };
    skip_to_vui(&mut r)?;
    let mut w = BitWriter::default();
    w.copy(&rbsp, 0..r.pos);
    w.bit(true); // vui_parameters_present_flag
    if r.u(1)? == 1 {
        let start = r.pos;
        if r.u(1)? == 1 && r.u(8)? == 255 {
            r.u(32)?; // sar_width, sar_height
        }
        if r.u(1)? == 1 {
            r.u(1)?; // overscan_appropriate_flag
        }
        w.copy(&rbsp, start..r.pos);
        if !w.video_signal_type(&mut r)? {
            return Ok(None);
        }
    } else {
        w.bit(false); // aspect_ratio_info_present_flag
        w.bit(false); // overscan_info_present_flag
        let mut absent = Bits { data: &[0], pos: 0 };
        w.video_signal_type(&mut absent)?;
        // chroma location, neutral chroma, field sequence, frame field info,
        // display window, timing, bitstream restriction: not present
        for _ in 0..7 {
            w.bit(false);
        }
    }
    w.copy(&rbsp, r.pos..end(&rbsp));
    let mut out = nal[..2].to_vec();
    escape(&w.data, &mut out);
    Ok(Some(out))
}

/// Go from the start of the SPS to `vui_parameters_present_flag`.
fn skip_to_vui(r: &mut Bits) -> Result<()> {
    r.u(4)?; // sps_video_parameter_set_id
    if r.u(3)? > 0 {
        bail!("H.265 stream with temporal layers");
    }
    r.u(1)?; // sps_temporal_id_nesting_flag
    r.pos += 12 * 8; // profile, tier and level
    r.ue()?; // sps_seq_parameter_set_id
    if r.ue()? == 3 {
        r.u(1)?; // separate_colour_plane_flag
    }
    r.ue()?; // pic_width_in_luma_samples
    r.ue()?; // pic_height_in_luma_samples
    if r.u(1)? == 1 {
        for _ in 0..4 {
            r.ue()?; // conformance window offsets
        }
    }
    r.ue()?; // bit_depth_luma_minus8
    r.ue()?; // bit_depth_chroma_minus8
    let poc_bits = r.ue()? as u32 + 4;
    r.u(1)?; // sps_sub_layer_ordering_info_present_flag
    // one layer: buffering, reordering, latency; then the smallest and the
    // range of coding and transform block sizes, and two transform depths
    for _ in 0..3 + 6 {
        r.ue()?;
    }
    if r.u(1)? == 1 && r.u(1)? == 1 {
        bail!("H.265 stream with scaling lists");
    }
    r.u(2)?; // asymmetric partitions, sample adaptive offset
    if r.u(1)? == 1 {
        r.u(8)?; // PCM bit depths
        r.ue()?; // smallest PCM block size
        r.ue()?; // range of PCM block sizes
        r.u(1)?; // pcm_loop_filter_disabled_flag
    }
    for set in 0..r.ue()? {
        if set > 0 && r.u(1)? == 1 {
            bail!("H.265 stream with predicted reference picture sets");
        }
        for _ in 0..r.ue()? + r.ue()? {
            r.ue()?; // delta_poc_minus1
            r.u(1)?; // used_by_curr_pic_flag
        }
    }
    if r.u(1)? == 1 {
        for _ in 0..r.ue()? {
            r.u(poc_bits + 1)?; // long-term reference picture, whether used
        }
    }
    r.u(2)?; // temporal motion vectors, strong intra smoothing
    Ok(())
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

    /// Intel's encoder of Media Foundation: the VUI states only the range.
    const INTEL: &str = "420101014000000300900000030000030078a003c08010e5a3e491b64ffd80a0040000\
                         03000400000300798297bdf8000b71b00016e372";
    /// NVIDIA's: with colours.
    const NVIDIA: &str = "420101216000000300900000030000030078a003c0801107cb96b4a421192e30142020\
                          202080000003008000000f04";

    #[test]
    fn describes_colours() {
        assert_eq!(describe_colours(&hex(NVIDIA)).unwrap(), None);
        let sps = hex(INTEL);
        let described = describe_colours(&sps).unwrap().expect("no colours");
        assert_eq!(described[..2], sps[..2]);
        let (before, after) = (unescape(&sps[2..]), unescape(&described[2..]));
        // it states the range: 6 bits become 30
        assert_eq!(end(&after), end(&before) + 24);
        assert_eq!(describe_colours(&described).unwrap(), None);
    }

    #[test]
    fn adds_vui_if_there_is_none() {
        let rbsp = unescape(&hex(INTEL)[2..]);
        let mut r = Bits {
            data: &rbsp,
            pos: 0,
        };
        skip_to_vui(&mut r).unwrap();
        let mut w = BitWriter::default();
        w.copy(&rbsp, 0..r.pos);
        w.bit(false); // no VUI
        w.bit(false); // no extension
        w.bit(true); // stop bit
        let mut sps = vec![0x42, 1];
        escape(&w.data, &mut sps);
        let described = describe_colours(&sps).unwrap().expect("no colours");
        let after = unescape(&described[2..]);
        // 2 flags, 30 bits of colours, 7 flags
        assert_eq!(end(&after), end(&w.data) + 39);
        assert_eq!(describe_colours(&described).unwrap(), None);
    }
}
