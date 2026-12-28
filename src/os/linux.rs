//! Linux: libc, XDG directories. Android shares most of it.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

#[cfg(target_os = "android")]
use libc::__errno as errno_location;
#[cfg(target_os = "linux")]
use libc::__errno_location as errno_location;

/// The clock GStreamer's system clock uses: CLOCK_MONOTONIC.
pub fn monotonic_time() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid pointer to a timespec; CLOCK_MONOTONIC always exists on Linux
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    assert_eq!(rc, 0, "clock_gettime(CLOCK_MONOTONIC) failed");
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// Signals go through this pipe to a thread: little is allowed in a handler.
static SIGNALS: OnceLock<OwnedFd> = OnceLock::new();

extern "C" fn on_signal(_: libc::c_int) {
    if let Some(pipe) = SIGNALS.get() {
        // SAFETY: one valid byte; the interrupted code finds its `errno` again
        unsafe {
            let errno = *errno_location();
            libc::write(pipe.as_raw_fd(), [0u8].as_ptr().cast(), 1);
            *errno_location() = errno;
        }
    }
}

/// Call `stop` on Ctrl+C or when the process is asked to end, each time in a
/// thread for this.
pub fn on_stop_request(stop: fn()) {
    let mut ends = [0; 2];
    // SAFETY: room for two descriptors, which are ours if there is no error
    let (mut read, write) = unsafe {
        if libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return; // signals end the process at once, as usual
        }
        (File::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1]))
    };
    if SIGNALS.set(write).is_err() {
        return;
    }
    std::thread::spawn(move || {
        while read.read_exact(&mut [0]).is_ok() {
            stop();
        }
    });
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler reads an initialised `OnceLock` and calls `write`,
    // both of which are async-signal-safe
    unsafe {
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
}

/// End the process at once, without exit handlers (they might hang).
pub fn exit_now(code: i32) -> ! {
    // SAFETY: no further code of this process runs
    unsafe { libc::_exit(code) }
}

/// Identifies this machine; empty if unknown.
#[cfg(target_os = "linux")]
pub fn machine_id() -> Vec<u8> {
    std::fs::read("/etc/machine-id").unwrap_or_default()
}

#[cfg(target_os = "linux")]
pub fn host_name() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname").ok()
}

/// Where programs keep the user's settings.
pub fn config_home() -> Option<PathBuf> {
    let absolute = |var| {
        std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    absolute("XDG_CONFIG_HOME").or_else(|| Some(absolute("HOME")?.join(".config")))
}

/// Create a directory and its parents that only the user can open.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// Open a file; if that creates it, only the user can read it.
pub fn open_private(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    options.mode(0o600).open(path)
}

/// Whether this is a Wayland session (X11 capture would only see XWayland).
#[cfg(target_os = "linux")]
pub fn is_wayland_session() -> bool {
    match std::env::var("XDG_SESSION_TYPE") {
        Ok(t) => t == "wayland",
        Err(_) => std::env::var_os("WAYLAND_DISPLAY").is_some(),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    use super::*;

    #[test]
    fn private_files_are_private() {
        let name = format!("uxcast-os-test-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let file = dir.join("file");
        create_private_dir(&dir).unwrap();
        open_private(OpenOptions::new().append(true).create(true), &file).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let modes = (mode(&dir), mode(&file));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(modes, (0o700, 0o600));
    }

    #[test]
    fn signals_call_stop() {
        static CALLS: AtomicU32 = AtomicU32::new(0);
        on_stop_request(|| {
            CALLS.fetch_add(1, Ordering::Relaxed);
        });
        let start = Instant::now();
        for n in 1..=2 {
            // SAFETY: the signal has a handler
            unsafe { libc::raise(libc::SIGTERM) };
            while CALLS.load(Ordering::Relaxed) < n {
                assert!(start.elapsed() < Duration::from_secs(5), "signal {n}");
                std::thread::yield_now();
            }
        }
    }
}
