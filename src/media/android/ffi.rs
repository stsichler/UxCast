//! What we use of the NDK's `media/NdkMediaCodec.h`, `media/NdkMediaFormat.h`,
//! `media/NdkImageReader.h`, `android/native_window.h` and
//! `android/hardware_buffer.h`.

#![allow(non_camel_case_types)]

use std::ffi::{c_char, c_void};

pub type media_status_t = i32;

#[repr(C)]
pub struct AMediaCodec {
    _private: [u8; 0],
}

#[repr(C)]
pub struct AMediaFormat {
    _private: [u8; 0],
}

#[repr(C)]
pub struct ANativeWindow {
    _private: [u8; 0],
}

#[repr(C)]
pub struct AHardwareBuffer {
    _private: [u8; 0],
}

#[repr(C)]
pub struct AImageReader {
    _private: [u8; 0],
}

#[repr(C)]
pub struct AImage {
    _private: [u8; 0],
}

#[repr(C)]
pub struct AImageReader_ImageListener {
    pub context: *mut c_void,
    pub on_image: Option<unsafe extern "C" fn(*mut c_void, *mut AImageReader)>,
}

#[repr(C)]
#[derive(Default)]
pub struct AMediaCodecBufferInfo {
    pub offset: i32,
    pub size: i32,
    /// `presentationTimeUs`
    pub time: i64,
    pub flags: u32,
}

/// Results of `AMediaCodec_dequeueOutputBuffer` other than an index.
pub const TRY_AGAIN_LATER: isize = -1;
pub const OUTPUT_FORMAT_CHANGED: isize = -2;
pub const OUTPUT_BUFFERS_CHANGED: isize = -3;

#[link(name = "mediandk")]
unsafe extern "C" {
    pub fn AMediaCodec_createEncoderByType(mime: *const c_char) -> *mut AMediaCodec;
    pub fn AMediaCodec_delete(codec: *mut AMediaCodec) -> media_status_t;
    pub fn AMediaCodec_configure(
        codec: *mut AMediaCodec,
        format: *const AMediaFormat,
        surface: *mut ANativeWindow,
        crypto: *mut c_void,
        flags: u32,
    ) -> media_status_t;
    pub fn AMediaCodec_createInputSurface(
        codec: *mut AMediaCodec,
        surface: *mut *mut ANativeWindow,
    ) -> media_status_t;
    pub fn AMediaCodec_start(codec: *mut AMediaCodec) -> media_status_t;
    pub fn AMediaCodec_stop(codec: *mut AMediaCodec) -> media_status_t;
    pub fn AMediaCodec_setParameters(
        codec: *mut AMediaCodec,
        params: *const AMediaFormat,
    ) -> media_status_t;
    pub fn AMediaCodec_dequeueOutputBuffer(
        codec: *mut AMediaCodec,
        info: *mut AMediaCodecBufferInfo,
        timeout_us: i64,
    ) -> isize;
    pub fn AMediaCodec_getOutputBuffer(
        codec: *mut AMediaCodec,
        index: usize,
        size: *mut usize,
    ) -> *mut u8;
    pub fn AMediaCodec_releaseOutputBuffer(
        codec: *mut AMediaCodec,
        index: usize,
        render: bool,
    ) -> media_status_t;

    pub fn AMediaFormat_new() -> *mut AMediaFormat;
    pub fn AMediaFormat_delete(format: *mut AMediaFormat) -> media_status_t;
    pub fn AMediaFormat_setInt32(format: *mut AMediaFormat, name: *const c_char, value: i32);
    pub fn AMediaFormat_setString(
        format: *mut AMediaFormat,
        name: *const c_char,
        value: *const c_char,
    );

    pub fn AImageReader_newWithUsage(
        width: i32,
        height: i32,
        format: i32,
        usage: u64,
        max_images: i32,
        reader: *mut *mut AImageReader,
    ) -> media_status_t;
    pub fn AImageReader_delete(reader: *mut AImageReader);
    pub fn AImageReader_getWindow(
        reader: *mut AImageReader,
        window: *mut *mut ANativeWindow,
    ) -> media_status_t;
    pub fn AImageReader_setImageListener(
        reader: *mut AImageReader,
        listener: *mut AImageReader_ImageListener,
    ) -> media_status_t;
    pub fn AImageReader_acquireLatestImage(
        reader: *mut AImageReader,
        image: *mut *mut AImage,
    ) -> media_status_t;
    pub fn AImage_delete(image: *mut AImage);
    pub fn AImage_getHardwareBuffer(
        image: *const AImage,
        buffer: *mut *mut AHardwareBuffer,
    ) -> media_status_t;
}

#[link(name = "android")]
unsafe extern "C" {
    pub fn ANativeWindow_acquire(window: *mut ANativeWindow);
    pub fn ANativeWindow_release(window: *mut ANativeWindow);
    pub fn AHardwareBuffer_acquire(buffer: *mut AHardwareBuffer);
    pub fn AHardwareBuffer_release(buffer: *mut AHardwareBuffer);
}
