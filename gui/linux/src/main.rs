//! A small window to choose what to share with which receiver. The program
//! `uxcast` does the rest; this one only starts it (see [`cli`]).

#[cfg(target_os = "linux")]
mod choices;
#[cfg(target_os = "linux")]
mod cli;
#[cfg(target_os = "linux")]
mod dialogs;
#[cfg(target_os = "linux")]
mod i18n;
#[cfg(target_os = "linux")]
mod window;

#[cfg(target_os = "linux")]
fn main() -> gtk::glib::ExitCode {
    use adw::prelude::*;

    let app = adw::Application::builder()
        .application_id(window::APP_ID)
        .build();
    app.connect_activate(|app| match app.active_window() {
        Some(open) => open.present(),
        None => window::open(app),
    });
    app.run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("This window is for Linux only.");
}
