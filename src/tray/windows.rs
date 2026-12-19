//! Icon in the notification area of the taskbar. It belongs to a hidden
//! window with a thread of its own. Without a taskbar nothing happens.

use std::mem::{size_of, size_of_val, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{ERROR_SUCCESS, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_NOTIFY, KEY_READ, REG_DWORD, REG_NOTIFY_CHANGE_LAST_SET,
    REG_NOTIFY_CHANGE_NAME, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW,
    RegGetValueW, RegNotifyChangeKeyValue, RegOpenKeyExW, RegSetKeyValueW,
};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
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
        std::thread::spawn(keep_visible);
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

/// Where Windows 11 keeps the settings of each icon (not documented).
const ICON_SETTINGS: &str = "Control Panel\\NotifyIconSettings";

/// Time the taskbar gets to create the settings of a new icon.
const SETTINGS_TIMEOUT: Duration = Duration::from_secs(3);

/// Show the icon on the taskbar itself: Windows 11 hides new icons behind an
/// arrow, but the user should see that the screen is being sent. Changes
/// nothing once the user has chosen.
fn keep_visible() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(changes) = Changes::of_icon_settings() else {
        return;
    };
    // The taskbar creates the settings when it sees an icon for the first time
    let end = Instant::now() + SETTINGS_TIMEOUT;
    loop {
        // Before looking, so that no change is missed
        changes.watch();
        if let Some(settings) = find_settings(&exe) {
            if number(&settings, "IsPromoted").is_none() {
                set_number(&settings, "IsPromoted", 1);
            }
            return;
        }
        if !changes.wait(end.saturating_duration_since(Instant::now())) {
            return;
        }
    }
}

fn set_number(key: &str, name: &str, value: u32) {
    // SAFETY: zero-terminated strings; the size is that of `value`
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            REG_DWORD,
            (&raw const value).cast(),
            size_of_val(&value) as u32,
        )
    };
}

/// Tells when something in a registry key changes.
struct Changes {
    key: HKEY,
    event: OwnedHandle,
}

impl Changes {
    /// `None` if this Windows has no such settings.
    fn of_icon_settings() -> Option<Self> {
        let path = wide(ICON_SETTINGS);
        let mut key = null_mut();
        // SAFETY: zero-terminated string and valid pointer; key and event are
        // ours if there is no error
        unsafe {
            let event = CreateEventW(null(), 0, 0, null());
            if event.is_null() {
                return None;
            }
            let event = OwnedHandle::from_raw_handle(event);
            let rc = RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, KEY_NOTIFY, &mut key);
            (rc == ERROR_SUCCESS).then_some(Self { key, event })
        }
    }

    /// Report the next change. Needed again after each one.
    fn watch(&self) {
        let what = REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET;
        // SAFETY: open key and valid event
        unsafe { RegNotifyChangeKeyValue(self.key, 1, what, self.event.as_raw_handle(), 1) };
    }

    /// Wait for a change. Returns whether there was one.
    fn wait(&self, time: Duration) -> bool {
        // SAFETY: valid event
        let rc =
            unsafe { WaitForSingleObject(self.event.as_raw_handle(), time.as_millis() as u32) };
        rc == WAIT_OBJECT_0
    }
}

impl Drop for Changes {
    fn drop(&mut self) {
        // SAFETY: open key, not used any more
        unsafe { RegCloseKey(self.key) };
    }
}

/// Registry key with the settings of our icon.
fn find_settings(exe: &Path) -> Option<String> {
    let mut key = null_mut();
    let path = wide(ICON_SETTINGS);
    // SAFETY: zero-terminated string, valid pointer for the result
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, KEY_READ, &mut key) };
    if rc != ERROR_SUCCESS {
        return None;
    }
    let entries = (0..).map_while(|index| {
        let mut name = [0u16; 256]; // the longest name of a key
        let mut len = name.len() as u32;
        // SAFETY: open key; `len` is the buffer's size in characters
        let rc = unsafe {
            RegEnumKeyExW(
                key,
                index,
                name.as_mut_ptr(),
                &mut len,
                null(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        (rc == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&name[..len as usize]))
    });
    let found = entries
        .map(|name| format!("{ICON_SETTINGS}\\{name}"))
        .find(|entry| {
            number(entry, "UID") == Some(ICON_ID)
                && text(entry, "ExecutablePath").is_some_and(|p| is_program(&p, exe))
        });
    // SAFETY: opened above, not used any more
    unsafe { RegCloseKey(key) };
    found
}

/// Whether a path from the settings means our program. Windows replaces the
/// start of some paths, e.g. "C:\\Program Files", by a GUID in braces.
fn is_program(path: &str, exe: &Path) -> bool {
    if let Some((_, rest)) = path.strip_prefix('{').and_then(|p| p.split_once('}')) {
        let exe = exe.to_string_lossy().to_lowercase();
        return exe.ends_with(&rest.to_lowercase());
    }
    let real = |p: &Path| std::fs::canonicalize(p).ok();
    real(Path::new(path)).is_some_and(|p| Some(p) == real(exe))
}

fn number(key: &str, name: &str) -> Option<u32> {
    let mut value = 0u32;
    let mut size = size_of_val(&value) as u32;
    // SAFETY: zero-terminated strings; `size` is the size of `value`
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&raw mut value).cast(),
            &mut size,
        )
    };
    (rc == ERROR_SUCCESS).then_some(value)
}

fn text(key: &str, name: &str) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut size = size_of_val(&buf) as u32;
    // SAFETY: zero-terminated strings; `size` is the buffer's size in bytes
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    let chars = (size as usize / 2).saturating_sub(1); // without the zero
    (rc == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&buf[..chars]))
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
    fn program_paths() {
        let exe = std::env::current_exe().unwrap();
        let path = exe.to_str().unwrap();
        assert!(is_program(path, &exe));
        assert!(is_program(&path.to_uppercase(), &exe));
        assert!(!is_program("C:\\Windows\\explorer.exe", &exe));
        let installed = Path::new("C:\\Program Files\\UxCast\\uxcast.exe");
        let guid = "{6D809377-6AF0-444B-8957-A3773F02200E}";
        assert!(is_program(
            &format!("{guid}\\UxCast\\uxcast.exe"),
            installed
        ));
        assert!(!is_program(
            &format!("{guid}\\Other\\uxcast.exe"),
            installed
        ));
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
