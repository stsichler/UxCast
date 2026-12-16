//! Screen mirroring stream: H.264 over TCP to the receiver's mirror data port.
//!
//! Each packet is a 128-byte header plus payload. Header (little-endian):
//! payload size (u32), type (`00 00` frame, `00 10` keyframe, `01 00 16 01`
//! codec packet), timestamp (u64, Q32.32 sender time without the NTP epoch
//! shift). Codec packets carry the `avcC` record unencrypted and the picture
//! size as f32 at 16/20, 40/44 and 56/60. Frame payloads (AVCC access units)
//! are encrypted with one continuous AES-128-CTR key stream; key and IV are
//! SHA-512("AirPlayStreamKey" / "AirPlayStreamIV" ‖ decimal stream id ‖
//! session key), first 16 bytes.

use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use aes::Aes128;
use anyhow::{Context, Result, bail};
use ctr::cipher::{KeyIvInit, StreamCipher};
use sha2::{Digest, Sha512};

use crate::clock;
use crate::media::VideoFrame;

type Aes128Ctr = ctr::Ctr128BE<Aes128>;

const HEADER: usize = 128;
const SEND_TIMEOUT: Duration = Duration::from_secs(3);

pub struct MirrorSender {
    stream: TcpStream,
    cipher: Aes128Ctr,
    width: u32,
    height: u32,
    avcc: Option<Vec<u8>>,
    started: bool,
    bytes: u64,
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
            avcc: None,
            started: false,
            bytes: 0,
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
            self.avcc = Some(cd.clone());
        }
        if !self.started && !frame.keyframe {
            return Ok(false);
        }
        let Some(avcc) = &self.avcc else {
            bail!("video frame before codec data")
        };
        let ts = clock::q32(frame.time);
        let mut out = Vec::with_capacity(2 * HEADER + avcc.len() + frame.data.len());
        if frame.keyframe {
            out.extend_from_slice(&codec_header(avcc.len(), ts, self.width, self.height));
            out.extend_from_slice(avcc);
        }
        let mut payload = frame.data.clone();
        self.cipher.apply_keystream(&mut payload);
        out.extend_from_slice(&frame_header(payload.len(), ts, frame.keyframe));
        out.extend_from_slice(&payload);
        self.stream
            .write_all(&out)
            .context("cannot send video (receiver gone?)")?;
        self.bytes += out.len() as u64;
        self.started = true;
        Ok(true)
    }
}

fn video_cipher(session_key: &[u8; 16], id: u64) -> Aes128Ctr {
    let derive = |label: &str| -> [u8; 16] {
        let h = Sha512::new()
            .chain_update(format!("{label}{id}"))
            .chain_update(session_key)
            .finalize();
        h[..16].try_into().unwrap()
    };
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
    use std::io::Read;
    use std::net::{Ipv4Addr, TcpListener};

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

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
        assert_eq!(all.len(), 3 * HEADER + avcc.len() + 2 * 6);
        // codec packet, unencrypted
        assert_eq!(all[4..8], [1, 0, 0x16, 1]);
        assert_eq!(all[HEADER..HEADER + avcc.len()], avcc[..]);
        assert_eq!(u64::from_le_bytes(all[8..16].try_into().unwrap()), 3 << 31); // 1.5 s
        // keyframe, then frame: payloads decrypt with one continuous key stream
        let k = HEADER + avcc.len();
        assert_eq!(all[k + 4..k + 6], [0, 0x10]);
        let f = k + HEADER + 6;
        assert_eq!(all[f + 4..f + 6], [0, 0]);
        let mut payloads = [&all[k + HEADER..k + HEADER + 6], &all[f + HEADER..]].concat();
        video_cipher(&key, 42).apply_keystream(&mut payloads);
        assert_eq!(payloads, [0, 0, 0, 2, 0x65, 0xaa, 0, 0, 0, 2, 0x41, 0xaa]);
    }
}
