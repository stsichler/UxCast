//! The window: one page to choose, one while sharing.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use crate::APP_ID;
use crate::choices::{Choice, choices};
use crate::cli::{self, Receiver};
use crate::i18n::tr;
use crate::share::{Question, Running, View, share};

use super::dialogs;

/// Pause between two searches for receivers, in seconds.
const PAUSE: u32 = 2;
/// A receiver goes from the list if this many searches in a row miss it.
const MISSES: u32 = 2;

const CHOOSE: &str = "choose";
const SHARE: &str = "share";

struct Found {
    receiver: Receiver,
    row: adw::ActionRow,
    check: gtk::CheckButton,
    missed: u32,
}

struct Ui {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    pages: gtk::Stack,
    source: adw::ComboRow,
    choices: RefCell<Vec<Choice>>,
    sound: adw::SwitchRow,
    receivers: adw::PreferencesGroup,
    /// Shown while there are no receivers.
    none: adw::ActionRow,
    found: RefCell<Vec<Found>>,
    /// Not in the window: gives the others their group, and is on if none is.
    nobody: gtk::CheckButton,
    start: gtk::Button,
    status: adw::StatusPage,
    stop: gtk::Button,
    running: Running,
}

pub fn open(app: &adw::Application) {
    gtk::Window::set_default_icon_name(APP_ID);
    let ui = Ui::new(app);
    ui.connect();
    ui.window.present();
}

impl Ui {
    fn new(app: &adw::Application) -> Rc<Self> {
        let source = adw::ComboRow::builder()
            .title(tr("Source"))
            .list_factory(&whole_labels())
            .build();
        let sound = adw::SwitchRow::builder()
            .title(tr("Sound"))
            .active(true)
            .build();
        let what = adw::PreferencesGroup::builder()
            .title(tr("What to share"))
            .build();
        what.add(&source);
        what.add(&sound);

        let spinner = gtk::Spinner::builder().spinning(true).build();
        let receivers = adw::PreferencesGroup::builder()
            .title(tr("Where to"))
            .header_suffix(&spinner)
            .build();
        let none = adw::ActionRow::builder()
            .title(tr("Searching for receivers…"))
            .build();
        receivers.add(&none);

        let start = gtk::Button::builder()
            .label(tr("Share"))
            .halign(gtk::Align::Center)
            .css_classes(["suggested-action", "pill"])
            .sensitive(false)
            .build();
        let button = adw::PreferencesGroup::new();
        button.add(&start);
        let page = adw::PreferencesPage::new();
        for group in [&what, &receivers, &button] {
            page.add(group);
        }

        let stop = gtk::Button::builder()
            .label(tr("Stop"))
            .halign(gtk::Align::Center)
            .css_classes(["destructive-action", "pill"])
            .build();
        let status = adw::StatusPage::builder()
            .icon_name(APP_ID)
            .child(&stop)
            .build();

        let pages = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        pages.add_named(&page, Some(CHOOSE));
        pages.add_named(&status, Some(SHARE));
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&pages));

        let about = gio::ActionEntry::builder("about")
            .activate(|window: &adw::ApplicationWindow, _, _| about_dialog().present(Some(window)))
            .build();
        let entries = gio::Menu::new();
        entries.append(Some(tr("About UxCast")), Some("win.about"));
        let menu = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text(tr("Main Menu"))
            .menu_model(&entries)
            .primary(true)
            .build();
        let header = adw::HeaderBar::new();
        header.pack_end(&menu);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&toasts));
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("UxCast")
            .default_width(440)
            .default_height(560)
            .content(&view)
            .build();
        window.add_action_entries([about]);

        Rc::new(Self {
            window,
            toasts,
            pages,
            source,
            choices: RefCell::default(),
            sound,
            receivers,
            none,
            found: RefCell::default(),
            nobody: gtk::CheckButton::builder().active(true).build(),
            start,
            status,
            stop,
            running: Running::default(),
        })
    }

    fn connect(self: &Rc<Self>) {
        let ui = Rc::clone(self);
        self.start.connect_clicked(move |_| {
            let ui = Rc::clone(&ui);
            glib::spawn_future_local(async move { ui.share().await });
        });
        let ui = Rc::clone(self);
        self.stop.connect_clicked(move |_| {
            ui.stop.set_sensitive(false);
            ui.running.stop();
        });
        // Other windows may have come and gone while this one was in the back
        let ui = Rc::clone(self);
        self.window.connect_is_active_notify(move |window| {
            if window.is_active() {
                let ui = Rc::clone(&ui);
                glib::spawn_future_local(async move { ui.update_sources().await });
            }
        });
        let ui = Rc::clone(self);
        glib::spawn_future_local(async move {
            ui.update_sources().await;
            ui.search().await;
        });
    }

    async fn update_sources(&self) {
        // Without a list the whole screen remains
        let new = choices(&cli::sources().await.unwrap_or_default());
        if *self.choices.borrow() == new {
            return;
        }
        let chosen = self.chosen();
        let labels: Vec<_> = new.iter().map(|c| c.label.as_str()).collect();
        self.source.set_model(Some(&gtk::StringList::new(&labels)));
        let same = |c: &Choice| chosen.as_ref().is_some_and(|old| old.args == c.args);
        let place = new.iter().position(same).unwrap_or(0);
        self.source.set_selected(place as u32);
        self.choices.replace(new);
    }

    fn chosen(&self) -> Option<Choice> {
        let place = self.source.selected() as usize;
        self.choices.borrow().get(place).cloned()
    }

    /// Keep the list of receivers up to date, as long as the window exists.
    async fn search(self: &Rc<Self>) {
        loop {
            if self.pages.visible_child_name().as_deref() == Some(CHOOSE) {
                let result = cli::receivers().await;
                self.show_receivers(result);
            }
            glib::timeout_future_seconds(PAUSE).await;
        }
    }

    fn show_receivers(self: &Rc<Self>, result: Result<Vec<Receiver>, String>) {
        let (now, title, hint) = match result {
            Ok(now) => (
                now,
                tr("No receivers found"),
                tr("Is UxPlay running, with -open?"),
            ),
            Err(e) => {
                self.none.set_title(tr("Cannot search for receivers"));
                self.none.set_subtitle(&glib::markup_escape_text(&e));
                (Vec::new(), "", "")
            }
        };
        if !title.is_empty() {
            self.none.set_title(title);
            self.none.set_subtitle(hint);
        }
        let mut found = self.found.borrow_mut();
        found.retain_mut(|f| {
            let there = now.contains(&f.receiver);
            f.missed = if there { 0 } else { f.missed + 1 };
            let keep = f.missed < MISSES;
            if !keep {
                if f.check.is_active() {
                    self.nobody.set_active(true);
                }
                self.receivers.remove(&f.row);
            }
            keep
        });
        for receiver in now {
            if found.iter().any(|f| f.receiver == receiver) {
                continue;
            }
            let check = gtk::CheckButton::builder().group(&self.nobody).build();
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&receiver.name))
                .activatable_widget(&check)
                .build();
            row.add_prefix(&check);
            let ui = Rc::downgrade(self);
            check.connect_toggled(move |_| {
                if let Some(ui) = ui.upgrade() {
                    ui.start.set_sensitive(!ui.nobody.is_active());
                }
            });
            self.receivers.add(&row);
            found.push(Found {
                receiver,
                row,
                check,
                missed: 0,
            });
        }
        self.none.set_visible(found.is_empty());
        let only = match &found[..] {
            [one] if self.nobody.is_active() => Some(one.check.clone()),
            _ => None,
        };
        drop(found);
        if let Some(check) = only {
            check.set_active(true);
        }
        self.start.set_sensitive(!self.nobody.is_active());
    }

    /// Share until it ends, for whatever reason.
    async fn share(&self) {
        let chosen = |f: &&Found| f.check.is_active();
        let name = self
            .found
            .borrow()
            .iter()
            .find(chosen)
            .map(|f| f.receiver.name.clone());
        let Some(name) = name else {
            return;
        };
        let mut args = self.chosen().map(|c| c.args).unwrap_or_default();
        if !self.sound.is_active() {
            args.push("--no-audio".into());
        }
        share(self, &self.running, &name, &args).await;
    }
}

impl View for Ui {
    fn show_sharing(&self, title: &str, stop: &str) {
        self.status.set_title(&glib::markup_escape_text(title));
        self.stop.set_label(stop);
        if self.pages.visible_child_name().as_deref() != Some(SHARE) {
            self.stop.set_sensitive(true);
            self.pages.set_visible_child_name(SHARE);
        }
    }

    fn show_notes(&self, notes: &str) {
        let text = (!notes.is_empty()).then(|| glib::markup_escape_text(notes));
        self.status.set_description(text.as_deref());
    }

    fn show_choices(&self) {
        self.pages.set_visible_child_name(CHOOSE);
    }

    fn tell(&self, text: &str) {
        let toast = adw::Toast::builder().title(text).use_markup(false);
        self.toasts.add_toast(toast.build());
    }

    fn error(&self, heading: &str, message: &str) {
        dialogs::error(&self.window, heading, message);
    }

    async fn ask(&self, question: Question<'_>) -> bool {
        dialogs::ask(&self.window, &question).await
    }

    async fn ask_pin(&self, heading: &str, text: &str) -> Option<String> {
        dialogs::pin(&self.window, heading, text).await
    }
}

/// Shows the entries of a list in full; the usual ones are cut early.
fn whole_labels() -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
            item.set_child(Some(&gtk::Label::builder().xalign(0.0).build()));
        }
    });
    factory.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>();
        let label = item.and_then(|i| i.child().and_downcast::<gtk::Label>());
        let text = item.and_then(|i| i.item().and_downcast::<gtk::StringObject>());
        if let (Some(label), Some(text)) = (label, text) {
            label.set_label(&text.string());
        }
    });
    factory
}

fn about_dialog() -> adw::AboutDialog {
    adw::AboutDialog::builder()
        .application_name("UxCast")
        .application_icon(APP_ID)
        .version(env!("CARGO_PKG_VERSION"))
        .comments(format!(
            "{}\n{}",
            tr("Mirror the desktop to a UxPlay receiver"),
            tr("Made entirely with AI")
        ))
        .website(env!("CARGO_PKG_REPOSITORY"))
        .license_type(gtk::License::Gpl30)
        .build()
}
