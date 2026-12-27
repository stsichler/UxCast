//! AirPlay protocol towards UxPlay in open mode (`-open`): RTSP control
//! connection, pairing, timing and session setup. No FairPlay.

mod audio;
mod mirror;
mod pairing;
mod plist;
mod rtsp;
mod session;
mod srp;
mod timing;

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};

use aes::Aes128;
use anyhow::{Context, Result};
use sha2::{Digest, Sha512};

type Aes128Ctr = ctr::Ctr128BE<Aes128>;

pub use audio::AudioSender;
pub use mirror::MirrorSender;
pub use session::{Session, Target, Trust};

/// Random bytes from the operating system.
pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("no random numbers from the operating system");
    b
}

/// A socket with any free port to talk to `peer`.
pub fn udp_socket(peer: IpAddr) -> io::Result<UdpSocket> {
    let any: IpAddr = match peer {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    UdpSocket::bind((any, 0))
}

/// How AirPlay derives keys: the first 16 bytes of SHA-512.
fn sha512_16(label: &[u8], secret: &[u8]) -> [u8; 16] {
    let hash = Sha512::new()
        .chain_update(label)
        .chain_update(secret)
        .finalize();
    hash[..16].try_into().unwrap()
}

fn from_plist(body: &[u8]) -> Result<plist::Dictionary> {
    plist::read(body).context("reply is not a binary plist")
}
