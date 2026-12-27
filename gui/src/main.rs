//! The GUI: choose what to share with which receiver. The program
//! `uxcast` does the rest; this one only starts it (see [`cli`]).
//!
//! It is made with GTK or Slint, see `Cargo.toml`.

// No terminal on Windows
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod choices;
mod cli;
mod i18n;
mod search;
mod settings;
mod share;

#[cfg(not(slint_gui))]
#[path = "gtk/mod.rs"]
mod gui;
#[cfg(slint_gui)]
#[path = "slint/mod.rs"]
mod gui;

/// Name of the .desktop file.
#[cfg(not(windows))]
const APP_ID: &str = "io.github.stsichler.UxCast";

fn main() -> std::process::ExitCode {
    gui::run()
}
