//! Frames in memory that CPU and GPU share (`/dev/udmabuf`).
//!
//! When the CPU writes into a VA-API surface, the Intel driver allocates a
//! copy of several MB for every frame. Here the CPU writes into a few fixed
//! buffers instead, and the GPU reads them directly.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Mutex;

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::subclass::prelude::*;
use gstreamer_allocators as gst_allocators;
use gstreamer_allocators::prelude::*;
use gstreamer_video as gst_video;

/// `struct udmabuf_create` in linux/udmabuf.h
#[repr(C)]
struct UdmabufCreate {
    memfd: u32,
    flags: u32,
    offset: u64,
    size: u64,
}

/// `UDMABUF_CREATE`: `_IOW('u', 0x42, struct udmabuf_create)`
const UDMABUF_CREATE: u32 = 0x4018_7542;
const UDMABUF_FLAGS_CLOEXEC: u32 = 1;

/// Can this user create shared buffers?
pub fn available() -> bool {
    shared_memory(4096).is_ok()
}

/// Shared memory as a DMA buffer; `size` is a multiple of the page size.
fn shared_memory(size: usize) -> io::Result<OwnedFd> {
    let device = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open("/dev/udmabuf")?;
    // SAFETY: valid name; the result is checked
    let fd = unsafe {
        libc::memfd_create(
            c"uxcast".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new descriptor that nobody else owns
    let memory = unsafe { File::from_raw_fd(fd) };
    memory.set_len(size as u64)?;
    // the kernel requires that the memory cannot shrink
    // SAFETY: plain call on a valid descriptor
    if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let create = UdmabufCreate {
        memfd: fd as u32,
        flags: UDMABUF_FLAGS_CLOEXEC,
        offset: 0,
        size: size as u64,
    };
    // SAFETY: `create` is what this request expects
    let buffer = unsafe { libc::ioctl(device.as_raw_fd(), UDMABUF_CREATE as _, &create) };
    if buffer < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new descriptor that nobody else owns
    Ok(unsafe { OwnedFd::from_raw_fd(buffer) })
}

/// An NV12 frame in memory, aligned as GPUs need it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    width: u32,
    height: u32,
    stride: usize,
    /// Offset of the colour plane
    uv: usize,
    pub size: usize,
}

impl Layout {
    pub fn new(caps: &gst::CapsRef) -> Option<Self> {
        let info = gst_video::VideoInfo::from_caps(caps).ok()?;
        if info.format() != gst_video::VideoFormat::Nv12 {
            return None;
        }
        let (width, height) = (info.width(), info.height());
        let stride = width.next_multiple_of(256) as usize;
        let uv = stride * height.next_multiple_of(32) as usize;
        Some(Self {
            width,
            height,
            stride,
            uv,
            size: (uv + uv / 2).next_multiple_of(4096),
        })
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct SharedPool {
        allocator: gst_allocators::DmaBufAllocator,
        layout: Mutex<Option<Layout>>,
    }

    impl SharedPool {
        fn layout(&self) -> std::sync::MutexGuard<'_, Option<Layout>> {
            self.layout.lock().unwrap_or_else(|e| e.into_inner())
        }

        fn buffer(&self, layout: Layout) -> anyhow::Result<gst::Buffer> {
            let fd = shared_memory(layout.size)?;
            // SAFETY: a DMA buffer of this size; the memory closes it
            let memory = unsafe {
                self.allocator.alloc_dmabuf_with_flags(
                    std::os::fd::IntoRawFd::into_raw_fd(fd),
                    layout.size,
                    gst_allocators::FdMemoryFlags::KEEP_MAPPED,
                )
            }?;
            let mut buffer = gst::Buffer::new();
            let b = buffer.make_mut();
            b.append_memory(memory);
            gst_video::VideoMeta::add_full(
                b,
                gst_video::VideoFrameFlags::empty(),
                gst_video::VideoFormat::Nv12,
                layout.width,
                layout.height,
                &[0, layout.uv],
                &[layout.stride as i32; 2],
            )?;
            Ok(buffer)
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for SharedPool {
        const NAME: &'static str = "UxCastSharedPool";
        type Type = super::SharedPool;
        type ParentType = gst::BufferPool;
    }

    impl ObjectImpl for SharedPool {}
    impl GstObjectImpl for SharedPool {}

    impl BufferPoolImpl for SharedPool {
        fn options() -> &'static [&'static str] {
            &["GstBufferPoolOptionVideoMeta"]
        }

        fn set_config(&self, config: &mut gst::BufferPoolConfigRef) -> bool {
            let Some((Some(caps), _, min, max)) = config.params() else {
                return false;
            };
            let Some(layout) = Layout::new(&caps) else {
                return false;
            };
            // the pool reuses only buffers of exactly this size
            config.set_params(Some(&caps), layout.size as u32, min, max);
            *self.layout() = Some(layout);
            self.parent_set_config(config)
        }

        fn alloc_buffer(
            &self,
            _params: Option<&gst::BufferPoolAcquireParams>,
        ) -> Result<gst::Buffer, gst::FlowError> {
            let layout = *self.layout();
            let layout = layout.ok_or(gst::FlowError::NotNegotiated)?;
            self.buffer(layout).map_err(|e| {
                gst::error!(gst::CAT_RUST, imp = self, "no shared buffer: {e:#}");
                gst::FlowError::Error
            })
        }
    }
}

glib::wrapper! {
    /// Buffer pool of NV12 frames in shared memory. Free buffers are used in
    /// turn, so the GPU has long read a frame when its buffer is written again.
    pub struct SharedPool(ObjectSubclass<imp::SharedPool>) @extends gst::BufferPool, gst::Object;
}

impl Default for SharedPool {
    fn default() -> Self {
        glib::Object::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(format: &str) -> gst::Caps {
        super::super::init().unwrap();
        gst::Caps::builder("video/x-raw")
            .field("format", format)
            .field("width", 1920)
            .field("height", 1080)
            .field("framerate", gst::Fraction::new(30, 1))
            .build()
    }

    #[test]
    fn layout_is_aligned() {
        let l = Layout::new(&caps("NV12")).unwrap();
        assert_eq!((l.width, l.height), (1920, 1080));
        assert_eq!((l.stride, l.uv), (2048, 2048 * 1088));
        assert_eq!(l.size, 2048 * 1088 * 3 / 2);
        assert_eq!(Layout::new(&caps("BGRx")), None);
    }

    #[test]
    fn buffers_are_reused() {
        let caps = caps("NV12");
        if !available() {
            eprintln!("no access to /dev/udmabuf, skipped");
            return;
        }
        let pool = SharedPool::default();
        let mut config = pool.config();
        config.set_params(Some(&caps), 1, 2, 0);
        pool.set_config(config).unwrap();
        pool.set_active(true).unwrap();
        let mut fds = Vec::new();
        for i in 0..6 {
            let mut buffer = pool.acquire_buffer(None).unwrap();
            let b = buffer.get_mut().unwrap();
            assert!(b.meta::<gst_video::VideoMeta>().is_some());
            b.map_writable().unwrap().fill(i);
            let memory = b.peek_memory(0);
            let memory = memory.downcast_memory_ref::<gst_allocators::DmaBufMemory>();
            fds.push(memory.unwrap().fd());
        }
        assert_ne!(fds[0], fds[1], "used in turn");
        assert_eq!(fds[..2], fds[2..4]);
        assert_eq!(fds[..2], fds[4..]);
        pool.set_active(false).unwrap();
    }
}
