//! Questions and errors.

use adw::prelude::*;

use crate::i18n::tr;
use crate::share::Question;

const YES: &str = "yes";
const NO: &str = "no";

/// Returns whether the user chose `yes`.
async fn choose(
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

pub async fn ask(parent: &impl IsA<gtk::Widget>, question: &Question<'_>) -> bool {
    let dialog = adw::AlertDialog::new(Some(question.heading), Some(question.text));
    let key = gtk::Label::builder()
        .label(question.key)
        .selectable(true)
        .can_focus(false)
        .css_classes(["monospace"])
        .build();
    dialog.set_extra_child(Some(&key));
    let look = if question.careful {
        adw::ResponseAppearance::Destructive
    } else {
        adw::ResponseAppearance::Suggested
    };
    choose(parent, &dialog, question.yes, look).await
}

/// The PIN the receiver shows; `None`: cancelled.
pub async fn pin(parent: &impl IsA<gtk::Widget>, heading: &str, text: &str) -> Option<String> {
    let dialog = adw::AlertDialog::new(Some(heading), Some(text));
    let entry = gtk::Entry::builder()
        .input_purpose(gtk::InputPurpose::Pin)
        .activates_default(true)
        .xalign(0.5)
        .build();
    dialog.set_extra_child(Some(&entry));
    dialog.set_default_response(Some(YES));
    dialog.set_focus(Some(&entry));
    let look = adw::ResponseAppearance::Suggested;
    let yes = choose(parent, &dialog, tr("Connect"), look).await;
    yes.then(|| entry.text().into())
}

pub fn error(parent: &impl IsA<gtk::Widget>, heading: &str, message: &str) {
    let dialog = adw::AlertDialog::new(Some(heading), Some(message));
    dialog.add_response("close", tr("Close"));
    dialog.present(Some(parent));
}
