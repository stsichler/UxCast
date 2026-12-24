//! The monitors of Windows.

use std::ptr::{null, null_mut};

use anyhow::{Result, bail};
use windows_sys::Win32::Foundation::{LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW,
    HDC, HMONITOR, MONITORINFOEXW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use windows_sys::core::BOOL;

#[cfg(not(gst))]
use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow},
};

use super::sources::{self, Choice, Monitor, Part, Window};
use super::windows_list;

/// A monitor's `HMONITOR` as a number.
pub type Handle = usize;

unsafe extern "system" fn add(handle: HMONITOR, _: HDC, _: *mut RECT, all: LPARAM) -> BOOL {
    // SAFETY: `all` is the vector `handles` passes, used by nobody else meanwhile
    unsafe { (*(all as *mut Vec<Handle>)).push(handle as Handle) };
    1
}

fn handles() -> Vec<Handle> {
    let mut all: Vec<Handle> = Vec::new();
    // SAFETY: `add` gets the vector only during this call
    unsafe { EnumDisplayMonitors(null_mut(), null(), Some(add), &raw mut all as LPARAM) };
    all
}

/// `None` if the monitor is gone.
fn describe(handle: Handle) -> Option<Monitor> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // The mode has the size in pixels, whatever the scaling of the desktop.
    // SAFETY: valid pointers, sizes set; Windows ends the name with a zero
    let position = unsafe {
        if GetMonitorInfoW(handle as HMONITOR, (&raw mut info).cast()) == 0
            || EnumDisplaySettingsW(info.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode) == 0
        {
            return None;
        }
        mode.Anonymous1.Anonymous2.dmPosition
    };
    let device = String::from_utf16_lossy(&info.szDevice);
    let device = device.trim_end_matches('\0');
    Some(Monitor {
        name: device.trim_start_matches(r"\\.\").into(),
        x: position.x.try_into().ok()?,
        y: position.y.try_into().ok()?,
        width: mode.dmPelsWidth.try_into().ok()?,
        height: mode.dmPelsHeight.try_into().ok()?,
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
    })
}

/// Monitors and windows to choose from.
pub fn list_sources() -> Result<Option<(Vec<Monitor>, Vec<Window>)>> {
    Ok(Some((
        handles().into_iter().filter_map(describe).collect(),
        windows_list::all(),
    )))
}

/// What to capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// `None`: the primary one.
    Monitor(Option<Handle>),
    Window(Handle),
}

impl Target {
    pub fn find(part: &Part) -> Result<Self> {
        match part {
            Part::All => Ok(Self::Monitor(None)),
            Part::Monitor(Choice::Named(name)) => find_monitor(name).map(Self::Monitor),
            Part::Window(Choice::Named(wanted)) => {
                let all = windows_list::all();
                let id = &sources::window(&all, wanted)?.id;
                let handle = Handle::from_str_radix(id.trim_start_matches("0x"), 16)?;
                Ok(Self::Window(handle))
            }
            Part::Monitor(Choice::Ask) | Part::Window(Choice::Ask) => {
                bail!("`ask` is for Wayland; `uxcast sources` lists monitors and windows")
            }
        }
    }

    /// The monitor to capture or on which the window is.
    #[cfg(not(gst))]
    pub fn monitor(self) -> Option<Handle> {
        match self {
            Self::Monitor(monitor) => monitor,
            Self::Window(window) => of_window(window),
        }
    }

    /// Whether it is a window that was closed.
    #[cfg(not(gst))]
    pub fn closed(self) -> bool {
        matches!(self, Self::Window(window) if !windows_list::exists(window))
    }
}

/// The monitor that shows most of a window, or is closest to it.
#[cfg(not(gst))]
pub fn of_window(window: Handle) -> Option<Handle> {
    // SAFETY: Windows checks the window
    let monitor = unsafe { MonitorFromWindow(window as HWND, MONITOR_DEFAULTTONEAREST) };
    (!monitor.is_null()).then_some(monitor as Handle)
}

/// Size in pixels.
#[cfg(not(gst))]
pub fn size(monitor: Handle) -> Option<(u32, u32)> {
    describe(monitor).map(|m| (m.width.into(), m.height.into()))
}

fn find_monitor(name: &str) -> Result<Option<Handle>> {
    let (handles, all): (Vec<_>, Vec<_>) = handles()
        .into_iter()
        .filter_map(|h| Some((h, describe(h)?)))
        .unzip();
    let found = sources::monitor(&all, name)?;
    Ok(handles
        .into_iter()
        .zip(&all)
        .find_map(|(h, m)| std::ptr::eq(m, found).then_some(h)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_listed_monitors() {
        let (all, _) = list_sources().unwrap().unwrap();
        for m in &all {
            assert!(m.width > 0 && m.height > 0 && !m.name.is_empty(), "{m:?}");
            let part = Part::Monitor(Choice::Named(m.name.to_lowercase()));
            let target = Target::find(&part).unwrap();
            assert!(matches!(target, Target::Monitor(Some(_))), "{target:?}");
        }
        assert!(all.is_empty() || all.iter().any(|m| m.primary));
        assert!(Target::find(&Part::Monitor(Choice::Named("none".into()))).is_err());
        assert_eq!(Target::find(&Part::All).unwrap(), Target::Monitor(None));
    }

    #[test]
    fn finds_the_listed_windows() {
        let (_, all) = list_sources().unwrap().unwrap();
        for w in &all {
            assert!(!w.title.is_empty(), "{w:?}");
            let target = Target::find(&Part::Window(Choice::Named(w.id.clone()))).unwrap();
            let Target::Window(handle) = target else {
                panic!("{target:?}");
            };
            assert_eq!(format!("{handle:#x}"), w.id);
        }
        #[cfg(not(gst))]
        assert!(Target::Window(1).closed() && !Target::Monitor(None).closed());
    }
}
