//! Exports the functions of `src/media/va_buffers.rs` and `recycle.rs` from
//! the executable, so that GStreamer calls them instead of the originals.

fn main() {
    for f in [
        "vaCreateBuffer",
        "vaDestroyBuffer",
        "vaDestroyContext",
        "vaTerminate",
        "gst_buffer_new_memdup",
    ] {
        println!("cargo:rustc-link-arg-bins=-Wl,--export-dynamic-symbol={f}");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
