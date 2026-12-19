//! What UxCast needs from the operating system, apart from screen and sound
//! (see `media`) and the panel icon (see `tray`). Every system offers the same
//! functions.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(not(any(target_os = "linux", windows)))]
compile_error!("UxCast supports only Linux and Windows so far");
