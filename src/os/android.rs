//! What differs from Linux on Android.

use super::{config_home, create_private_dir, open_private};

/// Identifies this device; empty if unknown. Android tells programs nothing
/// that does, so this is a random number kept with the settings.
pub fn machine_id() -> Vec<u8> {
    stored_id().unwrap_or_default()
}

fn stored_id() -> Option<Vec<u8>> {
    let dir = config_home()?.join("uxcast");
    let path = dir.join("machine-id");
    let read = || std::fs::read(&path).ok().filter(|id| id.len() == ID_LEN);
    if let Some(id) = read() {
        return Some(id);
    }
    let mut id = [0; ID_LEN];
    getrandom::fill(&mut id).ok()?;
    create_private_dir(&dir).ok()?;
    // Complete or not there at all, also if two processes do this at once
    let new = dir.join(format!("machine-id.{}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    let written = open_private(options.write(true).create(true).truncate(true), &new)
        .and_then(|mut file| std::io::Write::write_all(&mut file, &id))
        .and_then(|()| std::fs::rename(&new, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    read()
}

const ID_LEN: usize = 16;

/// The model, e.g. "Pixel 9".
pub fn host_name() -> Option<String> {
    let mut value = [0u8; libc::PROP_VALUE_MAX as usize];
    // SAFETY: a C string, and room for the longest value
    let len = unsafe {
        libc::__system_property_get(c"ro.product.model".as_ptr(), value.as_mut_ptr().cast())
    };
    let value = value.get(..usize::try_from(len).ok()?)?;
    Some(String::from_utf8_lossy(value).into_owned())
}
