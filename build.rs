//! Sets `gst` where GStreamer captures and encodes, and `software_encoders`
//! where x264 and OpenH264 are supported.
//!
//! Linux: exports the functions of `va_buffers.rs` and `memdup.rs` in
//! `src/media/gst/linux` from the executable, so that GStreamer calls them instead
//! of the originals.
//!
//! Windows: gives the executable its icon.

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let linux = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux");
    println!("cargo:rustc-check-cfg=cfg(gst)");
    if linux || std::env::var_os("CARGO_FEATURE_GSTREAMER").is_some() {
        println!("cargo:rustc-cfg=gst");
    }
    println!("cargo:rustc-check-cfg=cfg(software_encoders)");
    if linux || std::env::var_os("CARGO_FEATURE_SOFTWARE_ENCODERS").is_some() {
        println!("cargo:rustc-cfg=software_encoders");
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        icon();
    }
    if !linux {
        return;
    }
    for f in [
        "vaCreateBuffer",
        "vaDestroyBuffer",
        "vaDestroyContext",
        "vaTerminate",
        "gst_buffer_new_memdup",
    ] {
        println!("cargo:rustc-link-arg-bins=-Wl,--export-dynamic-symbol={f}");
    }
}

/// Pass `data/uxcast.ico` to Microsoft's linker, as a compiled resource file.
fn icon() {
    const FILE: &str = "data/uxcast.ico";
    println!("cargo:rerun-if-changed={FILE}");
    let ico = std::fs::read(FILE).expect("icon");
    let out = std::env::var_os("OUT_DIR").expect("set by Cargo");
    let out = Path::new(&out).join("icon.res");
    std::fs::write(&out, resources(&ico)).expect("cannot write the icon");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

/// The pictures of an icon file as resources 1, 2, ... and their list.
fn resources(ico: &[u8]) -> Vec<u8> {
    const ICON: u16 = 3;
    const GROUP_ICON: u16 = 14;
    let u32_at = |at: usize| u32::from_le_bytes(ico[at..at + 4].try_into().unwrap()) as usize;
    let count = u16::from_le_bytes([ico[4], ico[5]]);
    let mut file = Vec::new();
    add(&mut file, 0, 0, &[]); // marks the format
    let mut list = ico[..6].to_vec();
    for i in 0..count {
        // Size and format, length, position
        let entry = 6 + 16 * usize::from(i);
        let (length, start) = (u32_at(entry + 8), u32_at(entry + 12));
        add(&mut file, ICON, i + 1, &ico[start..start + length]);
        list.extend(&ico[entry..entry + 12]);
        list.extend((i + 1).to_le_bytes());
    }
    add(&mut file, GROUP_ICON, 1, &list);
    file
}

fn add(file: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
    file.extend((data.len() as u32).to_le_bytes());
    file.extend(32u32.to_le_bytes()); // length of this header
    for number in [0xffff, kind, 0xffff, id] {
        file.extend(number.to_le_bytes());
    }
    file.extend([0; 16]); // no version, language or flags
    file.extend(data);
    file.resize(file.len().next_multiple_of(4), 0);
}
