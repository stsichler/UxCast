//! Linux: exports the functions of `va_buffers.rs` and `memdup.rs` in
//! `src/media/gst/linux` from the executable, so that GStreamer calls them instead
//! of the originals.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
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
