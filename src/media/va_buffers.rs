//! Reuse of VA-API output buffers.
//!
//! GStreamer's VA encoders create and destroy the buffer for the encoded
//! picture (several MB of graphics memory) for every frame. That makes the
//! kernel look for large free blocks all the time; when they are scarce it
//! swaps and the whole desktop stutters.
//!
//! So the functions below step in between GStreamer and libva: the executable
//! exports them (see `build.rs`), and the dynamic linker prefers them to
//! libva's. A destroyed output buffer is kept and handed out again for the
//! next frame. Everything else goes straight to libva.

use std::ffi::{CStr, c_int, c_uint, c_void};
use std::sync::{Mutex, OnceLock};

type Display = *mut c_void;
type Status = c_int;

const SUCCESS: Status = 0;
const ERROR_UNIMPLEMENTED: Status = 0x14;
/// `VAEncCodedBufferType`
const CODED_BUFFER: c_int = 21;

#[derive(Clone, Copy, Debug)]
struct Buffer {
    /// Address of the display
    display: usize,
    context: c_uint,
    size: c_uint,
    id: c_uint,
    free: bool,
}

/// Output buffers by context, in use or free. Encoders need only a few;
/// those that find no room here are not reused.
struct Pool([Option<Buffer>; 16]);

static POOL: Mutex<Pool> = Mutex::new(Pool([None; 16]));

impl Pool {
    /// A free buffer, now in use.
    fn take(&mut self, display: usize, context: c_uint, size: c_uint) -> Option<c_uint> {
        let b = self
            .0
            .iter_mut()
            .flatten()
            .find(|b| b.free && (b.display, b.context, b.size) == (display, context, size))?;
        b.free = false;
        Some(b.id)
    }

    /// Remember a new buffer, in use.
    fn add(&mut self, display: usize, context: c_uint, size: c_uint, id: c_uint) {
        if let Some(slot) = self.0.iter_mut().find(|b| b.is_none()) {
            *slot = Some(Buffer {
                display,
                context,
                size,
                id,
                free: false,
            });
        }
    }

    /// Keep a buffer for reuse; `false` if it is not one of ours.
    fn release(&mut self, display: usize, id: c_uint) -> bool {
        let mut buffers = self.0.iter_mut().flatten();
        match buffers.find(|b| (b.display, b.id) == (display, id)) {
            Some(b) => {
                b.free = true;
                true
            }
            None => false,
        }
    }

    /// Forget the buffers of a context (`None`: of all contexts); calls
    /// `destroy` for the free ones. The others are still in use, so their
    /// user destroys them.
    fn forget(&mut self, display: usize, context: Option<c_uint>, mut destroy: impl FnMut(c_uint)) {
        for slot in &mut self.0 {
            let matches =
                |b: &Buffer| b.display == display && context.is_none_or(|c| c == b.context);
            if let Some(b) = slot.filter(matches) {
                if b.free {
                    destroy(b.id);
                }
                *slot = None;
            }
        }
    }
}

fn pool() -> std::sync::MutexGuard<'static, Pool> {
    POOL.lock().unwrap_or_else(|e| e.into_inner())
}

type CreateBuffer = unsafe extern "C" fn(
    Display,
    c_uint,
    c_int,
    c_uint,
    c_uint,
    *mut c_void,
    *mut c_uint,
) -> Status;

/// The functions of libva itself.
struct Libva {
    create_buffer: CreateBuffer,
    destroy_buffer: unsafe extern "C" fn(Display, c_uint) -> Status,
    destroy_context: unsafe extern "C" fn(Display, c_uint) -> Status,
    terminate: unsafe extern "C" fn(Display) -> Status,
}

fn libva() -> Option<&'static Libva> {
    static LIBVA: OnceLock<Option<Libva>> = OnceLock::new();
    LIBVA
        .get_or_init(|| {
            // SAFETY: plain library lookup; libva is already loaded, as it
            // is GStreamer's VA plugin that calls us
            let lib = unsafe { libc::dlopen(c"libva.so.2".as_ptr(), libc::RTLD_LAZY) };
            if lib.is_null() {
                return None;
            }
            let symbol = |name: &CStr| {
                // SAFETY: `lib` is a valid handle
                let f = unsafe { libc::dlsym(lib, name.as_ptr()) };
                (!f.is_null()).then_some(f)
            };
            // SAFETY: the types match the declarations in va.h
            unsafe {
                Some(Libva {
                    create_buffer: std::mem::transmute::<*mut c_void, CreateBuffer>(symbol(
                        c"vaCreateBuffer",
                    )?),
                    destroy_buffer: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(Display, c_uint) -> Status,
                    >(symbol(c"vaDestroyBuffer")?),
                    destroy_context: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(Display, c_uint) -> Status,
                    >(symbol(c"vaDestroyContext")?),
                    terminate: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(Display) -> Status,
                    >(symbol(c"vaTerminate")?),
                })
            }
        })
        .as_ref()
}

/// # Safety
/// As in libva.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vaCreateBuffer(
    display: Display,
    context: c_uint,
    kind: c_int,
    size: c_uint,
    count: c_uint,
    data: *mut c_void,
    id: *mut c_uint,
) -> Status {
    let Some(va) = libva() else {
        return ERROR_UNIMPLEMENTED;
    };
    let reusable = kind == CODED_BUFFER && count == 1 && data.is_null() && !id.is_null();
    if reusable {
        if let Some(old) = pool().take(display as usize, context, size) {
            // SAFETY: not null, and the caller provides room for the result
            unsafe { *id = old };
            return SUCCESS;
        }
    }
    // SAFETY: the caller's arguments, unchanged
    let status = unsafe { (va.create_buffer)(display, context, kind, size, count, data, id) };
    if reusable && status == SUCCESS {
        // SAFETY: libva has just set it
        pool().add(display as usize, context, size, unsafe { *id });
    }
    status
}

/// # Safety
/// As in libva.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vaDestroyBuffer(display: Display, id: c_uint) -> Status {
    let Some(va) = libva() else {
        return ERROR_UNIMPLEMENTED;
    };
    if pool().release(display as usize, id) {
        return SUCCESS;
    }
    // SAFETY: the caller's arguments, unchanged
    unsafe { (va.destroy_buffer)(display, id) }
}

/// # Safety
/// As in libva.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vaDestroyContext(display: Display, context: c_uint) -> Status {
    let Some(va) = libva() else {
        return ERROR_UNIMPLEMENTED;
    };
    // SAFETY: free buffers of this context that only the pool knows
    let destroy = |id| unsafe {
        (va.destroy_buffer)(display, id);
    };
    pool().forget(display as usize, Some(context), destroy);
    // SAFETY: the caller's arguments, unchanged
    unsafe { (va.destroy_context)(display, context) }
}

/// # Safety
/// As in libva.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vaTerminate(display: Display) -> Status {
    let Some(va) = libva() else {
        return ERROR_UNIMPLEMENTED;
    };
    // SAFETY: free buffers of this display that only the pool knows
    let destroy = |id| unsafe {
        (va.destroy_buffer)(display, id);
    };
    pool().forget(display as usize, None, destroy);
    // SAFETY: the caller's argument, unchanged
    unsafe { (va.terminate)(display) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_are_reused_within_a_context() {
        let mut p = Pool([None; 16]);
        assert_eq!(p.take(1, 2, 100), None);
        p.add(1, 2, 100, 7);
        assert_eq!(p.take(1, 2, 100), None, "still in use");
        assert!(p.release(1, 7));
        assert_eq!(p.take(1, 2, 200), None, "other size");
        assert_eq!(p.take(1, 3, 100), None, "other context");
        assert_eq!(p.take(9, 2, 100), None, "other display");
        assert_eq!(p.take(1, 2, 100), Some(7));
        assert_eq!(p.take(1, 2, 100), None, "in use again");
        assert!(!p.release(1, 8), "unknown buffer");
    }

    #[test]
    fn a_full_pool_leaves_buffers_to_libva() {
        let mut p = Pool([None; 16]);
        for id in 0..17 {
            p.add(1, 2, 100, id);
        }
        assert!(p.release(1, 15));
        assert!(!p.release(1, 16));
    }

    #[test]
    fn free_buffers_end_with_their_context() {
        let mut p = Pool([None; 16]);
        for (context, id) in [(2, 10), (2, 11), (3, 12)] {
            p.add(1, context, 100, id);
        }
        p.release(1, 10);
        p.release(1, 12);
        let mut destroyed = Vec::new();
        p.forget(1, Some(2), |id| destroyed.push(id));
        assert_eq!(destroyed, [10]);
        assert!(!p.release(1, 11), "its user destroys it");
        p.forget(1, None, |id| destroyed.push(id));
        assert_eq!(destroyed, [10, 12]);
        assert!(p.0.iter().all(Option::is_none));
    }
}
