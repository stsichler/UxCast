//! Gives an executable its icon; part of the build scripts.

use std::path::Path;

/// Pass the icon to Microsoft's linker, as a compiled resource file.
pub fn link(file: &str) {
    println!("cargo:rerun-if-changed={file}");
    let ico = std::fs::read(file).expect("icon");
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
