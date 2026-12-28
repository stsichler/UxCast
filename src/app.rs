//! The functions that the Android app calls (`Native.kt`). The app runs a
//! `cast --json` like other graphical interfaces, but in its own process: only
//! there may it capture the screen.

use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, Ordering::Relaxed};
use std::time::Duration;

use clap::FromArgMatches;

use crate::media;

#[link(name = "android")]
unsafe extern "C" {
    fn ANativeWindow_toSurface(env: *mut c_void, window: *mut c_void) -> *mut c_void;
}

/// The arguments, one per line; the app sets it before [`run`].
const ARGUMENTS: &str = "UXCAST_ARGUMENTS";

/// How long the app's threads wait each time.
const PATIENCE: Duration = Duration::from_secs(1);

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

/// Size of the surface that [`surface`] returned last; width in the upper half.
static SIZE: AtomicI32 = AtomicI32::new(0);

/// Wait up to a second for a capture that needs the screen. Returns its
/// `Surface`, or null.
#[unsafe(export_name = "Java_io_github_stsichler_uxcast_Native_nextSurface")]
extern "C" fn surface(env: *mut c_void, _class: *mut c_void) -> *mut c_void {
    let Some((surface, (width, height))) = media::next_surface(PATIENCE) else {
        return std::ptr::null_mut();
    };
    SIZE.store((width << 16 | height) as i32, Relaxed);
    // SAFETY: `env` is of this thread; Java's surface has its own reference to
    // the window
    unsafe { ANativeWindow_toSurface(env, surface.as_ptr().cast()) }
}

#[unsafe(export_name = "Java_io_github_stsichler_uxcast_Native_surfaceSize")]
extern "C" fn surface_size(_env: *mut c_void, _class: *mut c_void) -> i32 {
    SIZE.load(Relaxed)
}

/// The size of the screen, or of what else is captured, as it is held now.
#[unsafe(export_name = "Java_io_github_stsichler_uxcast_Native_setScreenSize")]
extern "C" fn screen_size(_env: *mut c_void, _class: *mut c_void, width: i32, height: i32) {
    media::set_screen_size(width.max(0) as u32, height.max(0) as u32);
}

/// Whether to send black instead of the screen.
#[unsafe(export_name = "Java_io_github_stsichler_uxcast_Native_setHidden")]
extern "C" fn hidden(_env: *mut c_void, _class: *mut c_void, hidden: u8) {
    media::set_hidden(hidden != 0);
}

/// Wait up to a second until sound is wanted. Returns whether it is.
#[unsafe(export_name = "Java_io_github_stsichler_uxcast_Native_soundWanted")]
extern "C" fn sound_wanted(_env: *mut c_void, _class: *mut c_void) -> u8 {
    media::sound_wanted_within(PATIENCE).into()
}
