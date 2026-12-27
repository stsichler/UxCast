//! Audio stream: ALAC frames as RTP over UDP, AES-128-CBC encrypted, with
//! sync packets and resends on the control port.
//!
//! Data packet: `80 60 <seq:2> <rtp time:4> <ssrc:4>`, then the frame. Only
//! whole 16-byte blocks are encrypted; the IV restarts with every packet. So
//! that listeners learn nothing, frames are padded to whole blocks, differ
//! even if they sound equal ([`alac`]) and hide their size ([`Padding`]).
//! Sync packet (about once a second): `90|80 d4 00 04 <rtp:4> <ntp:8>
//! <next rtp:4>`: sample `rtp` belongs to sender time `ntp`.
//! Resend request: `80 d5 <seq:2> <first:2> <count:2>`; reply: `80 d6 <seq:2>`
//! followed by the original data packet.

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aes::Aes128;
use aes::cipher::{BlockCipherEncrypt, KeyInit};
use anyhow::{Context, Result};

use super::{random, udp_socket};
use crate::clock;
use crate::media::AudioFrame;
use crate::media::alac;
use crate::sync::lock;

const SYNC_INTERVAL: Duration = Duration::from_secs(1);
const HEADER: usize = 12;
/// Frame sizes are multiples of this. UxPlay ignores packets with 32 bytes.
const SIZE_STEP: usize = 128;
/// Packets until the size may shrink (~10 s).
const SIZE_HOLD: usize = 1250;

/// A data packet: header and one ALAC frame, padded with zeros.
#[derive(Clone, Copy)]
struct Packet {
    data: [u8; HEADER + alac::MAX_FRAME_BYTES],
    len: usize,
}

impl Packet {
    fn bytes(&self) -> &[u8] {
        &self.data[..self.len]
    }
}

/// Chooses the packet size. Compressed frames are the larger the louder it
/// is: their sizes would show a listener the rhythm of speech. So the size
/// grows when needed, but shrinks only every [`SIZE_HOLD`] packets.
#[derive(Default)]
struct Padding {
    size: usize,
    /// Largest size needed since the last decision.
    needed: usize,
    packets: usize,
}

impl Padding {
    /// Size of a packet's payload for a frame of `len` bytes.
    fn size(&mut self, len: usize) -> usize {
        let need = len.next_multiple_of(SIZE_STEP).min(alac::MAX_FRAME_BYTES);
        self.needed = self.needed.max(need);
        self.size = self.size.max(need);
        let size = self.size;
        self.packets += 1;
        if self.packets == SIZE_HOLD {
            *self = Self {
                size: self.needed,
                ..Self::default()
            };
        }
        size
    }
}

/// Packets kept for resends (~4 s of audio).
const HISTORY: usize = 512;
/// Sent packets with their sequence numbers, which follow each other, oldest
/// first; never grows.
type History = Mutex<VecDeque<(u16, Packet)>>;

/// A copy of the packet with this number: sending must not wait while it is
/// sent again.
fn kept(history: &History, number: u16) -> Option<Packet> {
    let history = lock(history);
    let (oldest, _) = history.front()?;
    let (_, packet) = history.get(usize::from(number.wrapping_sub(*oldest)))?;
    Some(*packet)
}

pub struct AudioSender {
    data: UdpSocket,
    control: Arc<UdpSocket>,
    cipher: Aes128,
    iv: [u8; 16],
    encoder: alac::Encoder,
    padding: Padding,
    bytes: u64,
    seq: u16,
    rtp_base: u32,
    last_sync: Option<Instant>,
    history: Arc<History>,
    stop: Arc<AtomicBool>,
    resent: Arc<AtomicU64>,
    resend_thread: Option<JoinHandle<()>>,
    /// How long after its capture the receiver plays the sound.
    pub latency: Duration,
}

impl AudioSender {
    /// `control` is the socket whose port was given in SETUP; `data_addr` and
    /// `control_addr` are the receiver's ports from the SETUP reply.
    pub fn new(
        control: UdpSocket,
        data_addr: SocketAddr,
        control_addr: SocketAddr,
        key: &[u8; 16],
        iv: &[u8; 16],
    ) -> Result<Self> {
        let data = udp_socket(data_addr.ip()).context("cannot open audio data socket")?;
        data.connect(data_addr)?;
        control.connect(control_addr)?;
        control.set_read_timeout(Some(Duration::from_millis(200)))?;
        let control = Arc::new(control);
        let history = Arc::new(Mutex::new(VecDeque::with_capacity(HISTORY)));
        let stop = Arc::new(AtomicBool::new(false));
        let resent = Arc::new(AtomicU64::new(0));
        let (c, h, s, r) = (
            control.clone(),
            history.clone(),
            stop.clone(),
            resent.clone(),
        );
        let resend_thread = std::thread::Builder::new()
            .name("audio-resend".into())
            .spawn(move || serve_resends(&c, &h, &s, &r))?;
        Ok(Self {
            data,
            control,
            cipher: Aes128::new_from_slice(key).expect("16-byte key"),
            iv: *iv,
            encoder: alac::Encoder::new(),
            padding: Padding::default(),
            bytes: 0,
            seq: u16::from_be_bytes(random()),
            rtp_base: u32::from_be_bytes(random()),
            last_sync: None,
            history,
            stop,
            resent,
            resend_thread: Some(resend_thread),
            latency: Duration::ZERO,
        })
    }

    /// Number of packets sent again on request.
    pub fn resent(&self) -> u64 {
        self.resent.load(Ordering::Relaxed)
    }

    /// Audio data sent, without resends.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn send(&mut self, frame: &AudioFrame) -> Result<()> {
        let rtp = self.rtp_base.wrapping_add(frame.position as u32);
        if self.last_sync.is_none_or(|t| t.elapsed() >= SYNC_INTERVAL) {
            let first = self.last_sync.is_none();
            let time = clock::ntp(frame.time + self.latency);
            self.control.send(&sync_packet(first, rtp, time))?;
            self.last_sync = Some(Instant::now());
        }
        let mut data = [0; HEADER + alac::MAX_FRAME_BYTES];
        let (header, payload) = data.split_first_chunk_mut::<HEADER>().unwrap();
        header[..2].copy_from_slice(&[0x80, 0x60]);
        header[2..4].copy_from_slice(&self.seq.to_be_bytes());
        header[4..8].copy_from_slice(&rtp.to_be_bytes()); // then the ssrc: 0
        let payload: &mut [u8; alac::MAX_FRAME_BYTES] =
            payload.try_into().expect("room for one ALAC frame");
        let len = self.encoder.encode(&frame.samples, payload);
        payload[len..].fill(0); // the encoder may leave something there
        let size = self.padding.size(len);
        cbc_encrypt(&self.cipher, &self.iv, &mut payload[..size]);
        let packet = Packet {
            data,
            len: HEADER + size,
        };
        self.data
            .send(packet.bytes())
            .context("cannot send audio packet")?;
        self.bytes += packet.len as u64;
        let mut h = lock(&self.history);
        if h.len() == HISTORY {
            h.pop_front();
        }
        h.push_back((self.seq, packet));
        self.seq = self.seq.wrapping_add(1);
        Ok(())
    }
}

impl Drop for AudioSender {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.resend_thread.take() {
            let _ = t.join();
        }
    }
}

fn sync_packet(first: bool, rtp: u32, ntp: u64) -> [u8; 20] {
    let mut p = [0u8; 20];
    p[..4].copy_from_slice(&[if first { 0x90 } else { 0x80 }, 0xd4, 0x00, 0x04]);
    p[4..8].copy_from_slice(&rtp.to_be_bytes());
    p[8..16].copy_from_slice(&ntp.to_be_bytes());
    let next = rtp.wrapping_add(alac::FRAME_SAMPLES as u32);
    p[16..20].copy_from_slice(&next.to_be_bytes());
    p
}

/// AES-128-CBC over the whole 16-byte blocks; a trailing partial block stays clear.
fn cbc_encrypt(cipher: &Aes128, iv: &[u8; 16], data: &mut [u8]) {
    let mut prev = *iv;
    for chunk in data.chunks_exact_mut(16) {
        let mut block = aes::Block::default();
        for (b, (d, p)) in block.iter_mut().zip(chunk.iter().zip(prev)) {
            *b = d ^ p;
        }
        cipher.encrypt_block(&mut block);
        chunk.copy_from_slice(&block);
        prev.copy_from_slice(&block);
    }
}

fn serve_resends(sock: &UdpSocket, history: &History, stop: &AtomicBool, resent: &AtomicU64) {
    let mut buf = [0u8; 64];
    let mut seq: u16 = 0;
    while !stop.load(Ordering::Relaxed) {
        let n = match sock.recv(&mut buf) {
            Ok(n) => n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            // e.g. ICMP port unreachable after the receiver went away
            Err(_) => continue,
        };
        let Some((first, count)) = resend_request(&buf[..n]) else {
            continue;
        };
        let numbers = (0..count).map(|i| first.wrapping_add(i));
        for packet in numbers.filter_map(|n| kept(history, n)) {
            let packet = packet.bytes();
            let mut reply = [0; 4 + HEADER + alac::MAX_FRAME_BYTES];
            let reply = &mut reply[..4 + packet.len()];
            reply[..2].copy_from_slice(&[0x80, 0xd6]);
            reply[2..4].copy_from_slice(&seq.to_be_bytes());
            reply[4..].copy_from_slice(packet);
            seq = seq.wrapping_add(1);
            if sock.send(reply).is_ok() {
                resent.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// `(first seq, count)` of a resend request.
fn resend_request(p: &[u8]) -> Option<(u16, u16)> {
    if p.len() < 8 || p[1] & 0x7f != 0x55 {
        return None;
    }
    let count = u16::from_be_bytes([p[6], p[7]]).min(HISTORY as u16);
    Some((u16::from_be_bytes([p[4], p[5]]), count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hex::encode as hex;
    use std::net::Ipv4Addr;

    // reference computed with Python cryptography (AES CBC over 32 of 37 bytes)
    #[test]
    fn cbc_partial_block_stays_clear() {
        let key: [u8; 16] = std::array::from_fn(|i| i as u8);
        let iv: [u8; 16] = std::array::from_fn(|i| 16 + i as u8);
        let mut data: Vec<u8> = (0..37).map(|i| (i * 7 % 256) as u8).collect();
        cbc_encrypt(&Aes128::new_from_slice(&key).unwrap(), &iv, &mut data);
        assert_eq!(
            hex(&data),
            "c22124e039f48dcc7d73e1718be3b6cdc2936054357c1310ca03f16336fb8b97e0e7eef5fc"
        );
    }

    #[test]
    fn packet_sizes_hide_the_loudness() {
        let mut p = Padding::default();
        assert_eq!(p.size(30), SIZE_STEP);
        assert_eq!(p.size(700), 768);
        for _ in 2..SIZE_HOLD {
            assert_eq!(p.size(30), 768);
        }
        // now only as large as needed in the last period, which was 768
        for _ in 0..SIZE_HOLD {
            assert_eq!(p.size(30), 768);
        }
        assert_eq!(p.size(30), SIZE_STEP);
        assert_eq!(p.size(1412), alac::MAX_FRAME_BYTES);
        assert_eq!(alac::MAX_FRAME_BYTES % 16, 0);
    }

    #[test]
    fn sync_packet_layout() {
        let p = sync_packet(true, 0x01020304, 0x1122334455667788);
        assert_eq!(p[..8], [0x90, 0xd4, 0, 4, 1, 2, 3, 4]);
        assert_eq!(p[8..16], 0x1122334455667788u64.to_be_bytes());
        assert_eq!(p[16..], (0x01020304u32 + 352).to_be_bytes());
        assert_eq!(sync_packet(false, 0, 0)[0], 0x80);
    }

    #[test]
    fn finds_kept_packets_by_number() {
        let packet = |len| Packet {
            data: [0; HEADER + alac::MAX_FRAME_BYTES],
            len,
        };
        // Numbers start again after 65535
        let numbers = [65534, 65535, 0, 1].into_iter().zip(1..);
        let history = Mutex::new(numbers.map(|(n, len)| (n, packet(len))).collect());
        let found = |n| kept(&history, n).map(|p| p.len);
        assert_eq!([65534, 0, 1].map(found), [Some(1), Some(3), Some(4)]);
        assert_eq!([65533, 2, 30000].map(found), [None; 3]);
        assert!(kept(&Mutex::default(), 0).is_none());
    }

    #[test]
    fn no_heap_operations_while_sending() {
        let lo = Ipv4Addr::LOCALHOST;
        let receiver = UdpSocket::bind((lo, 0)).unwrap();
        let addr = receiver.local_addr().unwrap();
        let control = UdpSocket::bind((lo, 0)).unwrap();
        let mut sender = AudioSender::new(control, addr, addr, &[7; 16], &[9; 16]).unwrap();
        let mut frame = AudioFrame {
            samples: [0x1234; alac::FRAME_SAMPLES * 2],
            position: 0,
            time: Duration::from_secs(100),
        };
        // more than the history holds
        let operations = crate::heap_count::heap_operations(|| {
            for _ in 0..HISTORY + 10 {
                sender.send(&frame).unwrap();
                frame.position += alac::FRAME_SAMPLES as u64;
            }
        });
        assert_eq!(operations, 0);
    }

    #[test]
    fn sends_packets_and_resends_on_request() {
        let lo = Ipv4Addr::LOCALHOST;
        let receiver_data = UdpSocket::bind((lo, 0)).unwrap();
        let receiver_control = UdpSocket::bind((lo, 0)).unwrap();
        for s in [&receiver_data, &receiver_control] {
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        }
        let our_control = UdpSocket::bind((lo, 0)).unwrap();
        let key = [7u8; 16];
        let mut sender = AudioSender::new(
            our_control,
            receiver_data.local_addr().unwrap(),
            receiver_control.local_addr().unwrap(),
            &key,
            &[9u8; 16],
        )
        .unwrap();
        let frame = |i: u64| AudioFrame {
            samples: [0; alac::FRAME_SAMPLES * 2],
            position: i * alac::FRAME_SAMPLES as u64,
            time: Duration::from_secs(100) + Duration::from_millis(8 * i),
        };
        for i in 0..3 {
            sender.send(&frame(i)).unwrap();
        }
        let mut buf = [0u8; 2048];
        // first a sync packet on the control port
        let (n, from) = receiver_control.recv_from(&mut buf).unwrap();
        assert_eq!((n, buf[0], buf[1]), (20, 0x90, 0xd4));
        let sync_rtp = u32::from_be_bytes(buf[4..8].try_into().unwrap());
        // three data packets with consecutive seq and rtp times
        let mut seqs = Vec::new();
        let mut payloads = std::collections::HashSet::new();
        for i in 0..3u32 {
            let n = receiver_data.recv(&mut buf).unwrap();
            assert_eq!((n, buf[0], buf[1]), (12 + SIZE_STEP, 0x80, 0x60));
            payloads.insert(buf[12..28].to_vec());
            seqs.push(u16::from_be_bytes([buf[2], buf[3]]));
            let rtp = u32::from_be_bytes(buf[4..8].try_into().unwrap());
            assert_eq!(rtp, sync_rtp.wrapping_add(i * 352));
        }
        assert_eq!(payloads.len(), 3, "equal sound must not look equal");
        assert_eq!(seqs[1], seqs[0].wrapping_add(1));
        // ask for the second packet again
        let mut req = [0x80, 0xd5, 0, 1, 0, 0, 0, 1];
        req[4..6].copy_from_slice(&seqs[1].to_be_bytes());
        receiver_control.send_to(&req, from).unwrap();
        let n = receiver_control.recv(&mut buf).unwrap();
        assert_eq!((n, buf[1]), (4 + 12 + SIZE_STEP, 0xd6));
        assert_eq!(buf[6..8], seqs[1].to_be_bytes());
        for _ in 0..100 {
            if sender.resent() == 1 {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("resend not counted");
    }
}
