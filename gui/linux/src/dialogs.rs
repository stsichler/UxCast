//! Questions and errors.

use adw::prelude::*;

use crate::i18n::{tr, tr_with};

const YES: &str = "yes";
const NO: &str = "no";

/// Returns whether the user chose `yes`.
async fn ask(
    parent: &impl IsA<gtk::Widget>,
    dialog: &adw::AlertDialog,
    yes: &str,
    look: adw::ResponseAppearance,
) -> bool {
    dialog.add_responses(&[(NO, tr("Cancel")), (YES, yes)]);
    dialog.set_response_appearance(YES, look);
    dialog.set_close_response(NO);
    dialog.clone().choose_future(Some(parent)).await == YES
}

fn key_label(key: &str) -> gtk::Label {
    // In lines of 8 bytes: easier to compare
    let bytes: Vec<_> = key.split(':').collect();
    let lines: Vec<_> = bytes.chunks(8).map(|line| line.join(":")).collect();
    gtk::Label::builder()
        .label(lines.join("\n"))
        .selectable(true)
        .can_focus(false)
        .css_classes(["monospace"])
        .build()
}

/// Whether to trust a receiver seen for the first time.
pub async fn trust(
    parent: &impl IsA<gtk::Widget>,
    name: &str,
    key: &str,
    known_as: Option<&str>,
) -> bool {
    let mut body = tr("It is not known yet. This is its key:").to_owned();
    if let Some(other) = known_as {
        body = tr_with("Its key is already known, as “{name}”:", &[("name", other)]);
    }
    let dialog = adw::AlertDialog::new(
        Some(&tr_with("Trust “{name}”?", &[("name", name)])),
        Some(&body),
    );
    dialog.set_extra_child(Some(&key_label(key)));
    ask(
        parent,
        &dialog,
        tr("Trust"),
        adw::ResponseAppearance::Suggested,
    )
    .await
}

/// The PIN the receiver shows; `None`: cancelled.
pub async fn pin(parent: &impl IsA<gtk::Widget>, name: &str, wrong: bool) -> Option<String> {
    let body = if wrong {
        tr("That PIN was wrong. Enter the new one.")
    } else {
        tr("Enter the PIN it shows.")
    };
    let dialog = adw::AlertDialog::new(
        Some(&tr_with("PIN of “{name}”", &[("name", name)])),
        Some(body),
    );
    let entry = gtk::Entry::builder()
        .input_purpose(gtk::InputPurpose::Pin)
        .activates_default(true)
        .xalign(0.5)
        .build();
    dialog.set_extra_child(Some(&entry));
    dialog.set_default_response(Some(YES));
    dialog.set_focus(Some(&entry));
    let yes = ask(
        parent,
        &dialog,
        tr("Connect"),
        adw::ResponseAppearance::Suggested,
    )
    .await;
    yes.then(|| entry.text().trim().to_owned())
}

/// Whether to forget the old key of a receiver that has a new one.
pub async fn key_changed(parent: &impl IsA<gtk::Widget>, name: &str, key: &str) -> bool {
    let body = tr(
        "Another device may pose as it. Forget the old key only if you know why it changed, e.g. because UxPlay was reinstalled. The new key:",
    );
    let heading = tr_with("The key of “{name}” has changed", &[("name", name)]);
    let dialog = adw::AlertDialog::new(Some(&heading), Some(body));
    dialog.set_extra_child(Some(&key_label(key)));
    ask(
        parent,
        &dialog,
        tr("Forget old key"),
        adw::ResponseAppearance::Destructive,
    )
    .await
}

pub fn error(parent: &impl IsA<gtk::Widget>, heading: &str, message: &str) {
    let dialog = adw::AlertDialog::new(Some(heading), Some(message));
    dialog.add_response("close", tr("Close"));
    dialog.present(Some(parent));
}
