//! Capture and encoding with Windows' own means: Desktop Duplication (for
//! windows: Windows.Graphics.Capture), the Direct3D 11 video processor, Media
//! Foundation encoders and WASAPI.
//!
//! A video stream runs a thread that takes the newest picture of the screen
//! at each frame time, scales it to NV12 in graphics memory and hands it to
//! the encoder (see [`video`]). Encoded frames reach the caller in buffers
//! from a fixed pool ([`super::frames`]).

mod audio;
mod cursor;
mod encoder;
mod marks;
mod scale;
mod screen;
mod shader;
mod video;
mod window;

pub use audio::Audio;
pub use encoder::Encoder;
pub use video::{Attempt, Capture, Video, open};

use std::os::windows::io::AsRawHandle;
use std::sync::OnceLock;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Result, anyhow};
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_NOSOCKET, MFStartup};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoIncrementMTAUsage, CoInitializeEx, CoUninitialize,
};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

/// Start COM and Media Foundation for the whole process; may be called more
/// than once.
pub fn init() -> Result<()> {
    static DONE: OnceLock<Result<(), String>> = OnceLock::new();
    let done = DONE.get_or_init(|| {
        // SAFETY: no pointers. The multithreaded apartment stays for the
        // life of the process, so every thread may use COM without joining.
        unsafe {
            CoIncrementMTAUsage().map_err(|e| format!("cannot start COM: {e}"))?;
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                .map_err(|e| format!("cannot start Media Foundation: {e}"))
        }
    });
    done.clone().map_err(|e| anyhow!(e))
}

/// Membership of this thread in the multithreaded apartment. Some encoders
/// (Intel H.264) fail on threads that are only implicitly in it.
struct ComThread;

impl ComThread {
    fn join() -> Result<Self> {
        // SAFETY: no pointers; undone on drop
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|e| anyhow!("cannot use COM: {e}"))?;
        Ok(Self)
    }
}

impl Drop for ComThread {
    fn drop(&mut self) {
        // SAFETY: after a successful CoInitializeEx on this thread
        unsafe { CoUninitialize() };
    }
}

/// Wait for the end of a thread, at most for `limit`; whether it ended. One
/// that hangs goes on without us.
fn join_within(thread: &JoinHandle<()>, limit: Duration) -> bool {
    // SAFETY: the handle is valid as long as `thread`
    let ended = unsafe { WaitForSingleObject(thread.as_raw_handle(), limit.as_millis() as u32) };
    ended == WAIT_OBJECT_0
}

/// Media Foundation time (100 ns units) of a time of [`crate::clock::now`].
fn mf_time(t: Duration) -> i64 {
    (t.as_nanos() / 100) as i64
}

/// Time of [`crate::clock::now`] of a Media Foundation time.
fn from_mf_time(t: i64) -> Duration {
    Duration::from_nanos(t.max(0) as u64 * 100)
}

/// Moves COM objects to another thread. Media Foundation and Direct3D 11
/// devices may be used from any thread of the multithreaded apartment; the
/// `windows` crate does not know that.
struct Agile<T>(T);

// SAFETY: see above; used only for such objects
unsafe impl<T> Send for Agile<T> {}
