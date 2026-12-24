//! Sets `slint_window` where the window is made with Slint, not GTK.
//!
//! Windows: gives the executable its icon.

#[path = "../packaging/windows/icon.rs"]
mod icon;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    let feature = |name: &str| std::env::var_os(format!("CARGO_FEATURE_{name}")).is_some();
    println!("cargo:rustc-check-cfg=cfg(slint_window)");
    if windows || (feature("SLINT") && !feature("GTK")) {
        println!("cargo:rustc-cfg=slint_window");
    } else if !feature("GTK") {
        panic!("choose what to make the window with: --features slint or gtk");
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        icon::link("../data/uxcast.ico");
    }
}
