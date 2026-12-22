//! Encoded frames and pieces of sound in buffers from a fixed pool: a buffer
//! goes back to the pool when its [`Unit`] is dropped.

use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::Duration;

use anyhow::Result;

/// An encoded frame or a piece of sound.
pub struct Unit {
    data: Vec<u8>,
    back: SyncSender<Vec<u8>>,
    /// Capture time (see [`crate::clock::now`]).
    pub time: Duration,
    pub keyframe: bool,
}

impl Unit {
    pub fn data(&self) -> Result<&[u8]> {
        Ok(&self.data)
    }
}

impl Drop for Unit {
    fn drop(&mut self) {
        // there is room for all buffers; fails only if the pool is gone
        let _ = self.back.try_send(std::mem::take(&mut self.data));
    }
}

/// Buffers for units.
pub struct Pool {
    free: Receiver<Vec<u8>>,
    back: SyncSender<Vec<u8>>,
}

impl Pool {
    /// `count` buffers of `size` bytes each.
    pub fn new(count: usize, size: usize) -> Self {
        let (back, free) = sync_channel(count);
        for _ in 0..count {
            back.send(Vec::with_capacity(size)).expect("room for all");
        }
        Self { free, back }
    }

    /// A unit with a copy of `data`; waits for a free buffer. `None` if the
    /// buffers went away with their receiver.
    pub fn unit(&self, data: &[u8], time: Duration, keyframe: bool) -> Option<Unit> {
        let mut buffer = self.free.recv().ok()?;
        buffer.clear();
        buffer.extend_from_slice(data);
        Some(Unit {
            data: buffer,
            back: self.back.clone(),
            time,
            keyframe,
        })
    }
}
