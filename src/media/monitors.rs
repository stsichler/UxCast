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

use super::sources::{self, Choice, Monitor, Part, Window};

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

/// Monitors to choose from; windows cannot be captured alone yet.
pub fn list_sources() -> Result<Option<(Vec<Monitor>, Vec<Window>)>> {
    Ok(Some((
        handles().into_iter().filter_map(describe).collect(),
        Vec::new(),
    )))
}

/// The monitor to capture; `None`: the primary one.
pub fn find(part: &Part) -> Result<Option<Handle>> {
    let name = match part {
        Part::All => return Ok(None),
        Part::Monitor(Choice::Named(name)) => name,
        Part::Monitor(Choice::Ask) => {
            bail!("`ask` is for Wayland; `uxcast sources` lists monitors")
        }
        Part::Window(_) => bail!("capturing a window does not work on Windows yet"),
    };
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
            assert!(find(&part).unwrap().is_some());
        }
        assert!(all.is_empty() || all.iter().any(|m| m.primary));
        assert!(find(&Part::Monitor(Choice::Named("none".into()))).is_err());
        assert_eq!(find(&Part::All).unwrap(), None);
    }
}
