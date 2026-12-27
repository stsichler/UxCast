//! Sound of the device: only Java can capture it, so the app writes it into a
//! pipe, in pieces of [`PIECE`] bytes with their time.

use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::media::alac::{CHANNELS, SAMPLE_RATE};
use crate::media::audio::{AudioConfig, AudioSource};
use crate::media::frames::{Pool, Unit};
use crate::media::tone::Tone;

/// The app puts the number of the pipe's end here.
const PIPE: &str = "UXCAST_SOUND";

/// 10 ms, as in `Sound.kt`.
const PIECE: usize = SAMPLE_RATE as usize / 100 * CHANNELS * 2;

/// Before each piece: when its first sample was played, in nanoseconds.
const TIME: usize = 8;

/// Only one piece is in use at a time; a spare one.
const BUFFERS: usize = 2;

static WANTED: Mutex<bool> = Mutex::new(false);
static CHANGED: Condvar = Condvar::new();

/// Wait until sound is wanted, at most for `timeout`. Returns whether it is.
pub fn wanted_within(timeout: Duration) -> bool {
    let lock = WANTED.lock().unwrap_or_else(|e| e.into_inner());
    let waited = CHANGED.wait_timeout_while(lock, timeout, |wanted| !*wanted);
    *waited.unwrap_or_else(|e| e.into_inner()).0
}

enum Source {
    App(File),
    Test(Tone),
}

pub struct Audio {
    source: Source,
    pool: Pool,
    /// Never set: the caller itself holds the buffers.
    stop: AtomicBool,
}

impl Audio {
    pub fn start(cfg: &AudioConfig) -> Result<Self> {
        let source = match cfg.source {
            AudioSource::Test => Source::Test(Tone::start()),
            AudioSource::Monitor => {
                let pipe: Option<RawFd> = std::env::var(PIPE).ok().and_then(|n| n.parse().ok());
                let pipe = pipe.context("only the app can capture the sound of Android")?;
                let mut wanted = WANTED.lock().unwrap_or_else(|e| e.into_inner());
                if std::mem::replace(&mut *wanted, true) {
                    bail!("the sound is already in use");
                }
                CHANGED.notify_all();
                // SAFETY: the app left it to us, and this happens only once
                Source::App(unsafe { File::from_raw_fd(pipe) })
            }
        };
        Ok(Self {
            source,
            pool: Pool::new(BUFFERS, PIECE),
            stop: AtomicBool::new(false),
        })
    }

    /// Next piece of sound, or `None` after `timeout`.
    pub fn next(&mut self, timeout: Duration) -> Result<Option<Unit>> {
        let (pool, stop) = (&self.pool, &self.stop);
        let unit = |data: &[u8], time| pool.unit(data, time, false, stop);
        let pipe = match &mut self.source {
            Source::Test(tone) => return Ok(tone.next(timeout, std::thread::sleep, unit)),
            Source::App(pipe) => pipe,
        };
        if !readable_within(pipe, timeout)? {
            return Ok(None);
        }
        let mut data = [0; TIME + PIECE];
        // Pieces are written at once, so this does not wait
        pipe.read_exact(&mut data)
            .context("Android stopped the capture of sound")?;
        let (time, samples) = data.split_at(TIME);
        let time = i64::from_le_bytes(time.try_into()?);
        Ok(unit(samples, Duration::from_nanos(time.max(0) as u64)))
    }

    /// Android tells when sound is mixed, not when it is heard.
    pub fn output_delay(&mut self) -> Duration {
        Duration::ZERO
    }
}

fn readable_within(pipe: &File, timeout: Duration) -> Result<bool> {
    let mut poll = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid structure
    match unsafe { libc::poll(&mut poll, 1, timeout.as_millis() as i32) } {
        0 => Ok(false),
        1.. => Ok(true),
        _ => {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                return Ok(false);
            }
            Err(error).context("cannot wait for sound")
        }
    }
}
