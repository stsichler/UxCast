//! Sets `gst` where GStreamer captures and encodes, and `software_encoders`
//! where x264 and OpenH264 are supported.
//!
//! Linux: exports the functions of `va_buffers.rs` and `memdup.rs` in
//! `src/media/gst/linux` from the executable, so that GStreamer calls them instead
//! of the originals.
//!
//! Windows: gives the executable its icon.

#[path = "packaging/windows/icon.rs"]
mod icon;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let linux = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux");
    println!("cargo:rustc-check-cfg=cfg(gst)");
    if linux || std::env::var_os("CARGO_FEATURE_GSTREAMER").is_some() {
        println!("cargo:rustc-cfg=gst");
    }
    println!("cargo:rustc-check-cfg=cfg(software_encoders)");
    if linux || std::env::var_os("CARGO_FEATURE_SOFTWARE_ENCODERS").is_some() {
        println!("cargo:rustc-cfg=software_encoders");
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        icon::link("data/uxcast.ico");
    }
    if !linux {
        return;
    }
    for f in [
        "vaCreateBuffer",
        "vaDestroyBuffer",
        "vaDestroyContext",
        "vaTerminate",
        "gst_buffer_new_memdup",
    ] {
        println!("cargo:rustc-link-arg-bins=-Wl,--export-dynamic-symbol={f}");
    }
}
