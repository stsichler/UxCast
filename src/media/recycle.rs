//! GStreamer's default allocator with reuse.
//!
//! Encoders, sound sources and others allocate a new buffer for every frame
//! and free it again. With this allocator, freed blocks are kept and used
//! again, so nothing is allocated once all blocks in flight exist.

use std::alloc::{Layout, alloc, handle_alloc_error};
use std::ptr::{self, NonNull};
use std::sync::{Mutex, Once};

use gstreamer as gst;
use gstreamer::ffi;
use gstreamer::glib::{self, translate::*};
use gstreamer::prelude::*;
use gstreamer::subclass::prelude::*;

/// Start of a block; the data follows at [`HEADER`].
struct Block {
    next: Option<NonNull<Block>>,
    class: usize,
}

/// Room for [`Block`]; also the alignment of the data.
const HEADER: usize = 64;

/// Free blocks by size class (log2 of the size), last used first.
struct Blocks {
    free: [Mutex<Option<NonNull<Block>>>; Self::CLASSES],
}

// SAFETY: free blocks belong to the list alone, which is behind a mutex
unsafe impl Sync for Blocks {}

static BLOCKS: Blocks = Blocks::new();

impl Blocks {
    const CLASSES: usize = 40;

    const fn new() -> Self {
        Self {
            free: [const { Mutex::new(None) }; Self::CLASSES],
        }
    }

    /// Size class for `size` bytes. Few classes, so that frames of varying
    /// size share their blocks: 4 KiB, 1 MiB, then powers of two. Memory
    /// that is never written to takes no space.
    fn class(size: usize) -> Option<usize> {
        let class = match size {
            0..=0x1000 => 12,
            0x1001..=0x10_0000 => 20,
            _ => size.checked_next_power_of_two()?.ilog2() as usize,
        };
        (class < Self::CLASSES).then_some(class)
    }

    fn list(&self, class: usize) -> std::sync::MutexGuard<'_, Option<NonNull<Block>>> {
        self.free[class].lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A block with room for `size` bytes after the header.
    fn take(&self, size: usize) -> Option<NonNull<Block>> {
        let class = Self::class(size.checked_add(HEADER)?)?;
        let mut free = self.list(class);
        if let Some(block) = *free {
            // SAFETY: blocks in the list are valid
            *free = unsafe { block.as_ref() }.next;
            return Some(block);
        }
        drop(free);
        let layout = Layout::from_size_align(1 << class, HEADER).ok()?;
        // SAFETY: the size is not 0; the block is large enough for `Block`
        unsafe {
            let Some(block) = NonNull::new(alloc(layout).cast::<Block>()) else {
                handle_alloc_error(layout)
            };
            block.write(Block { next: None, class });
            Some(block)
        }
    }

    /// Keep a block for the next use.
    ///
    /// # Safety
    /// `block` comes from [`Self::take`] and is not used any more.
    unsafe fn give_back(&self, mut block: NonNull<Block>) {
        // SAFETY: see above
        let block_ref = unsafe { block.as_mut() };
        let mut free = self.list(block_ref.class);
        block_ref.next = *free;
        *free = Some(block);
    }
}

/// Called by GStreamer when a memory object is freed.
unsafe extern "C" fn release(block: glib::ffi::gpointer) {
    if let Some(block) = NonNull::new(block.cast::<Block>()) {
        // SAFETY: the block given to `gst_memory_new_wrapped`
        unsafe { BLOCKS.give_back(block) }
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Recycler;

    #[glib::object_subclass]
    impl ObjectSubclass for Recycler {
        const NAME: &'static str = "UxCastRecycler";
        type Type = super::Recycler;
        type ParentType = gst::Allocator;

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            let allocator = obj.as_ptr().cast::<ffi::GstAllocator>();
            // SAFETY: the object is being created; the string is static
            unsafe { (*allocator).mem_type = c"SystemMemory".as_ptr() };
        }
    }

    impl ObjectImpl for Recycler {}
    impl GstObjectImpl for Recycler {}

    // SAFETY: returns ordinary system memory objects, which GStreamer's own
    // allocator maps, shares and frees; `free` is never called
    unsafe impl AllocatorImpl for Recycler {
        unsafe fn alloc(&self, size: usize, params: &gst::AllocationParams) -> *mut ffi::GstMemory {
            let (prefix, padding) = (params.prefix(), params.padding());
            let Some(maxsize) = prefix
                .checked_add(size)
                .and_then(|s| s.checked_add(padding))
            else {
                return ptr::null_mut();
            };
            // `align` is a bit mask; blocks are aligned to HEADER already
            let align = params.align() + 1;
            let extra = if align > HEADER { align } else { 0 };
            let Some(block) = maxsize.checked_add(extra).and_then(|s| BLOCKS.take(s)) else {
                return ptr::null_mut();
            };
            // SAFETY: the block holds header, alignment and `maxsize` bytes
            unsafe {
                let mut data = block.as_ptr().cast::<u8>().add(HEADER);
                if extra > 0 {
                    data = data.add(data.align_offset(align));
                }
                let flags = params.flags();
                if flags.contains(gst::MemoryFlags::ZERO_PREFIXED) {
                    data.write_bytes(0, prefix);
                }
                if flags.contains(gst::MemoryFlags::ZERO_PADDED) {
                    data.add(prefix + size).write_bytes(0, padding);
                }
                ffi::gst_memory_new_wrapped(
                    flags.into_glib(),
                    data.cast(),
                    maxsize,
                    prefix,
                    size,
                    block.as_ptr().cast(),
                    Some(release),
                )
            }
        }
    }
}

glib::wrapper! {
    pub struct Recycler(ObjectSubclass<imp::Recycler>) @extends gst::Allocator, gst::Object;
}

/// Replaces GStreamer's function of this name, with which NVENC encoders copy
/// each frame into new memory without asking the allocator. The executable
/// exports it (see `build.rs`), and the dynamic linker prefers it.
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

/// Make all of GStreamer reuse its buffers in system memory.
pub fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| glib::Object::new::<Recycler>().set_default());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_are_reused() {
        let blocks = Blocks::new();
        let a = blocks.take(10_000).unwrap();
        let b = blocks.take(300_000).unwrap();
        assert_ne!(a, b, "both in use");
        // SAFETY: taken above and unused
        unsafe { blocks.give_back(a) };
        assert_eq!(blocks.take(1_000_000).unwrap(), a, "any frame size");
        unsafe {
            blocks.give_back(b);
            blocks.give_back(a);
        }
        assert_eq!(blocks.take(5000).unwrap(), a, "last used first");
        assert_eq!(blocks.take(5000).unwrap(), b);
    }

    #[test]
    fn size_classes() {
        let class = |size| Blocks::class(size).map(|c| 1usize << c);
        assert_eq!(class(0), Some(4096));
        assert_eq!(class(4096), Some(4096));
        assert_eq!(class(4097), Some(1 << 20));
        assert_eq!(class(1 << 20), Some(1 << 20));
        assert_eq!(class(3_110_400), Some(4 << 20));
        assert_eq!(class(usize::MAX), None);
    }

    #[test]
    fn memdup_copies() {
        super::super::init().unwrap();
        let data: Vec<u8> = (0..=255).cycle().take(70_000).collect();
        for len in [0, 1, 70_000] {
            // SAFETY: `data` is long enough; the new buffer is ours
            let buffer: gst::Buffer =
                unsafe { from_glib_full(gst_buffer_new_memdup(data.as_ptr().cast(), len)) };
            assert_eq!(*buffer.map_readable().unwrap(), data[..len]);
        }
    }

    /// Like GStreamer's elements do it, without naming an allocator.
    #[test]
    fn gstreamer_buffers() {
        super::super::init().unwrap();
        for align in [0, 15, 63, 255, 4095] {
            let params = gst::AllocationParams::new(
                gst::MemoryFlags::ZERO_PREFIXED | gst::MemoryFlags::ZERO_PADDED,
                align,
                8,
                24,
            );
            // SAFETY: plain call; the new memory object is ours
            let mut memory: gst::Memory = unsafe {
                from_glib_full(ffi::gst_allocator_alloc(
                    ptr::null_mut(),
                    5000,
                    params.to_glib_none().0 as *mut _,
                ))
            };
            assert_eq!(memory.sizes(), (5000, 8, 5032));
            assert!(memory.is_type("SystemMemory"));
            let m = memory.get_mut().unwrap();
            m.map_writable().unwrap().fill(0xee);
            m.resize_maxsize(..);
            let map = m.map_readable().unwrap();
            assert_eq!(map.as_ptr() as usize % (align + 1), 0);
            assert!(map[..8].iter().chain(&map[5008..]).all(|&b| b == 0));
            assert!(map[8..5008].iter().all(|&b| b == 0xee));
            assert_eq!(m.copy().size(), m.size());
        }
        // SAFETY: plain call; the default allocator with a new reference
        let allocator: gst::Allocator =
            unsafe { from_glib_full(ffi::gst_allocator_find(ptr::null())) };
        assert!(allocator.is::<Recycler>());
    }
}
