//! Icon in the notification area of the taskbar. It belongs to a hidden
//! window with a thread of its own. Without a taskbar nothing happens.

use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, GetSystemMetricsForDpi,
    SetThreadDpiAwarenessContext,
};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_SETVERSION, NIN_SELECT,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIcon, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DispatchMessageW, GetMessageW, HICON, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    PostMessageW, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON, SetForegroundWindow,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, WM_APP, WM_CONTEXTMENU, WM_NULL,
    WNDCLASSW, WS_OVERLAPPED,
};

use super::icon;

/// Message of the icon to its window.
const WM_ICON: u32 = WM_APP;
/// The icon was chosen with the keyboard (NINF_KEY is 1).
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const ICON_ID: u32 = 1;
/// Menu item; 0 means that nothing was chosen.
const STOP: usize = 1;

struct Tray {
    title: String,
    stop: fn(),
    /// Message to all windows when the taskbar was (re)started.
    taskbar_created: u32,
}

static TRAY: OnceLock<Tray> = OnceLock::new();

/// The window whose icon is shown.
enum Shown {
    NotYet,
    /// Window handle.
    By(isize),
    /// For good, see [`hide`].
    NoMore,
}

static SHOWN: Mutex<Shown> = Mutex::new(Shown::NotYet);

fn shown() -> std::sync::MutexGuard<'static, Shown> {
    SHOWN.lock().unwrap_or_else(|e| e.into_inner())
}

/// Show the icon until [`hide`]. `stop` is called when the user chooses to
/// stop.
pub fn show(receiver: &str, stop: fn()) {
    let title = format!("UxCast: streaming to {receiver}");
    std::thread::spawn(move || run(title, stop));
}

/// Remove the icon; Windows would keep it after the process has ended.
pub fn hide() {
    let mut shown = shown();
    if let Shown::By(window) = *shown {
        // SAFETY: complete structure; a window that is gone is an error only
        unsafe { Shell_NotifyIconW(NIM_DELETE, &icon_data(window as HWND)) };
    }
    *shown = Shown::NoMore;
}

fn run(title: String, stop: fn()) {
    let class = wide("UxCastTray");
    // SAFETY: zero-terminated strings that outlive the calls; the window
    // procedure has the required signature
    unsafe {
        // Sharp icon and menu on scaled screens
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let tray = Tray {
            title,
            stop,
            taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
        };
        if TRAY.set(tray).is_err() {
            return;
        }
        let instance = GetModuleHandleW(null());
        let window_class = WNDCLASSW {
            lpfnWndProc: Some(on_message),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..zeroed()
        };
        RegisterClassW(&window_class);
        // Never shown. Not a message-only window: those do not hear of a
        // restarted taskbar.
        let window = CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if window.is_null() {
            return;
        }
        add(window);
        let mut message = zeroed();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&message);
        }
    }
}

unsafe extern "system" fn on_message(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(tray) = TRAY.get() else {
        // SAFETY: passes the message on unchanged
        return unsafe { DefWindowProcW(window, message, wparam, lparam) };
    };
    if message == WM_ICON {
        if matches!(
            low_word(lparam as usize) as u32,
            NIN_SELECT | NIN_KEYSELECT | WM_CONTEXTMENU
        ) {
            // Screen coordinates, negative left of or above the main screen
            let (x, y) = (low_word(wparam), low_word(wparam >> 16));
            if menu(window, &tray.title, (x as i16).into(), (y as i16).into()) == STOP {
                (tray.stop)();
            }
        }
        return 0;
    }
    if message == tray.taskbar_created {
        add(window);
    }
    // SAFETY: passes the message on unchanged
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

fn low_word(value: usize) -> u16 {
    value as u16
}

/// Add the icon to the taskbar, unless it is to be hidden already.
fn add(window: HWND) {
    let mut shown = shown();
    let (Some(tray), false) = (TRAY.get(), matches!(*shown, Shown::NoMore)) else {
        return;
    };
    let mut data = icon_data(window);
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    data.uCallbackMessage = WM_ICON;
    copy_text(&tray.title, &mut data.szTip);
    // SAFETY: complete structure; the taskbar copies the icon
    unsafe {
        data.hIcon = small_icon();
        Shell_NotifyIconW(NIM_ADD, &data);
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        Shell_NotifyIconW(NIM_SETVERSION, &data);
        if !data.hIcon.is_null() {
            DestroyIcon(data.hIcon);
        }
    }
    *shown = Shown::By(window as isize);
}

fn icon_data(window: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: ICON_ID,
        // SAFETY: plain data, zero means unset
        ..unsafe { zeroed() }
    }
}

/// Our icon in the size for the taskbar; null on failure.
fn small_icon() -> HICON {
    // SAFETY: plain calls; both bitmaps have the size that CreateIcon reads
    unsafe {
        let (width, height, argb) = icon(GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem()));
        let bgra = to_bgra(&argb);
        // One bit per pixel, lines of whole words; unused because of alpha
        let mask = vec![0u8; ((width + 15) / 16 * 2 * height) as usize];
        CreateIcon(
            null_mut(),
            width,
            height,
            1,
            32,
            mask.as_ptr(),
            bgra.as_ptr(),
        )
    }
}

fn to_bgra(argb: &[u8]) -> Vec<u8> {
    let pixels = argb.chunks_exact(4);
    pixels.flat_map(|p| [p[3], p[2], p[1], p[0]]).collect()
}

/// Let the user choose from the menu; returns the item or 0.
fn menu(window: HWND, title: &str, x: i32, y: i32) -> usize {
    let title = wide(&menu_text(title));
    let stop = wide("Stop streaming");
    // SAFETY: zero-terminated strings that outlive the menu
    unsafe {
        let menu = CreatePopupMenu();
        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, title.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, STOP, stop.as_ptr());
        // Without these two, the menu stays open when the user clicks
        // somewhere else (see TrackPopupMenu)
        SetForegroundWindow(window);
        let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON;
        let chosen = TrackPopupMenu(menu, flags, x, y, 0, window, null());
        PostMessageW(window, WM_NULL, 0, 0);
        DestroyMenu(menu);
        chosen as usize
    }
}

/// "&" marks a shortcut key, "&&" is an ampersand.
fn menu_text(s: &str) -> String {
    s.replace('&', "&&")
}

/// Copy as much of `s` as fits with a zero at the end.
fn copy_text(s: &str, out: &mut [u16]) {
    out.fill(0);
    let mut rest = &mut out[..];
    for c in s.chars() {
        // `<=`: keep room for the zero
        if rest.len() <= c.len_utf16() {
            break;
        }
        let n = c.encode_utf16(rest).len();
        rest = &mut rest[n..];
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_for_the_taskbar() {
        assert_eq!(to_bgra(&[1, 2, 3, 4, 5, 6, 7, 8]), [4, 3, 2, 1, 8, 7, 6, 5]);
        let icon = small_icon();
        assert!(!icon.is_null());
        // SAFETY: created above
        unsafe { DestroyIcon(icon) };
    }

    #[test]
    fn texts() {
        assert_eq!(menu_text("to Q&A"), "to Q&&A");
        let mut out = [9; 4];
        copy_text("ab", &mut out);
        assert_eq!(out, [97, 98, 0, 0]);
        copy_text("abcdef", &mut out);
        assert_eq!(out, [97, 98, 99, 0]);
        copy_text("ab\u{1f4fa}", &mut out);
        assert_eq!(out, [97, 98, 0, 0], "no half character");
    }
}
