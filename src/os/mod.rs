//! What UxCast needs from the operating system, apart from screen and sound
//! (see `media`) and the panel icon (see `tray`). Every system offers the same
//! functions.

#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
pub use android::*;

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use linux::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
compile_error!("UxCast supports only Linux, Windows and Android so far");
