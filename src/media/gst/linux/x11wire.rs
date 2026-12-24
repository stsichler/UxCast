//! The few X11 requests that `uxcastx11src` needs for each frame, without
//! new memory: `x11rb` allocates for every request, reply and event. It opens
//! the connection; from then on only this module may use it.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use x11rb::protocol::xproto::{Drawable, ImageFormat, Window};
use x11rb::rust_connection::RustConnection;

use super::x11part::Rect;

/// How long the X server may take to answer; other programs can lock it, too.
const PATIENCE: Duration = Duration::from_secs(10);

/// Cursor images up to this many pixels need no new memory.
const CURSOR_PIXELS: usize = 256 * 256;

/// Refreshes reported but not yet asked for; more are not kept.
const REFRESHES: usize = 8;

/// First opcodes and first events of the extensions.
pub struct Opcodes {
    pub shm: u8,
    pub present: u8,
    pub xfixes: u8,
    pub xfixes_event: u8,
}

/// A refresh of the screen: its number and time (µs, 0 if not known).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Refresh {
    pub msc: u64,
    pub ust: u64,
}

/// Where the pointer is.
pub struct Pointer {
    pub same_screen: bool,
    pub at: (i32, i32),
}

pub struct Wire {
    x: RustConnection,
    op: Opcodes,
    root: Window,
    /// Received; of that, `start..end` is still to be read.
    data: Vec<u8>,
    start: usize,
    end: usize,
    refreshes: [Refresh; REFRESHES],
    waiting: usize,
    /// The shape of the pointer changed since it was asked for.
    pub cursor_changed: bool,
    /// The server refused to report refreshes.
    pub no_present: bool,
}

impl Wire {
    /// `x` must not have requests or replies on the way.
    pub fn new(x: RustConnection, op: Opcodes, root: Window) -> Self {
        Self {
            x,
            op,
            root,
            data: vec![0; 32 + 4 * CURSOR_PIXELS + 4096],
            start: 0,
            end: 0,
            refreshes: [Refresh::default(); REFRESHES],
            waiting: 0,
            cursor_changed: true,
            no_present: false,
        }
    }

    pub fn fd(&self) -> i32 {
        self.x.stream().as_raw_fd()
    }

    /// Have the server report changes of the pointer's shape.
    pub fn select_cursor(&mut self) -> Result<()> {
        let [a, b, c, d] = self.root.to_ne_bytes();
        let length = 3u16.to_ne_bytes();
        let mut r = [0; 12];
        r[..8].copy_from_slice(&[self.op.xfixes, 3, length[0], length[1], a, b, c, d]);
        r[8..].copy_from_slice(&1u32.to_ne_bytes()); // DisplayCursor
        self.send(&r)
    }

    /// Have the server report refreshes, with the new id `eid`.
    pub fn select_refreshes(&mut self, eid: u32) -> Result<()> {
        let mut r = [0; 16];
        r[..2].copy_from_slice(&[self.op.present, 3]);
        r[2..4].copy_from_slice(&4u16.to_ne_bytes());
        r[4..8].copy_from_slice(&eid.to_ne_bytes());
        r[8..12].copy_from_slice(&self.root.to_ne_bytes());
        r[12..].copy_from_slice(&2u32.to_ne_bytes()); // CompleteNotify
        self.send(&r)
    }

    /// Ask for a report of refresh number `msc`, at once if it has passed.
    pub fn report_refresh(&mut self, msc: u64) -> Result<()> {
        let mut r = [0; 40];
        r[..2].copy_from_slice(&[self.op.present, 2]);
        r[2..4].copy_from_slice(&10u16.to_ne_bytes());
        r[4..8].copy_from_slice(&self.root.to_ne_bytes());
        r[16..24].copy_from_slice(&msc.to_ne_bytes());
        self.send(&r)
    }

    /// Copy `part` of the screen or a window's picture to shared memory, with
    /// the server locked or not.
    pub fn copy(&mut self, from: Drawable, part: Rect, seg: u32, lock: bool) -> Result<()> {
        // All three requests at once: the lock lasts no longer than the copy
        let mut r = [0; 4 + 32 + 4];
        let one = 1u16.to_ne_bytes();
        r[..4].copy_from_slice(&[36, 0, one[0], one[1]]); // GrabServer
        let get = &mut r[4..36];
        get[..2].copy_from_slice(&[self.op.shm, 4]);
        get[2..4].copy_from_slice(&8u16.to_ne_bytes());
        get[4..8].copy_from_slice(&from.to_ne_bytes());
        get[8..10].copy_from_slice(&part.x.to_ne_bytes());
        get[10..12].copy_from_slice(&part.y.to_ne_bytes());
        get[12..14].copy_from_slice(&part.width.to_ne_bytes());
        get[14..16].copy_from_slice(&part.height.to_ne_bytes());
        get[16..20].copy_from_slice(&u32::MAX.to_ne_bytes()); // all planes
        get[20] = ImageFormat::Z_PIXMAP.into();
        get[24..28].copy_from_slice(&seg.to_ne_bytes());
        r[36..].copy_from_slice(&[37, 0, one[0], one[1]]); // UngrabServer
        self.send(if lock { &r } else { &r[4..36] })?;
        self.reply()
            .context("cannot copy the screen (has its size changed?)")?;
        Ok(())
    }

    /// Position of the pointer in `window`.
    pub fn pointer(&mut self, window: Window) -> Result<Pointer> {
        let mut r = [0; 8];
        r[0] = 38;
        r[2..4].copy_from_slice(&2u16.to_ne_bytes());
        r[4..].copy_from_slice(&window.to_ne_bytes());
        self.send(&r)?;
        let reply = self.reply()?;
        Ok(Pointer {
            same_screen: reply[1] != 0,
            at: (i16_at(reply, 20).into(), i16_at(reply, 22).into()),
        })
    }

    /// Shape of the pointer: puts its pixels (ARGB) into `pixels`, returns
    /// its width and hot spot.
    pub fn cursor(&mut self, pixels: &mut Vec<u32>) -> Result<(usize, (i32, i32))> {
        let one = 1u16.to_ne_bytes();
        self.cursor_changed = false;
        self.send(&[self.op.xfixes, 4, one[0], one[1]])?;
        let reply = self.reply()?;
        let (width, height) = (u16_at(reply, 12), u16_at(reply, 14));
        let hot = (u16_at(reply, 16).into(), u16_at(reply, 18).into());
        let count = usize::from(width) * usize::from(height);
        pixels.clear();
        pixels.extend(
            (reply[32..].chunks_exact(4).take(count))
                .map(|p| u32::from_ne_bytes(p.try_into().expect("4 bytes"))),
        );
        Ok((width.into(), hot))
    }

    /// The oldest refresh reported and not yet returned.
    pub fn refresh(&mut self) -> Result<Option<Refresh>> {
        while let Some((at, len)) = self.packet()? {
            self.news(at, len)?;
        }
        if self.waiting == 0 {
            return Ok(None);
        }
        let first = self.refreshes[0];
        self.refreshes.copy_within(1..self.waiting, 0);
        self.waiting -= 1;
        Ok(Some(first))
    }

    /// Wait for the reply to the only request that has one.
    fn reply(&mut self) -> Result<&[u8]> {
        loop {
            while let Some((at, len)) = self.packet()? {
                if self.data[at] == 1 {
                    return Ok(&self.data[at..at + len]);
                }
                self.news(at, len)?;
            }
            if !poll(self.fd(), libc::POLLIN, None, PATIENCE)?.0 {
                bail!("the X server does not answer");
            }
        }
    }

    /// Take note of an event or error.
    fn news(&mut self, at: usize, len: usize) -> Result<()> {
        let p = &self.data[at..at + len];
        match p[0] & 0x7f {
            0 if p[10] == self.op.present => self.no_present = true,
            0 => bail!("X server: error {}, request {}.{}", p[1], p[10], p[8]),
            // Present: a refresh asked for with NotifyMSC
            35 if p[1] == self.op.present && u16_at(p, 8) == 1 && p[10] == 1 && len >= 40 => {
                let refresh = Refresh {
                    ust: u64_at(p, 24),
                    msc: u64_at(p, 32),
                };
                if self.waiting == REFRESHES {
                    self.refreshes.copy_within(1.., 0);
                    self.waiting -= 1;
                }
                self.refreshes[self.waiting] = refresh;
                self.waiting += 1;
            }
            e if e == self.op.xfixes_event + 1 => self.cursor_changed = true,
            _ => {}
        }
        Ok(())
    }

    /// Position and length in `data` of the next packet, if all of it is here.
    fn packet(&mut self) -> Result<Option<(usize, usize)>> {
        loop {
            let have = self.end - self.start;
            let mut need = 32;
            if have >= 32 {
                let p = &self.data[self.start..];
                if matches!(p[0] & 0x7f, 1 | 35) {
                    need += 4 * u32::from_ne_bytes(p[4..8].try_into()?) as usize;
                }
                if have >= need {
                    let at = self.start;
                    self.start += need;
                    return Ok(Some((at, need)));
                }
            }
            if self.start > 0 {
                self.data.copy_within(self.start..self.end, 0);
                (self.start, self.end) = (0, have);
            }
            if self.data.len() < need {
                self.data.resize(need, 0); // a huge pointer
            }
            let free = &mut self.data[self.end..];
            // SAFETY: writes to `free` only; the descriptor is open
            let n = unsafe {
                libc::recv(
                    self.x.stream().as_raw_fd(),
                    free.as_mut_ptr().cast(),
                    free.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            match n {
                0 => bail!("the X server closed the connection"),
                1.. => self.end += n as usize,
                _ => match io::Error::last_os_error() {
                    e if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                    e if e.kind() == io::ErrorKind::Interrupted => {}
                    e => return Err(e).context("X server"),
                },
            }
        }
    }

    fn send(&mut self, mut request: &[u8]) -> Result<()> {
        while !request.is_empty() {
            // SAFETY: reads from `request` only; the descriptor is open
            let n = unsafe {
                libc::send(
                    self.fd(),
                    request.as_ptr().cast(),
                    request.len(),
                    libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                )
            };
            if n >= 0 {
                request = &request[n as usize..];
                continue;
            }
            match io::Error::last_os_error() {
                e if e.kind() == io::ErrorKind::WouldBlock => {
                    if !poll(self.fd(), libc::POLLOUT, None, PATIENCE)?.0 {
                        bail!("the X server does not answer");
                    }
                }
                e if e.kind() == io::ErrorKind::Interrupted => {}
                e => return Err(e).context("X server"),
            }
        }
        Ok(())
    }
}

fn u16_at(p: &[u8], at: usize) -> u16 {
    u16::from_ne_bytes([p[at], p[at + 1]])
}

fn i16_at(p: &[u8], at: usize) -> i16 {
    i16::from_ne_bytes([p[at], p[at + 1]])
}

fn u64_at(p: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(p[at..at + 8].try_into().expect("8 bytes"))
}

/// Wait up to `time` until `fd` (-1: none) is ready for `events` or `wake` is
/// signalled; returns which of them happened.
pub fn poll(fd: i32, events: i16, wake: Option<&OwnedFd>, time: Duration) -> Result<(bool, bool)> {
    let wake = wake.map_or(-1, AsRawFd::as_raw_fd);
    let mut fds = [(fd, events), (wake, libc::POLLIN)].map(|(fd, events)| libc::pollfd {
        fd,
        events,
        revents: 0,
    });
    let timeout = libc::timespec {
        tv_sec: time.as_secs() as libc::time_t,
        tv_nsec: time.subsec_nanos() as libc::c_long,
    };
    // SAFETY: valid descriptors and times
    if unsafe { libc::ppoll(fds.as_mut_ptr(), 2, &timeout, std::ptr::null()) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e.into());
        }
        // Not known: the caller looks again
        return Ok((fd >= 0, false));
    }
    Ok((fds[0].revents != 0, fds[1].revents != 0))
}
