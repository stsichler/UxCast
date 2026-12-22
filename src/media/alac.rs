//! Lossless ALAC encoder, 44100 Hz / 16 bit / stereo, [`FRAME_SAMPLES`] samples
//! per frame, as AirPlay audio (compression type 2) carries them.
//!
//! Frame layout (bit stream, MSB first):
//! element type (3) = 1 (CPE, stereo), element tag (4) = 0, unused (12),
//! has-size (1) = 0, shift (2) = 0, escape (1).
//! Escape = 1: the samples verbatim, interleaved L R L R ..., 16 bits each.
//! Escape = 0: mixing shift (8) and weight (8) of the channels; for each
//! channel prediction type (4) = 0, coefficient scale (4), Rice factor (3),
//! order (5) and coefficients (16 each); then the Rice-coded prediction
//! errors of each channel.
//! Then the end element (3) = 7, padded with zero bits to a whole byte.
//!
//! The decoder adapts the coefficients after every sample; [`predict`] must do
//! exactly the same. Frames do not depend on each other.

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

/// Size in bytes of a frame with verbatim samples; compressed ones are smaller.
const VERBATIM_BYTES: usize = (23 + FRAME_SAMPLES * CHANNELS * 16 + 3).div_ceil(8);
/// Room for any frame, in whole AES blocks.
pub const MAX_FRAME_BYTES: usize = VERBATIM_BYTES.next_multiple_of(16);

/// Predict each sample from this many before it. More only enlarge the header:
/// 4 compress music and speech as well as FLAC does with frames of this size.
const ORDER: usize = 4;
/// Coefficients are fractions of 2^SCALE.
const SCALE: u32 = 9;
/// Bits per sample after mixing the channels.
const SAMPLE_BITS: u32 = 17;
// Rice parameters, as in the magic cookie
const RICE_HISTORY_MULT: u32 = 0x28;
const RICE_INITIAL_HISTORY: u32 = 0x0a;
const RICE_LIMIT: u32 = 0x0e;

/// The samples of one frame, interleaved L R L R ...
pub type Samples = [i16; FRAME_SAMPLES * CHANNELS];
type Channel = [i32; FRAME_SAMPLES];
/// Prediction coefficients, for the oldest sample first.
type Coefficients = [i16; ORDER];

#[derive(Clone, Copy)]
enum Mix {
    /// Left and right as they are.
    None,
    /// (left + right) / 2 and left - right.
    MidSide,
}

pub struct Encoder {
    /// Frames so far.
    count: u32,
    /// Where the prediction of the last frame ended, for both ways to mix.
    coefficients: [[Coefficients; CHANNELS]; 2],
}

impl Encoder {
    pub fn new() -> Self {
        let mut start = [0; ORDER];
        start[ORDER - 3..].copy_from_slice(&[-64, -928, 1216]); // as Apple's encoder
        Self {
            count: 0,
            coefficients: [[start; CHANNELS]; 2],
        }
    }

    /// Encode one frame; returns its size in bytes.
    ///
    /// Bits that decoders ignore carry a counter, so that equal frames (such
    /// as silence) differ: AirPlay encrypts equal frames equally.
    pub fn encode(&mut self, samples: &Samples, out: &mut [u8; MAX_FRAME_BYTES]) -> usize {
        let count = self.count;
        self.count = count.wrapping_add(1);
        let [none, mid_side] = &mut self.coefficients;
        let mut other = [0; MAX_FRAME_BYTES];
        let a = compress(samples, Mix::None, none, count, out);
        let b = compress(samples, Mix::MidSide, mid_side, count, &mut other);
        if a.min(b) >= VERBATIM_BYTES {
            return verbatim(samples, count, out);
        }
        if b < a {
            *out = other;
        }
        a.min(b)
    }
}

fn put_header(w: &mut BitWriter, count: u32, escape: bool) {
    w.put(ID_CPE, 3);
    w.put(0, 4); // element instance tag
    w.put(0, 1); // unused, but UxPlay wants 0x20 as the first byte
    w.put(count & 0x7ff, 11); // unused
    w.put(0, 1); // has-size: no, frame has the default length
    w.put(0, 2); // uncompressed bytes shift
    w.put(escape.into(), 1);
}

fn verbatim(samples: &Samples, count: u32, out: &mut [u8]) -> usize {
    let mut w = BitWriter::new(out);
    put_header(&mut w, count, true);
    for &s in samples {
        w.put(u32::from(s as u16), 16);
    }
    w.put(ID_END, 3);
    w.finish()
}

/// Returns the size, also if the frame did not fit into `out`.
fn compress(
    samples: &Samples,
    mix: Mix,
    coefficients: &mut [Coefficients; CHANNELS],
    count: u32,
    out: &mut [u8],
) -> usize {
    let mut w = BitWriter::new(out);
    put_header(&mut w, count, false);
    let mut channels = [[0; FRAME_SAMPLES]; CHANNELS];
    for (i, lr) in samples.chunks_exact(CHANNELS).enumerate() {
        let (l, r) = (i32::from(lr[0]), i32::from(lr[1]));
        (channels[0][i], channels[1][i]) = match mix {
            Mix::None => (l, r),
            Mix::MidSide => (r + ((l - r) >> 1), l - r),
        };
    }
    let (shift, weight) = match mix {
        Mix::None => ((count >> 11) & 0xff, 0), // without weight, shift is unused
        Mix::MidSide => (1, 1),
    };
    w.put(shift, 8);
    w.put(weight, 8);
    for c in coefficients.iter() {
        w.put(0, 4);
        w.put(SCALE, 4);
        w.put(4, 3); // quarters of RICE_HISTORY_MULT
        w.put(ORDER as u32, 5);
        for &c in c.iter().rev() {
            w.put(u32::from(c as u16), 16);
        }
    }
    for (channel, coefficients) in channels.iter().zip(coefficients) {
        put_errors(&mut w, &predict(channel, coefficients));
    }
    w.put(ID_END, 3);
    w.finish()
}

/// Prediction errors; adapts the coefficients as the decoder does.
fn predict(samples: &Channel, coefficients: &mut Coefficients) -> Channel {
    let mut errors = [0; FRAME_SAMPLES];
    errors[0] = samples[0];
    for i in 1..=ORDER {
        errors[i] = wrap(samples[i] - samples[i - 1]);
    }
    for (window, error) in samples.windows(ORDER + 2).zip(&mut errors[ORDER + 1..]) {
        let (base, past, sample) = (window[0], &window[1..=ORDER], window[ORDER + 1]);
        let sum = past.iter().zip(&*coefficients).fold(0i32, |sum, (p, &c)| {
            sum.wrapping_add((p - base).wrapping_mul(c.into()))
        });
        let predicted = ((i64::from(sum) + (1 << (SCALE - 1))) >> SCALE) as i32;
        let e = wrap(sample.wrapping_sub(predicted).wrapping_sub(base));
        *error = e;

        let mut rest = e;
        for (j, (p, c)) in (1..).zip(past.iter().zip(&mut *coefficients)) {
            if rest.wrapping_mul(e.signum()) <= 0 {
                break;
            }
            let difference = base - p;
            let sign = difference.signum() * e.signum();
            *c = c.wrapping_sub(sign as i16);
            rest = rest.wrapping_sub(((difference * sign) >> SCALE) * j);
        }
    }
    errors
}

/// Sign-extend from [`SAMPLE_BITS`].
fn wrap(v: i32) -> i32 {
    v << (32 - SAMPLE_BITS) >> (32 - SAMPLE_BITS)
}

/// Adaptive Rice code; runs of zeros are coded as their length.
fn put_errors(w: &mut BitWriter, errors: &Channel) {
    let mut history = RICE_INITIAL_HISTORY;
    let mut after_run = 0;
    let mut i = 0;
    while i < errors.len() {
        let e = errors[i];
        let value = ((e << 1) ^ (e >> 31)) as u32; // 0, -1, 1, -2, ... => 0, 1, 2, 3, ...
        let k = ((history >> 9) + 3).ilog2();
        put_rice(w, value - after_run, k, SAMPLE_BITS);
        after_run = 0;
        i += 1;
        history = if value > 0xffff {
            0xffff
        } else {
            history + value * RICE_HISTORY_MULT - ((history * RICE_HISTORY_MULT) >> 9)
        };
        if history < 128 && i < errors.len() {
            let run = errors[i..].iter().take_while(|&&e| e == 0).count();
            let k = 7 - history.max(1).ilog2() + ((history + 16) >> 6);
            put_rice(w, run as u32, k, 16);
            i += run;
            after_run = 1; // the next value is not 0
            history = 0;
        }
    }
}

fn put_rice(w: &mut BitWriter, value: u32, k: u32, bits: u32) {
    let k = k.min(RICE_LIMIT);
    let divisor = (1 << k) - 1;
    let (quotient, rest) = (value / divisor, value % divisor);
    if quotient > 8 {
        w.put(0x1ff, 9);
        w.put(value, bits);
        return;
    }
    w.put(((1 << quotient) - 1) << 1, quotient + 1); // ones, then a zero
    if k > 1 {
        match rest {
            0 => w.put(0, k - 1),
            _ => w.put(rest + 1, k),
        }
    }
}

/// Writes bits; counts on when `out` is full.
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
        if let Some(b) = self.out.get_mut(self.len) {
            *b = byte;
        }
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

    /// Returns the size in bytes.
    fn finish(mut self) -> usize {
        if self.bits > 0 {
            self.push((self.acc << (8 - self.bits)) as u8);
        }
        self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEN: usize = FRAME_SAMPLES * CHANNELS;

    /// Frames of very different sounds, interleaved.
    fn sounds() -> Vec<Samples> {
        let mut seed = 1u32;
        let mut noise = move |amplitude: i32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 16) as i32 - 32768) * amplitude / 32768
        };
        let mut all = Vec::new();
        for i in 0..40 {
            let sine = |n: usize, f: f64, a: f64| {
                let t = (i * FRAME_SAMPLES + n / 2) as f64 / f64::from(SAMPLE_RATE);
                (t * f * std::f64::consts::TAU).sin() * a
            };
            let mut add = |f: &mut dyn FnMut(usize) -> i32| {
                all.push(std::array::from_fn(|n| f(n).clamp(-32768, 32767) as i16));
            };
            add(&mut |_| 0);
            add(&mut |n| sine(n, 440.0, 6553.0) as i32);
            add(&mut |n| sine(n, 440.0 + 220.0 * (n % 2) as f64, 32767.0) as i32);
            add(&mut |_| noise(32768));
            add(&mut |_| noise(2));
            add(&mut |n| sine(n, 97.0, 9000.0) as i32 + noise(300));
            // the largest steps, both channels opposite
            add(&mut |n| {
                if (n / 2 / (i + 1) + n) % 2 == 0 {
                    32767
                } else {
                    -32768
                }
            });
            add(&mut |n| if n == 17 * i { -32768 } else { 0 });
            add(&mut |n| if n < 8 * i { 0 } else { noise(1000) });
            add(&mut |n| if n % 2 == 0 { noise(20000) } else { 0 });
        }
        all
    }

    #[test]
    fn verbatim_layout() {
        let mut out = [0; MAX_FRAME_BYTES];
        let samples = std::array::from_fn(|i| if i == 0 { -1 } else { 0x1234 });
        assert_eq!(verbatim(&samples, 0x7ff, &mut out), 1412);
        assert_eq!(out[0], 0x20); // CPE element
        assert_eq!(out[1], 0xff); // counter: the 11 bits before has-size
        // has-size, shift, escape bit, counter, first sample (bit 23 on)
        assert_eq!(out[2], 0b1110_0011);
        assert_eq!(out[3], 0xff);
        assert_eq!(out[4], 0xfe); // last 7 bits of 0xffff, first bit of 0x1234
        // the last sample ends at bit 11286; end element (111) follows, then
        // zero padding: last 7 bits of 0x1234 (0110100) + 1, then 11 + 000000
        assert_eq!(out[1410..1412], [0b0110_1001, 0b1100_0000]);
    }

    #[test]
    fn sizes() {
        let mut encoder = Encoder::new();
        let mut out = [0; MAX_FRAME_BYTES];
        let mut size = |s: &Samples| encoder.encode(s, &mut out);
        let sounds = sounds();
        let kind = |k: usize| sounds.iter().skip(k).step_by(10);
        assert!(kind(0).all(|s| size(s) < 64), "silence");
        assert!(kind(3).all(|s| size(s) == VERBATIM_BYTES), "loud noise");
        let sine: usize = kind(1).map(&mut size).sum();
        assert!(sine / 40 < VERBATIM_BYTES / 2, "sine: {sine} bytes");
    }

    #[test]
    fn equal_frames_differ_in_the_first_aes_block() {
        let mut encoder = Encoder::new();
        let mut seen = std::collections::HashSet::new();
        // silence: 19 bits of counter
        for _ in 0..5000 {
            let mut out = [0; MAX_FRAME_BYTES];
            encoder.encode(&[0; LEN], &mut out);
            assert_eq!(out[0], 0x20, "UxPlay skips other frames");
            assert!(seen.insert(out[..16].to_vec()));
        }
    }

    /// The receiver decodes with FFmpeg's ALAC decoder (avdec_alac): frames
    /// must decode to exactly the input samples.
    #[test]
    #[cfg(feature = "gstreamer")]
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

        let input = sounds();
        let mut encoder = Encoder::new();
        encoder.count = 2040; // the counter overflows into its second part
        for samples in &input {
            // the receiver gets the whole buffer, longer than the frame
            let mut frame = [0; MAX_FRAME_BYTES];
            let mut data = [0; MAX_FRAME_BYTES];
            let len = encoder.encode(samples, &mut data);
            frame[..len].copy_from_slice(&data[..len]);
            src.push_buffer(gst::Buffer::from_slice(frame)).unwrap();
        }
        src.end_of_stream().unwrap();
        let mut output = Vec::new();
        while let Some(s) = sink.try_pull_sample(gst::ClockTime::from_seconds(5)) {
            let map = s.buffer().unwrap().map_readable().unwrap();
            output.extend(
                map.chunks_exact(2)
                    .map(|b| i16::from_le_bytes([b[0], b[1]])),
            );
        }
        pipeline.set_state(gst::State::Null).unwrap();
        assert_eq!(output.len(), input.len() * LEN);
        for (i, (out, samples)) in output.chunks(LEN).zip(&input).enumerate() {
            assert!(out == samples, "frame {i} differs (sound {})", i % 10);
        }
    }
}
