//! AirPlay protocol towards UxPlay in open mode (`-open`): RTSP control
//! connection, pairing, timing and session setup. No FairPlay.

mod audio;
mod mirror;
mod pairing;
mod rtsp;
mod session;
mod srp;
mod timing;

use anyhow::{Context, Result};
use plist::{Dictionary, Value};

pub use audio::AudioSender;
pub use mirror::MirrorSender;
pub use session::{Session, Target, Trust};

/// Random bytes from the operating system.
pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("no random numbers from the operating system");
    b
}

fn to_plist(d: Dictionary) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &Value::Dictionary(d))?;
    Ok(out)
}

fn from_plist(body: &[u8]) -> Result<Dictionary> {
    let v: Value = plist::from_bytes(body).context("reply is not a plist")?;
    v.into_dictionary().context("reply is not a dictionary")
}
