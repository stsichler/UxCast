//! A small window to choose what to share with which receiver. The program
//! `uxcast` does the rest; this one only starts it (see [`cli`]).
//!
//! The window itself is made with GTK or Slint, see `Cargo.toml`.

// No terminal on Windows
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod choices;
mod cli;
mod i18n;
mod share;

#[cfg(not(slint_window))]
#[path = "gtk/mod.rs"]
mod window;
#[cfg(slint_window)]
#[path = "slint/mod.rs"]
mod window;

/// Name of the .desktop file.
#[cfg(not(windows))]
const APP_ID: &str = "io.github.stsichler.UxCast";

fn main() -> std::process::ExitCode {
    window::run()
}
