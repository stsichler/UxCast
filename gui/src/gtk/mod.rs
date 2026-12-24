//! The window made with GTK 4 and libadwaita.

use std::process::ExitCode;

use adw::prelude::*;

mod dialogs;
#[allow(clippy::module_inception)]
mod window;

pub fn run() -> ExitCode {
    let app = adw::Application::builder()
        .application_id(crate::APP_ID)
        .build();
    app.connect_activate(|app| match app.active_window() {
        Some(open) => open.present(),
        None => window::open(app),
    });
    ExitCode::from(app.run().get())
}
