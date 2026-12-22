//! Encoded screen and captured sound: H.264/H.265 video, PCM audio for ALAC.
//!
//! What all ways to capture and encode have in common is here: settings,
//! choice of the encoder, and bringing the data into the form that AirPlay
//! needs. The rest is in a `backend`: GStreamer (`gst`, feature `gstreamer`),
//! or on Windows without it Windows' own means (`native`). A backend offers:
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
mod audio;
pub mod bitstream;
#[cfg(feature = "gstreamer")]
mod gst;
mod h264;
#[cfg(any(test, not(feature = "gstreamer")))]
mod h265;
#[cfg(all(windows, not(feature = "gstreamer")))]
mod native;
#[cfg(windows)]
mod screen_clock;
mod video;

#[cfg(feature = "gstreamer")]
use gst as backend;
#[cfg(all(test, feature = "gstreamer"))]
use gst::missing;
#[cfg(all(windows, not(feature = "gstreamer")))]
use native as backend;

#[cfg(not(any(windows, feature = "gstreamer")))]
compile_error!("this system needs the feature `gstreamer`");

pub use audio::{AudioConfig, AudioFrame, AudioSource, AudioStream};
pub use backend::{Encoder, init};
pub use bitstream::{Codec, parameter_sets, write_annex_b};
pub use video::{
    CodecChoice, FRAME_BUFFER, VideoConfig, VideoFrame, VideoSource, VideoStream, Zoom,
};
