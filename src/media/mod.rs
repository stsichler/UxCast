//! Encoded screen and captured sound: H.264/H.265 video, PCM audio for ALAC.
//!
//! What all ways to capture and encode have in common is here: settings,
//! choice of the encoder, and bringing the data into the form that AirPlay
//! needs. The rest is in a `backend`: GStreamer (`gst`) on Linux, Windows' own
//! means (`native`) on Windows, or there with the feature `gstreamer` also
//! `gst`; `android` on Android. A backend offers:
//!
//! - `init`, and `Encoder`: the encoders to choose from;
//! - `open`: the ways (`Attempt`) to capture and encode the screen
//!   (`Capture`), best first;
//! - `Video` and `Audio`: running streams, whose `next` returns a `Unit` with
//!   `data`, `time` and `keyframe`.
//!
//! While streaming, our code works on preallocated buffers only; tests check
//! that there are no heap operations per frame.

pub mod alac;
#[cfg(target_os = "android")]
mod android;
mod audio;
pub mod bitstream;
#[cfg(not(gst))]
mod frames;
#[cfg(gst)]
mod gst;
mod h264;
#[cfg(any(test, not(gst)))]
mod h265;
#[cfg(windows)]
mod monitors;
#[cfg(all(windows, not(gst)))]
mod native;
#[cfg(windows)]
mod screen_clock;
pub mod sources;
#[cfg(not(gst))]
mod tone;
mod video;
#[cfg(windows)]
mod windows_list;

#[cfg(target_os = "android")]
use android as backend;
#[cfg(gst)]
use gst as backend;
#[cfg(all(test, gst))]
use gst::missing;
#[cfg(all(windows, not(gst)))]
use native as backend;

// Only `native` needs them, but Cargo cannot leave them out with a feature
#[cfg(all(windows, gst))]
use {windows as _, windows_core as _};

#[cfg(target_os = "android")]
pub use android::{next_surface, set_screen_size, sound_wanted_within};
pub use audio::{AudioConfig, AudioFrame, AudioSource, AudioStream};
#[cfg(not(windows))]
pub use backend::list_sources;
pub use backend::{Encoder, init};
pub use bitstream::{Codec, parameter_sets, write_annex_b};
#[cfg(windows)]
pub use monitors::list_sources;
pub use video::{
    CodecChoice, FRAME_BUFFER, VideoConfig, VideoFrame, VideoSource, VideoStream, Zoom,
};
