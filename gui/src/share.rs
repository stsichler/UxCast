//! What happens while sharing, whatever the GUI is made with.

use std::cell::{Cell, RefCell};

use crate::cli::{self, Cast, Event, Reason, Stopper};
use crate::i18n::{tr, tr_with};

/// The GUI, as far as sharing needs it. All texts are plain, no markup.
pub trait View {
    /// Show the page for sharing, with this title and button.
    fn show_sharing(&self, title: &str, stop: &str);
    /// Below the title.
    fn show_notes(&self, notes: &str);
    /// Back to the page for choosing.
    fn show_choices(&self);
    /// A message that goes away by itself.
    fn tell(&self, text: &str);
    fn error(&self, heading: &str, message: &str);
    /// Ask a question; returns whether the user agreed.
    async fn ask(&self, question: Question<'_>) -> bool;
    /// Ask for the PIN; `None`: cancelled.
    async fn ask_pin(&self, heading: &str, text: &str) -> Option<String>;
}

pub struct Question<'a> {
    pub heading: &'a str,
    pub text: &'a str,
    /// Key of the receiver, in lines.
    pub key: &'a str,
    /// Label of the button to agree.
    pub yes: &'a str,
    /// Agreeing may do harm.
    pub careful: bool,
}

/// The cast that is running, if any.
#[derive(Default)]
pub struct Running {
    stopper: RefCell<Option<Stopper>>,
    stopped_here: Cell<bool>,
}

impl Running {
    /// The user wants it to end.
    pub fn stop(&self) {
        self.stopped_here.set(true);
        if let Some(stopper) = &*self.stopper.borrow() {
            stopper.stop();
        }
    }
}

/// Why sharing has ended.
enum End {
    Stopped(Reason),
    KeyChanged(String),
    Failed(String),
    Unknown,
}

/// Share with the receiver `name` until it ends, for whatever reason.
/// `args`: more parameters of `uxcast cast`.
pub async fn share(view: &impl View, running: &Running, name: &str, args: &[String]) {
    let mut cast = match Cast::start(name, args) {
        Ok(cast) => cast,
        Err(e) => return view.error(tr("Cannot share"), &e),
    };
    running.stopped_here.set(false);
    running.stopper.replace(Some(cast.stopper()));
    view.show_notes("");
    view.show_sharing(
        &tr_with("Connecting to {name}…", &[("name", name)]),
        tr("Cancel"),
    );
    let end = follow(view, running, &mut cast, name).await;
    running.stopper.replace(None);
    drop(cast);
    view.show_choices();
    if !running.stopped_here.get() {
        show_end(view, name, end).await;
    }
}

/// Show what the cast tells and answer its questions, until it ends.
async fn follow(view: &impl View, running: &Running, cast: &mut Cast, name: &str) -> End {
    let mut end = End::Unknown;
    let mut wrong_pin = false;
    let mut notes = Vec::new();
    while let Some(event) = cast.next().await {
        match event {
            Event::AskTrust { key, known_as } => {
                if trust(view, name, &key, known_as.as_deref()).await {
                    cast.answer("yes");
                } else {
                    running.stopped_here.set(true);
                    cast.answer("no");
                }
            }
            Event::AskPin => {
                let text = if wrong_pin {
                    tr("That PIN was wrong. Enter the new one.")
                } else {
                    tr("Enter the PIN it shows.")
                };
                let heading = tr_with("PIN of “{name}”", &[("name", name)]);
                match view.ask_pin(&heading, text).await {
                    Some(pin) => cast.answer(pin.trim()),
                    None => running.stop(),
                }
            }
            Event::WrongPin => wrong_pin = true,
            Event::KeyChanged { key } => end = End::KeyChanged(key),
            Event::Video {
                codec,
                encoder_label,
            } => {
                notes.insert(0, format!("{codec} ({encoder_label})"));
                view.show_notes(&notes.join("\n\n"));
            }
            Event::Streaming => view.show_sharing(
                &tr_with("Sharing with {name}", &[("name", name)]),
                tr("Stop"),
            ),
            Event::Stopping { reason } => end = End::Stopped(reason),
            Event::Warning { message } => {
                if !notes.contains(&message) {
                    notes.push(message);
                    view.show_notes(&notes.join("\n\n"));
                }
            }
            // It follows `KeyChanged`, too, which gets its own dialog
            Event::Error { message } if !matches!(end, End::KeyChanged(_)) => {
                end = End::Failed(message);
            }
            Event::Error { .. } | Event::Other => {}
        }
    }
    end
}

/// Whether to trust a receiver seen for the first time.
async fn trust(view: &impl View, name: &str, key: &str, known_as: Option<&str>) -> bool {
    let text = match known_as {
        Some(other) => tr_with("Its key is already known, as “{name}”:", &[("name", other)]),
        None => tr("It is not known yet. This is its key:").into(),
    };
    view.ask(Question {
        heading: &tr_with("Trust “{name}”?", &[("name", name)]),
        text: &text,
        key: &in_lines(key),
        yes: tr("Trust"),
        careful: false,
    })
    .await
}

async fn show_end(view: &impl View, name: &str, end: End) {
    match end {
        End::Stopped(Reason::Desktop) => view.tell(tr("Sharing was ended on the desktop")),
        End::Stopped(Reason::Other) => {}
        End::KeyChanged(key) => {
            let forget = Question {
                heading: &tr_with("The key of “{name}” has changed", &[("name", name)]),
                text: tr(
                    "Another device may pose as it. Forget the old key only if you know why it changed, e.g. because UxPlay was reinstalled. The new key:",
                ),
                key: &in_lines(&key),
                yes: tr("Forget old key"),
                careful: true,
            };
            if view.ask(forget).await {
                if let Err(e) = cli::run(&["forget", "--", name]).await {
                    view.error(tr("Cannot forget the key"), &e);
                }
            }
        }
        End::Failed(message) => view.error(tr("Sharing failed"), &message),
        End::Unknown => view.error(tr("Sharing failed"), tr("uxcast ended unexpectedly.")),
    }
}

/// A key in lines of 8 bytes: easier to compare.
fn in_lines(key: &str) -> String {
    let bytes: Vec<_> = key.split(':').collect();
    let lines: Vec<_> = bytes.chunks(8).map(|line| line.join(":")).collect();
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_in_lines() {
        assert_eq!(in_lines("0:1:2:3:4:5:6:7:8:9"), "0:1:2:3:4:5:6:7\n8:9");
    }
}
