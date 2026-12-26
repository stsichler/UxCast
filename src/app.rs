//! The functions that the Android app calls (`Native.kt`). The app runs a
//! `cast --json` like other graphical interfaces, but in its own process: only
//! there may it capture the screen.

use std::ffi::c_void;
use std::time::Duration;

use clap::FromArgMatches;

use crate::media::{Surface, next_surface};

#[link(name = "android")]
unsafe extern "C" {
    fn ANativeWindow_toSurface(env: *mut c_void, window: *mut c_void) -> *mut c_void;
}

/// The arguments, one per line; the app sets it before [`run`].
const ARGUMENTS: &str = "UXCAST_ARGUMENTS";

/// Do what the arguments say. Returns the exit code.
#[unsafe(export_name = "Java_io_github_stsichler_uxcast_Native_run")]
extern "C" fn run(_env: *mut c_void, _class: *mut c_void) -> i32 {
    let arguments = std::env::var(ARGUMENTS).unwrap_or_default();
    let arguments = std::iter::once("uxcast").chain(arguments.lines());
    let cli = crate::cli()
        .try_get_matches_from(arguments)
        .and_then(|matches| crate::Cli::from_arg_matches(&matches));
    match cli {
        Ok(cli) => crate::run_and_report(cli),
        Err(e) => {
            eprintln!("{e}");
            2
        }
    }
}

/// Wait up to a second for an encoder that needs the screen. Returns its
/// `Surface`, or null.
#[unsafe(export_name = "Java_io_github_stsichler_uxcast_Native_nextSurface")]
extern "C" fn surface(env: *mut c_void, _class: *mut c_void) -> *mut c_void {
    match next_surface(Duration::from_secs(1)) {
        // SAFETY: `env` is of this thread; Java's surface has its own
        // reference to the window
        Some(s) => unsafe { ANativeWindow_toSurface(env, Surface::as_ptr(&s).cast()) },
        None => std::ptr::null_mut(),
    }
}
