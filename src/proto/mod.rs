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

use anyhow::{Context, Result};

pub use audio::AudioSender;
pub use mirror::MirrorSender;
pub use session::{Session, Target, Trust};

/// Random bytes from the operating system.
pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("no random numbers from the operating system");
    b
}

fn from_plist(body: &[u8]) -> Result<plist::Dictionary> {
    plist::read(body).context("reply is not a binary plist")
}
