//! Screen mirroring stream: H.264 or H.265 over TCP to the receiver's mirror
//! data port.
//!
//! Each packet is a 128-byte header plus payload. Header (little-endian):
//! payload size (u32), type (`00 00` frame, `00 10` keyframe, `01 00 16 01`
//! codec packet), timestamp (u64, Q32.32 sender time without the NTP epoch
//! shift). Codec packets carry the picture size as f32 at 16/20, 40/44 and
//! 56/60 and, unencrypted, the `avcC` record (H.264) or an `hvc1` sample entry
//! with `hvcC` (H.265). Frame payloads (access units with 4-byte NAL lengths)
//! are encrypted with one continuous AES-128-CTR key stream; key and IV are
//! SHA-512("AirPlayStreamKey" / "AirPlayStreamIV" ‖ decimal stream id ‖
//! session key), first 16 bytes.

use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ctr::cipher::{KeyIvInit, StreamCipher};

use super::{Aes128Ctr, sha512_16};
use crate::clock;
use crate::media::{Codec, FRAME_BUFFER, VideoFrame, parameter_sets};

const HEADER: usize = 128;
const SEND_TIMEOUT: Duration = Duration::from_secs(3);

pub struct MirrorSender {
    stream: TcpStream,
    cipher: Aes128Ctr,
    width: u32,
    height: u32,
    /// Payload of the codec packet.
    codec_payload: Option<Vec<u8>>,
    /// Packets of the current frame; reused.
    out: Vec<u8>,
    started: bool,
    bytes: u64,
    /// How long after its capture the receiver shows a frame.
    pub latency: Duration,
}

impl MirrorSender {
    /// Connect to the mirror data port from the stream SETUP.
    pub fn connect(
        addr: SocketAddr,
        session_key: &[u8; 16],
        stream_connection_id: u64,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let stream = TcpStream::connect_timeout(&addr, SEND_TIMEOUT)
            .with_context(|| format!("cannot connect to mirror port {addr}"))?;
        stream.set_nodelay(true)?;
        stream.set_write_timeout(Some(SEND_TIMEOUT))?;
        Ok(Self {
            stream,
            cipher: video_cipher(session_key, stream_connection_id),
            width,
            height,
            codec_payload: None,
            out: Vec::with_capacity(FRAME_BUFFER),
            started: false,
            bytes: 0,
            latency: Duration::ZERO,
        })
    }

    /// Bytes sent so far (headers included).
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Send a frame. Frames before the first keyframe are dropped; each
    /// keyframe is preceded by a codec packet. Returns whether it was sent.
    pub fn send(&mut self, frame: &VideoFrame) -> Result<bool> {
        if let Some(cd) = &frame.codec_data {
            self.codec_payload = Some(codec_payload(frame.codec, cd, self.width, self.height)?);
        }
        if !self.started && !frame.keyframe {
            return Ok(false);
        }
        let Some(codec) = &self.codec_payload else {
            bail!("video frame before codec data")
        };
        let ts = clock::q32(frame.time + self.latency);
        let out = &mut self.out;
        out.clear();
        if frame.keyframe {
            out.extend_from_slice(&codec_header(codec.len(), ts, self.width, self.height));
            out.extend_from_slice(codec);
        }
        let filler = filler(frame.codec, frame.data.len());
        let len = filler.len() + frame.data.len();
        out.extend_from_slice(&frame_header(len, ts, frame.keyframe));
        let payload = out.len();
        out.extend_from_slice(filler);
        out.extend_from_slice(&frame.data);
        self.cipher.apply_keystream(&mut out[payload..]);
        self.stream
            .write_all(out)
            .context("cannot send video (receiver gone?)")?;
        self.bytes += out.len() as u64;
        self.started = true;
        Ok(true)
    }
}

/// Codec packet payload: the `avcC` record as is, or for H.265 an ISO
/// `hvc1` sample entry around the `hvcC` record. UxPlay reads the latter at
/// fixed offsets: `hvc1` at 4, then the VPS, SPS and PPS arrays from 0x75,
/// one NAL unit each, shorter than 256 bytes.
fn codec_payload(codec: Codec, record: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    if codec == Codec::H264 {
        return Ok(record.to_vec());
    }
    let sets = parameter_sets(codec, record)?;
    let types: Vec<u8> = sets.iter().map(|s| codec.nal_type(s[0])).collect();
    if types != [32, 33, 34] {
        bail!("hvcC record must hold one VPS, SPS and PPS, has NAL types {types:?}");
    }
    let mut hvcc = record[..22].to_vec();
    hvcc.push(3);
    for (ps, t) in sets.iter().zip(types) {
        if ps.len() > 255 {
            bail!(
                "H.265 parameter set too long for UxPlay ({} bytes)",
                ps.len()
            );
        }
        hvcc.extend_from_slice(&[0x80 | t, 0, 1, 0, ps.len() as u8]);
        hvcc.extend_from_slice(ps);
    }
    let mut e = Vec::with_capacity(94 + hvcc.len());
    e.extend_from_slice(&((94 + hvcc.len()) as u32).to_be_bytes());
    e.extend_from_slice(b"hvc1");
    e.extend_from_slice(&[0; 6]); // reserved
    e.extend_from_slice(&1u16.to_be_bytes()); // data reference index
    e.extend_from_slice(&[0; 16]); // pre-defined, reserved
    e.extend_from_slice(&(width as u16).to_be_bytes());
    e.extend_from_slice(&(height as u16).to_be_bytes());
    e.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi
    e.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    e.extend_from_slice(&[0; 4]); // reserved
    e.extend_from_slice(&1u16.to_be_bytes()); // frame count
    e.extend_from_slice(&[0; 32]); // compressor name
    e.extend_from_slice(&0x18u16.to_be_bytes()); // depth
    e.extend_from_slice(&(-1i16).to_be_bytes());
    e.extend_from_slice(&((8 + hvcc.len()) as u32).to_be_bytes());
    e.extend_from_slice(b"hvcC");
    e.extend_from_slice(&hvcc);
    Ok(e)
}

/// What to send before the data of a frame. UxPlay (1.74) garbles payloads
/// that are shorter than the rest of an AES block, up to 15 bytes, and some
/// encoders need no more for a picture that stands still. An SEI message with
/// filler makes them long enough, decoders ignore it.
fn filler(codec: Codec, len: usize) -> &'static [u8] {
    match codec {
        _ if len >= 16 => &[],
        Codec::H264 => b"\0\0\0\x0c\x06\x03\x08\xff\xff\xff\xff\xff\xff\xff\xff\x80",
        Codec::H265 => b"\0\0\0\x0d\x4e\x01\x03\x08\xff\xff\xff\xff\xff\xff\xff\xff\x80",
    }
}

fn video_cipher(session_key: &[u8; 16], id: u64) -> Aes128Ctr {
    let derive = |label: &str| sha512_16(format!("{label}{id}").as_bytes(), session_key);
    let (key, iv) = (derive("AirPlayStreamKey"), derive("AirPlayStreamIV"));
    Aes128Ctr::new_from_slices(&key, &iv).expect("16-byte key and iv")
}

fn frame_header(len: usize, ts: u64, keyframe: bool) -> [u8; HEADER] {
    let mut h = [0u8; HEADER];
    h[0..4].copy_from_slice(&(len as u32).to_le_bytes());
    h[4] = 0x00;
    h[5] = if keyframe { 0x10 } else { 0x00 };
    h[8..16].copy_from_slice(&ts.to_le_bytes());
    h
}

fn codec_header(len: usize, ts: u64, width: u32, height: u32) -> [u8; HEADER] {
    let mut h = [0u8; HEADER];
    h[0..4].copy_from_slice(&(len as u32).to_le_bytes());
    h[4..8].copy_from_slice(&[0x01, 0x00, 0x16, 0x01]);
    h[8..16].copy_from_slice(&ts.to_le_bytes());
    let (w, hh) = ((width as f32).to_le_bytes(), (height as f32).to_le_bytes());
    for at in [16, 40, 56] {
        h[at..at + 4].copy_from_slice(&w);
        h[at + 4..at + 8].copy_from_slice(&hh);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hex::encode as hex;
    use std::io::Read;
    use std::net::{Ipv4Addr, TcpListener};

    // reference computed with Python hashlib / cryptography
    #[test]
    fn key_stream_is_continuous() {
        let key: [u8; 16] = std::array::from_fn(|i| i as u8);
        let mut c = video_cipher(&key, 1234567890);
        let (mut a, mut b) = ([0u8; 10], [0u8; 30]);
        c.apply_keystream(&mut a);
        c.apply_keystream(&mut b);
        assert_eq!(hex(&a), "d0c7633c0a28e96511d6");
        assert_eq!(
            hex(&b),
            "c1eb6809a173d5e8c89d3808d09edcbe3eefde99c7bd1b5dc3d108dfb126"
        );
    }

    #[test]
    fn headers() {
        let h = frame_header(0x01020304, 0x1122334455667788, true);
        assert_eq!(
            h[..16],
            [
                4, 3, 2, 1, 0, 0x10, 0, 0, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11
            ]
        );
        assert!(h[16..].iter().all(|&b| b == 0));
        assert_eq!(frame_header(1, 0, false)[5], 0);
        let c = codec_header(20, 0, 1920, 1080);
        assert_eq!(c[4..8], [1, 0, 0x16, 1]);
        for at in [16, 40, 56] {
            assert_eq!(
                f32::from_le_bytes(c[at..at + 4].try_into().unwrap()),
                1920.0
            );
            assert_eq!(
                f32::from_le_bytes(c[at + 4..at + 8].try_into().unwrap()),
                1080.0
            );
        }
        assert!(c[48..56].iter().all(|&b| b == 0), "no offset");
    }

    #[test]
    fn tiny_frames_get_filler() {
        assert!(filler(Codec::H264, 16).is_empty());
        for (codec, sei) in [(Codec::H264, 6), (Codec::H265, 39)] {
            let filler = filler(codec, 15);
            assert!(filler.len() >= 16);
            let nals: Vec<_> = crate::media::bitstream::nal_units(filler).collect();
            assert_eq!(nals.len(), 1);
            assert_eq!(nals[0].len() + 4, filler.len());
            assert_eq!(codec.nal_type(nals[0][0]), sei);
        }
    }

    #[test]
    fn no_heap_operations_while_sending() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut s = MirrorSender::connect(addr, &[3; 16], 42, 640, 360).unwrap();
        let (mut rx, _) = listener.accept().unwrap();
        let reader = std::thread::spawn(move || std::io::copy(&mut rx, &mut std::io::sink()));
        let mut frame = VideoFrame {
            codec: Codec::H264,
            data: vec![0xaa; 100_000],
            time: Duration::from_secs(1),
            keyframe: true,
            codec_data: Some(vec![1; 40]),
        };
        s.send(&frame).unwrap();
        frame.codec_data = None;
        let operations = crate::heap_count::heap_operations(|| {
            for i in 0..20 {
                frame.keyframe = i % 10 == 0;
                assert!(s.send(&frame).unwrap());
            }
        });
        assert_eq!(operations, 0);
        drop(s);
        reader.join().unwrap().unwrap();
    }

    #[test]
    fn sends_codec_packet_before_keyframes_and_skips_until_keyframe() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let key = [3u8; 16];
        let mut s =
            MirrorSender::connect(listener.local_addr().unwrap(), &key, 42, 640, 360).unwrap();
        let (mut rx, _) = listener.accept().unwrap();
        let avcc = vec![
            1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 2, 0x67, 0x64, 1, 0, 1, 0x68,
        ];
        let frame = |key: bool, cd: bool| VideoFrame {
            codec: Codec::H264,
            data: vec![0, 0, 0, 2, if key { 0x65 } else { 0x41 }, 0xaa],
            time: Duration::from_millis(1500),
            keyframe: key,
            codec_data: cd.then(|| avcc.clone()),
        };
        assert!(
            !s.send(&frame(false, true)).unwrap(),
            "dropped before the first keyframe"
        );
        assert!(s.send(&frame(true, false)).unwrap());
        assert!(s.send(&frame(false, false)).unwrap());
        drop(s);
        let mut all = Vec::new();
        rx.read_to_end(&mut all).unwrap();
        let filler = filler(Codec::H264, 6);
        let len = filler.len() + 6;
        assert_eq!(all.len(), 3 * HEADER + avcc.len() + 2 * len);
        // codec packet, unencrypted
        assert_eq!(all[4..8], [1, 0, 0x16, 1]);
        assert_eq!(all[HEADER..HEADER + avcc.len()], avcc[..]);
        assert_eq!(u64::from_le_bytes(all[8..16].try_into().unwrap()), 3 << 31); // 1.5 s
        // keyframe, then frame: payloads decrypt with one continuous key stream
        let k = HEADER + avcc.len();
        assert_eq!(all[k + 4..k + 6], [0, 0x10]);
        assert_eq!(all[k], len as u8);
        let f = k + HEADER + len;
        assert_eq!(all[f + 4..f + 6], [0, 0]);
        let mut payloads = [&all[k + HEADER..f], &all[f + HEADER..]].concat();
        video_cipher(&key, 42).apply_keystream(&mut payloads);
        let sent = [
            filler,
            &[0, 0, 0, 2, 0x65, 0xaa],
            filler,
            &[0, 0, 0, 2, 0x41, 0xaa],
        ];
        assert_eq!(payloads, sent.concat());
    }

    /// Parse like UxPlay (raop_rtp_mirror.c, codec packet with `hvc1`).
    #[test]
    fn hvc1_sample_entry_as_uxplay_reads_it() {
        let hvcc = crate::media::bitstream::tests::hvcc();
        let p = codec_payload(Codec::H265, &hvcc, 640, 360).unwrap();
        assert_eq!(&p[4..8], b"hvc1");
        assert_eq!(
            u32::from_be_bytes(p[..4].try_into().unwrap()) as usize,
            p.len()
        );
        assert_eq!(&p[90..94], b"hvcC");
        let sets = parameter_sets(Codec::H265, &hvcc).unwrap();
        let mut at = 0x75;
        for (start, ps) in [[0xa0, 0, 1, 0], [0xa1, 0, 1, 0], [0xa2, 0, 1, 0]]
            .iter()
            .zip(sets)
        {
            assert_eq!(&p[at..at + 4], start);
            let len = u16::from_be_bytes([p[at + 3], p[at + 4]]) as usize;
            assert_eq!(&p[at + 5..at + 5 + len], ps);
            at += 5 + len;
        }
        assert_eq!(at, p.len());
    }
}
