//! Parts of the X11 screen that can be captured: monitors and windows.

use std::os::fd::AsFd;

use anyhow::{Context, Result, bail};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::composite::{self, ConnectionExt as _};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, MapState, Pixmap,
    Window,
};
use x11rb::rust_connection::RustConnection;

use crate::media::sources;

/// A rectangle on the screen or in a picture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    /// The part of it in a picture of this size.
    fn within(self, width: u16, height: u16) -> Self {
        let cut = |from: i16, len: u16, all: u16| {
            let end = (i32::from(from) + i32::from(len)).clamp(0, all.into());
            let start = i32::from(from).clamp(0, end);
            (start as i16, (end - start) as u16)
        };
        let (x, width) = cut(self.x, self.width, width);
        let (y, height) = cut(self.y, self.height, height);
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _GTK_FRAME_EXTENTS,
        _NET_CLIENT_LIST,
        _NET_WM_NAME,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_DOCK,
        UTF8_STRING,
    }
}

/// All monitors in use.
pub fn monitors() -> Result<Vec<sources::Monitor>> {
    let (x, screen) = x11rb::connect(None).context("no X server")?;
    let root = x.setup().roots[screen].root;
    let monitors = x.randr_get_monitors(root, true)?.reply()?.monitors;
    monitors
        .iter()
        .map(|m| {
            let name = x.get_atom_name(m.name)?.reply()?.name;
            Ok(sources::Monitor {
                name: String::from_utf8_lossy(&name).into_owned(),
                x: m.x,
                y: m.y,
                width: m.width,
                height: m.height,
                primary: m.primary,
            })
        })
        .collect()
}

/// The windows of programs, as the window manager lists them.
pub fn windows() -> Result<Vec<sources::Window>> {
    let (x, screen) = x11rb::connect(None).context("no X server")?;
    let root = x.setup().roots[screen].root;
    let atoms = Atoms::new(&x)?.reply()?;
    let list = property(&x, root, atoms._NET_CLIENT_LIST, AtomEnum::WINDOW)?;
    let ids = list.value32().map(Vec::from_iter).unwrap_or_default();
    // A window may close meanwhile: leave it out
    let window = |&id: &Window| describe(&x, &atoms, id).ok().flatten();
    Ok(ids.iter().filter_map(window).collect())
}

fn describe(x: &RustConnection, atoms: &Atoms, id: Window) -> Result<Option<sources::Window>> {
    let types = property(x, id, atoms._NET_WM_WINDOW_TYPE, AtomEnum::ATOM)?;
    let part_of_desktop =
        |t: Atom| t == atoms._NET_WM_WINDOW_TYPE_DESKTOP || t == atoms._NET_WM_WINDOW_TYPE_DOCK;
    if types.value32().is_some_and(|mut t| t.any(part_of_desktop)) {
        return Ok(None);
    }
    let mut title = property(x, id, atoms._NET_WM_NAME, atoms.UTF8_STRING)?.value;
    if title.is_empty() {
        title = property(x, id, AtomEnum::WM_NAME.into(), AtomEnum::ANY)?.value;
    }
    // Two names, each with a zero at the end; the second is the program's
    let class = property(x, id, AtomEnum::WM_CLASS.into(), AtomEnum::STRING)?.value;
    let program = class.split(|&b| b == 0).nth(1).unwrap_or_default();
    Ok(Some(sources::Window {
        id: format!("{id:#x}"),
        title: String::from_utf8_lossy(&title).into_owned(),
        program: String::from_utf8_lossy(program).into_owned(),
    }))
}

fn property(
    x: &RustConnection,
    window: Window,
    name: Atom,
    kind: impl Into<Atom>,
) -> Result<x11rb::protocol::xproto::GetPropertyReply> {
    let request = x.get_property(false, window, name, kind, 0, 1 << 16)?;
    Ok(request.reply()?)
}

/// Follows a window: its picture, wherever it is and whatever covers it.
///
/// Has its own connection: this is not for every frame, and may allocate.
/// Pictures and shared memory made here are valid on other connections.
pub struct Tracker {
    x: RustConnection,
    atoms: Atoms,
    root: Window,
    pub window: Window,
    /// The window with title bar that the window manager puts around it.
    frame: Window,
    pub picture: Pixmap,
    /// Where the window is in the picture.
    pub part: Rect,
    /// Where the pointer's position in the window counts from.
    pub origin: (i32, i32),
    pub gone: bool,
}

impl Tracker {
    pub fn new(window: Window) -> Result<Self> {
        let (x, screen) = x11rb::connect(None).context("no X server")?;
        let root = x.setup().roots[screen].root;
        let composite = x.composite_query_version(0, 2).ok();
        composite
            .and_then(|c| c.reply().ok())
            .context("the X server has no Composite: it cannot give out single windows")?;
        let atoms = Atoms::new(&x)?.reply()?;
        select(&x, window).context("the window is gone")?;
        let mut tracker = Self {
            x,
            atoms,
            root,
            window,
            frame: window,
            picture: x11rb::NONE,
            part: Rect::default(),
            origin: (0, 0),
            gone: false,
        };
        if !tracker.update()? {
            bail!("the window is minimized; open it first");
        }
        Ok(tracker)
    }

    /// Whether the window has changed so that [`Self::update`] is needed.
    pub fn changed(&mut self) -> Result<bool> {
        let mut changed = false;
        while let Some(event) = self.x.poll_for_event()? {
            match event {
                Event::DestroyNotify(e) if e.window == self.window => self.gone = true,
                Event::ConfigureNotify(_) | Event::MapNotify(_) | Event::ReparentNotify(_) => {
                    changed = true;
                }
                _ => {}
            }
        }
        Ok(changed)
    }

    /// Whether the window still exists.
    pub fn exists(&self) -> bool {
        let geometry = self.x.get_geometry(self.window).ok();
        geometry.is_some_and(|g| g.reply().is_ok())
    }

    /// Get the window's present picture. Keeps the last one and returns false
    /// while the window has none, e.g. minimized.
    pub fn update(&mut self) -> Result<bool> {
        let x = &self.x;
        let mut frame = self.window;
        loop {
            let parent = x.query_tree(frame)?.reply()?.parent;
            if parent == self.root || parent == x11rb::NONE {
                break;
            }
            frame = parent;
        }
        if frame != self.frame || self.picture == x11rb::NONE {
            select(x, frame)?;
            // Also without a compositor, the window then has its own picture
            x.composite_redirect_window(frame, composite::Redirect::AUTOMATIC)?
                .check()?;
            self.frame = frame;
        }
        if x.get_window_attributes(self.window)?.reply()?.map_state != MapState::VIEWABLE {
            return Ok(false);
        }
        let outer = x.get_geometry(frame)?.reply()?;
        let inner = x.get_geometry(self.window)?.reply()?;
        if !matches!(outer.depth, 24 | 32) {
            bail!("the window has an unusual pixel format");
        }
        let at = x.translate_coordinates(self.window, frame, 0, 0)?.reply()?;
        // Shadow around windows with their own title bar: left, right, top, bottom
        let shadow = property(
            x,
            self.window,
            self.atoms._GTK_FRAME_EXTENTS,
            AtomEnum::CARDINAL,
        )?;
        let shadow = shadow.value32().map(Vec::from_iter).unwrap_or_default();
        let [left, right, top, bottom] = <[u32; 4]>::try_from(shadow)
            .unwrap_or_default()
            .map(|n| n.min(1000) as u16);
        let border = outer.border_width;
        let part = Rect {
            x: at.dst_x + (border + left) as i16,
            y: at.dst_y + (border + top) as i16,
            width: inner.width.saturating_sub(left + right),
            height: inner.height.saturating_sub(top + bottom),
        };
        let part = part.within(outer.width + 2 * border, outer.height + 2 * border);
        if part.width == 0 || part.height == 0 {
            return Ok(false);
        }
        let picture = x.generate_id()?;
        if x.composite_name_window_pixmap(frame, picture)?
            .check()
            .is_err()
        {
            return Ok(false); // just minimized
        }
        // The window may be larger than its picture for a moment
        let size = x.get_geometry(picture)?.reply()?;
        let part = part.within(size.width, size.height);
        if part.width == 0 || part.height == 0 {
            x.free_pixmap(picture)?.check()?;
            return Ok(false);
        }
        if self.picture != x11rb::NONE {
            x.free_pixmap(self.picture)?.check()?;
        }
        self.picture = picture;
        self.part = part;
        self.origin = (left.into(), top.into());
        Ok(true)
    }

    /// Share memory with the X server.
    pub fn attach(&self, memory: impl AsFd) -> Result<u32> {
        let seg = self.x.generate_id()?;
        let fd = memory.as_fd().try_clone_to_owned()?;
        self.x.shm_attach_fd(seg, fd, false)?.check()?;
        Ok(seg)
    }

    pub fn detach(&self, seg: u32) -> Result<()> {
        Ok(self.x.shm_detach(seg)?.check()?)
    }
}

/// Have the server report changes of `window`.
fn select(x: &RustConnection, window: Window) -> Result<()> {
    let events = ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY);
    Ok(x.change_window_attributes(window, &events)?.check()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_within_a_picture() {
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        let all = rect(0, 0, 100, 50);
        assert_eq!(all.within(100, 50), all);
        assert_eq!(rect(10, 5, 100, 50).within(100, 50), rect(10, 5, 90, 45));
        assert_eq!(rect(-10, -5, 100, 50).within(100, 50), rect(0, 0, 90, 45));
        assert_eq!(rect(200, 5, 10, 10).within(100, 50).width, 0);
    }
}
