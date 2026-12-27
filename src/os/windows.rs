//! Windows: Win32 API, %APPDATA%.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SUCCESS, HANDLE};
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY, RegGetValueW,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, OpenInputDesktop,
};
use windows_sys::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
use windows_sys::core::BOOL;

/// The clock GStreamer's system clock uses: QueryPerformanceCounter.
pub fn monotonic_time() -> Duration {
    static FREQUENCY: OnceLock<u64> = OnceLock::new();
    let frequency = *FREQUENCY.get_or_init(|| {
        let mut f = 0;
        // SAFETY: valid pointer; cannot fail since Windows XP
        unsafe { QueryPerformanceFrequency(&mut f) };
        f as u64
    });
    let mut count = 0;
    // SAFETY: valid pointer; cannot fail since Windows XP
    unsafe { QueryPerformanceCounter(&mut count) };
    // Rounded down like gst_util_uint64_scale in GStreamer
    let nanos = u128::from(count as u64) * 1_000_000_000 / u128::from(frequency);
    Duration::from_nanos(nanos as u64)
}

/// Whether the screen shows what programs must not see: the lock screen or a
/// request for administrator rights.
pub fn screen_locked() -> bool {
    // SAFETY: plain values; the desktop is closed again
    unsafe {
        let desktop = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if desktop.is_null() {
            return io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED as i32);
        }
        CloseDesktop(desktop);
    }
    false
}

static STOP: OnceLock<fn()> = OnceLock::new();

/// Time the console waits for us before it ends the process anyway (5 s).
const CLOSE_GRACE: Duration = Duration::from_secs(4);

unsafe extern "system" fn on_console_event(event: u32) -> BOOL {
    if let Some(stop) = STOP.get() {
        stop();
    }
    if !matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
        // Closed window, logoff, shutdown: the process ends when this
        // returns, so give the receiver time to hear the goodbye.
        // `exit_now` ends the process earlier.
        std::thread::sleep(CLOSE_GRACE);
    }
    1
}

/// Call `stop` on Ctrl+C or when the process is asked to end, in a thread of
/// Windows for this.
pub fn on_stop_request(stop: fn()) {
    let _ = STOP.set(stop);
    // SAFETY: the handler only reads an initialised `OnceLock`
    unsafe { SetConsoleCtrlHandler(Some(on_console_event), 1) };
}

/// End the process at once, without exit handlers (they might hang).
pub fn exit_now(code: i32) -> ! {
    // SAFETY: no further code of this process runs
    unsafe { TerminateProcess(GetCurrentProcess() as HANDLE, code as u32) };
    unreachable!("TerminateProcess returned")
}

/// Identifies this machine; empty if unknown.
pub fn machine_id() -> Vec<u8> {
    let key = "SOFTWARE\\Microsoft\\Cryptography";
    registry_text(HKEY_LOCAL_MACHINE, key, "MachineGuid")
        .unwrap_or_default()
        .into_bytes()
}

/// A text of the registry (its 64-bit view), up to 1023 characters.
pub fn registry_text(root: HKEY, key: &str, name: &str) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut size = std::mem::size_of_val(&buf) as u32;
    // SAFETY: zero-terminated strings; `size` is the buffer's size in bytes
    let rc = unsafe {
        RegGetValueW(
            root,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    let chars = (size as usize / 2).saturating_sub(1); // without the zero
    (rc == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&buf[..chars]))
}

pub fn host_name() -> Option<String> {
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    // SAFETY: `len` is the buffer's size in characters
    let ok = unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut len) };
    (ok != 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
}

/// Where programs keep the user's settings.
pub fn config_home() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Create a directory and its parents that only the user can open. In the
/// user's profile (see [`config_home`]), new directories inherit that.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Open a file; if that creates it, only the user can read it. Like
/// [`create_private_dir`], this relies on the rights of the user's profile.
pub fn open_private(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    options.open(path)
}

/// Text as Windows takes it, with a zero at the end.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_id_is_a_guid() {
        let id = String::from_utf8(machine_id()).unwrap();
        assert_eq!(id.len(), 36, "{id}");
        assert_eq!(id.matches('-').count(), 4, "{id}");
    }

    #[test]
    fn host_name_is_known() {
        assert!(host_name().is_some_and(|n| !n.is_empty()));
    }
}
