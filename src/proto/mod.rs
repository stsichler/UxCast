//! AirPlay protocol towards UxPlay in open mode (`-open`): RTSP control
//! connection, pairing, timing and session setup. No FairPlay.

mod audio;
mod mirror;
mod pairing;
mod rtsp;
mod session;
mod timing;

pub use audio::AudioSender;
pub use mirror::MirrorSender;
pub use session::{Session, Target};

/// Random bytes from the operating system.
fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("no random numbers from the operating system");
    b
}
