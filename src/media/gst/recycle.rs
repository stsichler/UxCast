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
    /// Blocks allocated so far by size class.
    #[cfg(test)]
    allocated: [std::sync::atomic::AtomicUsize; Self::CLASSES],
}

// SAFETY: free blocks belong to the list alone, which is behind a mutex
unsafe impl Sync for Blocks {}

static BLOCKS: Blocks = Blocks::new();

impl Blocks {
    const CLASSES: usize = 40;

    const fn new() -> Self {
        Self {
            free: [const { Mutex::new(None) }; Self::CLASSES],
            #[cfg(test)]
            allocated: [const { std::sync::atomic::AtomicUsize::new(0) }; Self::CLASSES],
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
        self.allocate(class)
    }

    /// A new block.
    fn allocate(&self, class: usize) -> Option<NonNull<Block>> {
        let layout = Layout::from_size_align(1 << class, HEADER).ok()?;
        // SAFETY: the size is not 0; the block is large enough for `Block`
        unsafe {
            let Some(block) = NonNull::new(alloc(layout).cast::<Block>()) else {
                handle_alloc_error(layout)
            };
            block.write(Block { next: None, class });
            #[cfg(test)]
            self.allocated[class].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Some(block)
        }
    }

    /// Have `count` more free blocks for `size` bytes.
    fn reserve(&self, size: usize, count: usize) {
        for _ in 0..count {
            let block = Self::class(size + HEADER).and_then(|c| self.allocate(c));
            // SAFETY: new and unused
            unsafe { self.give_back(block.expect("valid size")) };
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

/// Size and number of the blocks allocated so far.
#[cfg(test)]
pub fn allocated() -> Vec<(usize, usize)> {
    let count = |a: &std::sync::atomic::AtomicUsize| a.load(std::sync::atomic::Ordering::Relaxed);
    let all = BLOCKS.allocated.iter().map(count).enumerate();
    all.filter(|(_, n)| *n > 0)
        .map(|(class, n)| (1 << class, n))
        .collect()
}

/// Small blocks to begin with: enough for the sound that can queue up.
const SMALL_BLOCKS: usize = 128;
/// The same for encoded frames: 8 can queue up, a few are being worked on.
const FRAME_BLOCKS: usize = 12;

/// Make all of GStreamer reuse its buffers in system memory.
pub fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        BLOCKS.reserve(0, SMALL_BLOCKS);
        BLOCKS.reserve(100_000, FRAME_BLOCKS);
        glib::Object::new::<Recycler>().set_default();
    });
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
    fn reserved_blocks_are_used_first() {
        let blocks = Blocks::new();
        let allocated = || blocks.allocated[20].load(std::sync::atomic::Ordering::Relaxed);
        blocks.reserve(10_000, 2);
        assert_eq!(allocated(), 2);
        let taken = [10_000, 20_000].map(|size| blocks.take(size).unwrap());
        assert_eq!(allocated(), 2);
        for block in taken {
            // SAFETY: taken above and unused
            unsafe { blocks.give_back(block) };
        }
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
