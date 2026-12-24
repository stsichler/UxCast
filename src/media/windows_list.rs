//! The windows of programs on the desktop of Windows.

use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetShellWindow, GetWindowLongW, GetWindowTextW,
    GetWindowThreadProcessId, IsWindowVisible, WS_EX_TOOLWINDOW,
};
#[cfg(not(gst))]
use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow};
use windows_sys::core::BOOL;

use super::monitors::Handle;
use super::sources::Window;

unsafe extern "system" fn add(window: HWND, all: LPARAM) -> BOOL {
    // SAFETY: `all` is the vector `handles` passes, used by nobody else meanwhile
    unsafe { (*(all as *mut Vec<Handle>)).push(window as Handle) };
    1
}

fn handles() -> Vec<Handle> {
    let mut all: Vec<Handle> = Vec::new();
    // SAFETY: `add` gets the vector only during this call
    unsafe { EnumWindows(Some(add), &raw mut all as LPARAM) };
    all
}

/// The windows a user knows, topmost first.
pub fn all() -> Vec<Window> {
    handles().into_iter().filter_map(describe).collect()
}

/// `None` for what is no window to users: hidden, without title, the desktop.
fn describe(handle: Handle) -> Option<Window> {
    let window = handle as HWND;
    let mut title = [0; 512];
    // SAFETY: valid pointers with their sizes; Windows checks the window
    let len = unsafe {
        // Windows of apps in the background, or on another virtual desktop
        let mut cloaked = 0u32;
        let result = DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED as u32,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        );
        let hidden = IsWindowVisible(window) == 0 || (result >= 0 && cloaked != 0);
        let tool = GetWindowLongW(window, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0;
        if hidden || tool || window == GetShellWindow() {
            return None;
        }
        GetWindowTextW(window, title.as_mut_ptr(), title.len() as i32)
    };
    let title = String::from_utf16_lossy(&title[..len.try_into().ok()?]);
    (!title.trim().is_empty()).then(|| Window {
        id: format!("{handle:#x}"),
        title,
        program: program(window).unwrap_or_default(),
    })
}

/// Name of the program a window belongs to, without `.exe`.
fn program(window: HWND) -> Option<String> {
    let mut path = [0; 1024];
    let mut len = path.len() as u32;
    // SAFETY: valid pointers with their sizes; the handle is closed once
    let found = unsafe {
        let mut id = 0;
        GetWindowThreadProcessId(window, &mut id);
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id);
        if process.is_null() {
            return None;
        }
        let found =
            QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut len);
        CloseHandle(process);
        found != 0
    };
    let path = String::from_utf16_lossy(&path[..len as usize]);
    let stem = std::path::Path::new(&path).file_stem()?;
    found.then(|| stem.to_string_lossy().into_owned())
}

/// Whether the window still exists.
#[cfg(not(gst))]
pub fn exists(window: Handle) -> bool {
    // SAFETY: Windows checks the handle
    unsafe { IsWindow(window as HWND) != 0 }
}

#[cfg(not(gst))]
pub fn minimized(window: Handle) -> bool {
    // SAFETY: Windows checks the handle
    unsafe { IsIconic(window as HWND) != 0 }
}
