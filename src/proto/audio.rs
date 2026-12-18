//! Audio stream: ALAC frames as RTP over UDP, AES-128-CBC encrypted, with
//! sync packets and resends on the control port.
//!
//! Data packet: `80 60 <seq:2> <rtp time:4> <ssrc:4>`, then the frame. Only
//! whole 16-byte blocks are encrypted; the IV restarts with every packet.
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

use super::random;
use crate::clock;
use crate::media::AudioFrame;
use crate::media::alac;

const SYNC_INTERVAL: Duration = Duration::from_secs(1);
const HEADER: usize = 12;
/// A data packet: header and one ALAC frame.
type Packet = [u8; HEADER + alac::FRAME_BYTES];
/// Packets kept for resends (~4 s of audio).
const HISTORY: usize = 512;
/// Sent packets by sequence number, oldest first; never grows.
type History = Mutex<VecDeque<(u16, Packet)>>;

pub struct AudioSender {
    data: UdpSocket,
    control: Arc<UdpSocket>,
    cipher: Aes128,
    iv: [u8; 16],
    seq: u16,
    rtp_base: u32,
    last_sync: Option<Instant>,
    history: Arc<History>,
    stop: Arc<AtomicBool>,
    resent: Arc<AtomicU64>,
    resend_thread: Option<JoinHandle<()>>,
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
        let any: SocketAddr = if data_addr.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        }
        .parse()?;
        let data = UdpSocket::bind(any).context("cannot open audio data socket")?;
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
            seq: u16::from_be_bytes(random()),
            rtp_base: u32::from_be_bytes(random()),
            last_sync: None,
            history,
            stop,
            resent,
            resend_thread: Some(resend_thread),
        })
    }

    /// Number of packets sent again on request.
    pub fn resent(&self) -> u64 {
        self.resent.load(Ordering::Relaxed)
    }

    pub fn send(&mut self, frame: &AudioFrame) -> Result<()> {
        let rtp = self.rtp_base.wrapping_add(frame.position as u32);
        if self.last_sync.is_none_or(|t| t.elapsed() >= SYNC_INTERVAL) {
            let first = self.last_sync.is_none();
            self.control
                .send(&sync_packet(first, rtp, clock::ntp(frame.time)))?;
            self.last_sync = Some(Instant::now());
        }
        let mut packet: Packet = [0; HEADER + alac::FRAME_BYTES];
        let (header, payload) = packet.split_first_chunk_mut::<HEADER>().unwrap();
        header[..2].copy_from_slice(&[0x80, 0x60]);
        header[2..4].copy_from_slice(&self.seq.to_be_bytes());
        header[4..8].copy_from_slice(&rtp.to_be_bytes()); // then the ssrc: 0
        let payload: &mut [u8; alac::FRAME_BYTES] =
            payload.try_into().expect("room for one ALAC frame");
        alac::encode(&frame.samples, payload);
        cbc_encrypt(&self.cipher, &self.iv, payload);
        self.data
            .send(&packet)
            .context("cannot send audio packet")?;
        let mut h = self.history.lock().unwrap();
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
        let h = history.lock().unwrap();
        for i in 0..count {
            let want = first.wrapping_add(i);
            if let Some((_, packet)) = h.iter().find(|(s, _)| *s == want) {
                let mut reply = [0; 4 + size_of::<Packet>()];
                reply[..2].copy_from_slice(&[0x80, 0xd6]);
                reply[2..4].copy_from_slice(&seq.to_be_bytes());
                reply[4..].copy_from_slice(packet);
                seq = seq.wrapping_add(1);
                if sock.send(&reply).is_ok() {
                    resent.fetch_add(1, Ordering::Relaxed);
                }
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
    use std::net::Ipv4Addr;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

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
    fn sync_packet_layout() {
        let p = sync_packet(true, 0x01020304, 0x1122334455667788);
        assert_eq!(p[..8], [0x90, 0xd4, 0, 4, 1, 2, 3, 4]);
        assert_eq!(p[8..16], 0x1122334455667788u64.to_be_bytes());
        assert_eq!(p[16..], (0x01020304u32 + 352).to_be_bytes());
        assert_eq!(sync_packet(false, 0, 0)[0], 0x80);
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
            samples: [0x1234; alac::FRAME_SAMPLES * 2],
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
        for i in 0..3u32 {
            let n = receiver_data.recv(&mut buf).unwrap();
            assert_eq!((n, buf[0], buf[1]), (12 + alac::FRAME_BYTES, 0x80, 0x60));
            seqs.push(u16::from_be_bytes([buf[2], buf[3]]));
            let rtp = u32::from_be_bytes(buf[4..8].try_into().unwrap());
            assert_eq!(rtp, sync_rtp.wrapping_add(i * 352));
            // last 4 bytes (1412 % 16) are clear: end of the ALAC frame
            let mut clear = [0; alac::FRAME_BYTES];
            alac::encode(&frame(0).samples, &mut clear);
            assert_eq!(buf[n - 4..n], clear[clear.len() - 4..]);
        }
        assert_eq!(seqs[1], seqs[0].wrapping_add(1));
        // ask for the second packet again
        let mut req = [0x80, 0xd5, 0, 1, 0, 0, 0, 1];
        req[4..6].copy_from_slice(&seqs[1].to_be_bytes());
        receiver_control.send_to(&req, from).unwrap();
        let n = receiver_control.recv(&mut buf).unwrap();
        assert_eq!((n, buf[1]), (4 + 12 + alac::FRAME_BYTES, 0xd6));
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
