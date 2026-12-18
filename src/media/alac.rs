//! Uncompressed ("verbatim") ALAC frames, 44100 Hz / 16 bit / stereo.
//!
//! AirPlay audio (compression type 2) carries one ALAC frame of
//! [`FRAME_SAMPLES`] samples per packet. ALAC allows a frame to store its
//! samples uncompressed; every decoder must accept that, so no real encoder is
//! needed. Bandwidth is ~1.4 Mbit/s, which is fine on a LAN.
//!
//! Frame layout (bit stream, MSB first):
//! element type (3) = 1 (CPE, stereo), element tag (4) = 0, unused (12),
//! has-size (1) = 0, shift (2) = 0, escape (1) = 1 (uncompressed),
//! then the samples interleaved L R L R ..., 16 bits each,
//! then the end element (3) = 7, padded with zero bits to a whole byte.

/// Samples per channel in one frame; matches the receiver's magic cookie.
pub const FRAME_SAMPLES: usize = 352;
pub const CHANNELS: usize = 2;
pub const SAMPLE_RATE: u32 = 44100;

/// ALAC magic cookie for this format (as UxPlay uses for compression type 2).
#[allow(dead_code)] // sent in SETUP (phase 5)
pub const MAGIC_COOKIE: [u8; 36] = [
    0x00, 0x00, 0x00, 0x24, b'a', b'l', b'a', b'c', 0x00, 0x00, 0x00,
    0x00, // atom header, version
    0x00, 0x00, 0x01, 0x60, // frame length 352
    0x00, 0x10, 0x28, 0x0a, 0x0e, 0x02, 0x00,
    0xff, // version, 16 bit, pb, mb, kb, 2 ch, maxRun
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // max frame bytes, avg bit rate
    0x00, 0x00, 0xac, 0x44, // 44100 Hz
];

const ID_CPE: u32 = 1;
const ID_END: u32 = 7;

/// Size in bytes of one encoded frame.
pub const FRAME_BYTES: usize = (23 + FRAME_SAMPLES * CHANNELS * 16 + 3).div_ceil(8);

/// The samples of one frame, interleaved L R L R ...
pub type Samples = [i16; FRAME_SAMPLES * CHANNELS];

/// Encode one frame.
pub fn encode(samples: &Samples, out: &mut [u8; FRAME_BYTES]) {
    let mut w = BitWriter::new(out);
    w.put(ID_CPE, 3);
    w.put(0, 4); // element instance tag
    w.put(0, 12); // unused
    w.put(0, 1); // has-size: no, frame has the default length
    w.put(0, 2); // uncompressed bytes shift
    w.put(1, 1); // escape: samples follow verbatim
    for &s in samples {
        w.put(u32::from(s as u16), 16);
    }
    w.put(ID_END, 3);
    w.finish();
}

struct BitWriter<'a> {
    out: &'a mut [u8],
    len: usize,
    acc: u64,
    bits: u32,
}

impl<'a> BitWriter<'a> {
    fn new(out: &'a mut [u8]) -> Self {
        Self {
            out,
            len: 0,
            acc: 0,
            bits: 0,
        }
    }

    fn push(&mut self, byte: u8) {
        self.out[self.len] = byte;
        self.len += 1;
    }

    fn put(&mut self, value: u32, n: u32) {
        debug_assert!(n <= 32 && (n == 32 || value >> n == 0));
        self.acc = (self.acc << n) | u64::from(value);
        self.bits += n;
        while self.bits >= 8 {
            self.bits -= 8;
            self.push((self.acc >> self.bits) as u8);
        }
    }

    fn finish(mut self) {
        if self.bits > 0 {
            self.push((self.acc << (8 - self.bits)) as u8);
        }
        debug_assert_eq!(self.len, self.out.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(samples: &Samples) -> [u8; FRAME_BYTES] {
        let mut out = [0xee; FRAME_BYTES];
        encode(samples, &mut out);
        out
    }

    #[test]
    fn header_and_size() {
        let out = encoded(&[0; _]);
        assert_eq!(FRAME_BYTES, 1412);
        // UxPlay checks the first byte: 0x20 = CPE element
        assert_eq!(out[0], 0x20);
        assert_eq!(out[1], 0x00);
        assert_eq!(out[2], 0x02); // escape bit, then the first sample bit (0)
    }

    #[test]
    fn samples_are_big_endian_after_23_bits() {
        let out = encoded(&std::array::from_fn(|i| if i == 0 { -1 } else { 0x1234 }));
        // bit 23 starts the first sample (0xffff)
        assert_eq!(out[2], 0x03);
        assert_eq!(out[3], 0xff);
        assert_eq!(out[4], 0xfe); // last 7 bits of 0xffff, first bit of 0x1234
        // the last sample ends at bit 11286; end element (111) follows, then
        // zero padding: last 7 bits of 0x1234 (0110100) + 1, then 11 + 000000
        assert_eq!(out[1410..], [0b0110_1001, 0b1100_0000]);
    }

    /// The receiver decodes with FFmpeg's ALAC decoder (avdec_alac): frames
    /// must decode to exactly the input samples.
    #[test]
    fn ffmpeg_decodes_frames() {
        use gstreamer as gst;
        use gstreamer::prelude::*;
        use gstreamer_app as gst_app;
        use std::str::FromStr;

        if crate::media::missing("avdec_alac") {
            return;
        }
        let pipeline = gst::parse::launch(
            "appsrc name=src format=time ! avdec_alac ! audioconvert \
             ! audio/x-raw,format=S16LE,layout=interleaved ! appsink name=sink sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let src = pipeline
            .by_name("src")
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        let sink = pipeline
            .by_name("sink")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        // caps as in UxPlay's audio renderer (compression type 2)
        let cookie: String = MAGIC_COOKIE.iter().map(|b| format!("{b:02x}")).collect();
        let caps = format!(
            "audio/x-alac,mpegversion=(int)4,channels=(int)2,rate=(int)44100,\
             stream-format=raw,codec_data=(buffer){cookie}"
        );
        src.set_caps(Some(&gst::Caps::from_str(&caps).unwrap()));
        pipeline.set_state(gst::State::Playing).unwrap();

        let len = FRAME_SAMPLES * CHANNELS;
        let input: Vec<i16> = (0..3 * len)
            .map(|i| ((i as i64 * 7919) % 65536 - 32768) as i16)
            .collect();
        for chunk in input.chunks(len) {
            let frame = encoded(chunk.try_into().unwrap());
            src.push_buffer(gst::Buffer::from_slice(frame)).unwrap();
        }
        src.end_of_stream().unwrap();
        let mut output = Vec::new();
        while let Some(s) = sink.try_pull_sample(gst::ClockTime::from_seconds(5)) {
            let map = s.buffer().unwrap().map_readable().unwrap();
            output.extend(
                map.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes(*b)),
            );
        }
        pipeline.set_state(gst::State::Null).unwrap();
        assert_eq!(output.len(), input.len());
        assert!(output == input, "decoded samples differ");
    }
}
