//! What UxCast needs from the operating system, apart from screen and sound
//! (see `media`) and the panel icon (see `tray`). Every system offers the same
//! functions.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(not(target_os = "linux"))]
compile_error!("UxCast supports only Linux so far");
