//! Reuse of the buffers for frames from NVENC encoders.

use std::ptr;

use gstreamer::{ffi, glib};

/// Replaces GStreamer's function of this name, with which NVENC encoders copy
/// each frame into new memory without asking the allocator (see
/// `media/recycle.rs`). The executable exports it (see `build.rs`), and the
/// dynamic linker prefers it.
///
/// # Safety
/// `data` points to `size` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gst_buffer_new_memdup(
    data: glib::ffi::gconstpointer,
    size: usize,
) -> *mut ffi::GstBuffer {
    // SAFETY: plain calls; the new buffer has room for `size` bytes
    unsafe {
        let buffer = ffi::gst_buffer_new_allocate(ptr::null_mut(), size, ptr::null_mut());
        if !buffer.is_null() && size > 0 {
            ffi::gst_buffer_fill(buffer, 0, data, size);
        }
        buffer
    }
}

#[cfg(test)]
mod tests {
    use gstreamer as gst;
    use gstreamer::glib::translate::from_glib_full;

    use super::*;

    #[test]
    fn memdup_copies() {
        crate::media::init().unwrap();
        let data: Vec<u8> = (0..=255).cycle().take(70_000).collect();
        for len in [0, 1, 70_000] {
            // SAFETY: `data` is long enough; the new buffer is ours
            let buffer: gst::Buffer =
                unsafe { from_glib_full(gst_buffer_new_memdup(data.as_ptr().cast(), len)) };
            assert_eq!(*buffer.map_readable().unwrap(), data[..len]);
        }
    }
}
