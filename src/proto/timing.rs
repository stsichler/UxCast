//! Timing port: answers the receiver's NTP-style time requests (UDP), so it
//! can map sender timestamps to its own clock.
//!
//! Request (32 bytes): `80 d2 ..`, sender time T1 at offset 24.
//! Reply (32 bytes): `80 d3 ..`, T1 at 8, receive time at 16, send time at 24.

use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::clock;

pub struct TimingServer {
    sock: Arc<UdpSocket>,
    port: u16,
    stop: Arc<AtomicBool>,
    answered: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl TimingServer {
    pub fn start(bind: IpAddr) -> Result<Self> {
        let sock = UdpSocket::bind((bind, 0)).context("cannot open timing port")?;
        let sock = Arc::new(sock);
        sock.set_read_timeout(Some(Duration::from_millis(200)))?;
        let port = sock.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let answered = Arc::new(AtomicU64::new(0));
        let (s, a) = (stop.clone(), answered.clone());
        let requests = sock.clone();
        let thread = std::thread::Builder::new()
            .name("timing".into())
            .spawn(move || {
                let mut buf = [0u8; 128];
                while !s.load(Ordering::Relaxed) {
                    match requests.recv_from(&mut buf) {
                        Ok((n, from)) => {
                            let received = clock::ntp(clock::now());
                            let reply = reply(&buf[..n], received, clock::ntp(clock::now()));
                            if reply.is_some_and(|r| requests.send_to(&r, from).is_ok()) {
                                a.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        // Windows reports an earlier reply's "port
                        // unreachable" as ConnectionReset; a signal (e.g.
                        // SIGSTOP/SIGCONT) interrupts the wait
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::WouldBlock
                                    | ErrorKind::TimedOut
                                    | ErrorKind::ConnectionReset
                                    | ErrorKind::Interrupted
                            ) => {}
                        Err(e) => {
                            crate::status::warning!("timing port: {e}");
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            sock,
            port,
            stop,
            answered,
            thread: Some(thread),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Send the receiver's timing port an empty packet, which it ignores. A
    /// firewall on our side then takes its requests for replies and lets them
    /// in; requests until then are lost, but soon repeated.
    pub fn open_firewall(&self, receiver: SocketAddr) -> Result<()> {
        self.sock
            .send_to(&[], receiver)
            .context("cannot send to the receiver's timing port")?;
        Ok(())
    }

    /// Number of time requests answered.
    pub fn answered(&self) -> u64 {
        self.answered.load(Ordering::Relaxed)
    }
}

impl Drop for TimingServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn reply(request: &[u8], received: u64, sent: u64) -> Option<[u8; 32]> {
    if request.len() < 32 || request[1] & 0x7f != 0x52 {
        return None;
    }
    let mut r = [0u8; 32];
    r[0] = 0x80;
    r[1] = 0xd3;
    r[2..4].copy_from_slice(&request[2..4]);
    r[8..16].copy_from_slice(&request[24..32]);
    r[16..24].copy_from_slice(&received.to_be_bytes());
    r[24..32].copy_from_slice(&sent.to_be_bytes());
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn reply_format() {
        let mut req = [0u8; 32];
        req[..4].copy_from_slice(&[0x80, 0xd2, 0x00, 0x07]);
        req[24..32].copy_from_slice(&0x1122334455667788u64.to_be_bytes());
        let r = reply(&req, 0xaa, 0xbb).unwrap();
        assert_eq!(r[..4], [0x80, 0xd3, 0x00, 0x07]);
        assert_eq!(r[8..16], 0x1122334455667788u64.to_be_bytes());
        assert_eq!(r[16..24], 0xaau64.to_be_bytes());
        assert_eq!(r[24..32], 0xbbu64.to_be_bytes());
        assert!(reply(&req[..31], 0, 0).is_none());
        req[1] = 0xd3;
        assert!(reply(&req, 0, 0).is_none());
    }

    #[test]
    fn sends_first_from_the_timing_port() {
        let server = TimingServer::start(Ipv4Addr::LOCALHOST.into()).unwrap();
        let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let timeout = Some(Duration::from_secs(2));
        receiver.set_read_timeout(timeout).unwrap();
        server
            .open_firewall(receiver.local_addr().unwrap())
            .unwrap();
        let (n, from) = receiver.recv_from(&mut [0; 64]).unwrap();
        assert_eq!((n, from.port()), (0, server.port()));
    }

    #[test]
    fn answers_over_udp() {
        let server = TimingServer::start(Ipv4Addr::LOCALHOST.into()).unwrap();
        let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut req = [0u8; 32];
        req[..2].copy_from_slice(&[0x80, 0xd2]);
        sock.send_to(&req, (Ipv4Addr::LOCALHOST, server.port()))
            .unwrap();
        let mut buf = [0u8; 64];
        let (n, _) = sock.recv_from(&mut buf).unwrap();
        assert_eq!((n, buf[1]), (32, 0xd3));
        let t2 = u64::from_be_bytes(buf[16..24].try_into().unwrap());
        let t3 = u64::from_be_bytes(buf[24..32].try_into().unwrap());
        assert!(t3 >= t2 && t2 >= clock::ntp(Duration::ZERO));
        // counted right after sending
        for _ in 0..100 {
            if server.answered() == 1 {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("reply not counted");
    }
}
