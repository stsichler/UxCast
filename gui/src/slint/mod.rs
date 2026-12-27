//! The GUI made with Slint (`window.slint`).

use std::cell::{Cell, RefCell};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::Duration;

use futures_channel::oneshot;
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, VecModel};

use crate::choices::{Choice, cast_args, choices, place};
use crate::cli;
use crate::i18n::tr;
use crate::search::{Found, PAUSE, Presence, explain};
use crate::settings::{self, Setting, Settings};
use crate::share::{Question, Running, View, share};

slint::slint! {
    #[edition = "1.19"]
    export { MainWindow, Texts } from "src/slint/window.slint";
}

/// How long a message stays that goes away by itself.
const MESSAGE: Duration = Duration::from_secs(5);

/// Whether the user agreed, and what they entered.
type Answer = (bool, SharedString);

struct Ui {
    window: MainWindow,
    choices: RefCell<Vec<Choice>>,
    found: RefCell<Found>,
    presence: Presence,
    running: Running,
    /// Gets the answer to the dialog that is open.
    answer: Cell<Option<oneshot::Sender<Answer>>>,
    message: Timer,
    settings: RefCell<Settings>,
    /// What each of them can be, as shown in their dialog.
    offered: RefCell<Vec<Vec<settings::Choice>>>,
    /// Why they are not saved; shown when their dialog closes, as an open list would hide it.
    unsaved: RefCell<Option<String>>,
}

pub fn run() -> ExitCode {
    let result = new_window().and_then(|window| {
        let ui = Rc::new(Ui {
            window,
            choices: RefCell::default(),
            found: RefCell::default(),
            presence: Presence::default(),
            running: Running::default(),
            answer: Cell::default(),
            message: Timer::default(),
            settings: RefCell::new(Settings::load()),
            offered: RefCell::default(),
            unsaved: RefCell::default(),
        });
        ui.connect();
        let result = ui.window.run();
        ui.running.stop();
        result
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The window; on Linux named after the .desktop file, for the icon.
///
/// Not with `slint::set_xdg_app_id`: That leaves the instance in `WM_CLASS` empty, and Cinnamon
/// then takes the window for any program with an empty `StartupWMClass=`, such as Remmina.
fn new_window() -> Result<MainWindow, slint::PlatformError> {
    #[cfg(not(windows))]
    slint::BackendSelector::new()
        .with_winit_window_attributes_hook(|attributes| {
            use slint::winit_030::winit::platform::x11::WindowAttributesExtX11;
            // Wayland uses the same name
            attributes.with_name(crate::APP_ID, crate::APP_ID)
        })
        .select()?;
    MainWindow::new()
}

/// Run `task` in the thread of the GUI.
fn spawn(task: impl Future<Output = ()> + 'static) {
    // Fails only without a window
    let _ = slint::spawn_local(task);
}

async fn sleep(time: Duration) {
    let (done, waiting) = oneshot::channel();
    Timer::single_shot(time, move || {
        let _ = done.send(());
    });
    let _ = waiting.await;
}

fn model<T: Clone + 'static>(entries: impl Iterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from_iter(entries))
}

impl Ui {
    fn connect(self: &Rc<Self>) {
        let texts = self.window.global::<Texts>();
        texts.set_what(tr("What to share").into());
        texts.set_source(tr("Source").into());
        texts.set_sound(tr("Sound").into());
        texts.set_where_to(tr("Where to").into());
        texts.set_share(tr("Share").into());
        texts.set_cancel(tr("Cancel").into());
        texts.set_close(tr("Close").into());
        texts.set_about(tr("About UxCast").into());
        texts.set_settings(tr("Settings").into());
        texts.set_menu(tr("Main Menu").into());
        self.window
            .set_none_title(tr("Searching for receivers…").into());

        let ui = Rc::downgrade(self);
        self.window.on_share(move || {
            if let Some(ui) = ui.upgrade() {
                spawn(async move { ui.share().await });
            }
        });
        let ui = Rc::downgrade(self);
        self.window.on_stop(move || {
            if let Some(ui) = ui.upgrade() {
                ui.running.stop();
            }
        });
        let ui = Rc::downgrade(self);
        self.window.on_about(move || {
            if let Some(ui) = ui.upgrade() {
                ui.about();
            }
        });
        let ui = Rc::downgrade(self);
        self.window.on_open_settings(move || {
            if let Some(ui) = ui.upgrade() {
                spawn(async move { ui.open_settings().await });
            }
        });
        let ui = Rc::downgrade(self);
        self.window.on_set(move |setting, choice| {
            if let Some(ui) = ui.upgrade() {
                ui.set(setting as usize, choice as usize);
            }
        });
        let ui = Rc::downgrade(self);
        self.window.on_settings_closed(move || {
            if let Some(ui) = ui.upgrade() {
                ui.window.set_setting(false);
                if let Some(e) = ui.unsaved.take() {
                    ui.error(tr("Cannot save the settings"), &e);
                }
            }
        });
        let ui = Rc::downgrade(self);
        self.window.on_answered(move |yes, text| {
            if let Some(ui) = ui.upgrade() {
                ui.window.set_asking(false);
                if let Some(answer) = ui.answer.take() {
                    let _ = answer.send((yes, text));
                }
            }
        });
        let ui = Rc::downgrade(self);
        self.window.window().on_winit_window_event(move |_, event| {
            if let (WindowEvent::Focused(here), Some(ui)) = (event, ui.upgrade()) {
                ui.presence.set(*here);
                ui.window.set_searching(*here);
            }
            EventResult::Propagate
        });
        let ui = Rc::clone(self);
        spawn(async move { ui.search().await });
    }

    /// Keep both lists up to date while the user is at the window.
    async fn search(self: &Rc<Self>) {
        loop {
            self.presence.wait().await;
            if !self.window.get_sharing() {
                let ui = Rc::clone(self);
                spawn(async move { ui.update_sources().await });
                let result = cli::receivers().await;
                self.show_receivers(result);
            }
            sleep(PAUSE).await;
        }
    }

    async fn update_sources(&self) {
        let new = choices(&cli::sources().await);
        if *self.choices.borrow() == new {
            return;
        }
        let place = place(&new, self.chosen().as_ref());
        self.window
            .set_sources(model(new.iter().map(|c| c.label.as_str().into())));
        self.window.set_source(place as i32);
        self.choices.replace(new);
    }

    fn chosen(&self) -> Option<Choice> {
        let place = usize::try_from(self.window.get_source()).ok()?;
        self.choices.borrow().get(place).cloned()
    }

    fn chosen_receiver(&self) -> Option<SharedString> {
        Some(self.window.get_receiver()).filter(|name| !name.is_empty())
    }

    fn show_receivers(&self, result: Result<Vec<String>, String>) {
        let (now, title, text) = explain(result);
        self.window.set_none_title(title.into());
        self.window.set_none_text(text.into());
        let mut found = self.found.borrow_mut();
        if found.update(now).none() {
            return;
        }
        let chosen = self.chosen_receiver();
        let chosen = found.choose(chosen.as_deref());
        let entry = |name: &str| Entry {
            name: name.into(),
            chosen: chosen == Some(name),
        };
        self.window.set_receivers(model(found.names().map(entry)));
        self.window.set_receiver(chosen.unwrap_or_default().into());
    }

    async fn share(&self) {
        let Some(receiver) = self.chosen_receiver() else {
            return;
        };
        let sound = self.window.get_sound();
        let args = cast_args(self.chosen().as_ref(), sound, &self.settings.borrow());
        share(self, &self.running, &receiver, &args).await;
    }

    async fn open_settings(&self) {
        let encoders = cli::encoders().await;
        let (mut rows, mut offered) = (Vec::new(), Vec::new());
        for setting in Setting::ALL {
            let (choices, place) = self.settings.borrow().choices(setting, &encoders);
            rows.push(SettingRow {
                title: setting.title().into(),
                choices: model(choices.iter().map(|c| c.label.as_str().into())),
                chosen: place as i32,
            });
            offered.push(choices);
        }
        self.offered.replace(offered);
        self.window.set_settings(model(rows.into_iter()));
        self.window.set_setting(true);
    }

    fn set(&self, setting: usize, choice: usize) {
        let offered = self.offered.borrow();
        let choice = offered.get(setting).and_then(|all| all.get(choice));
        if let (Some(&setting), Some(choice)) = (Setting::ALL.get(setting), choice) {
            let result = self.settings.borrow_mut().set(setting, &choice.value);
            self.unsaved.replace(result.err());
        }
    }

    fn open_dialog(&self, mut dialog: DialogContent) -> oneshot::Receiver<Answer> {
        let (sender, answer) = oneshot::channel();
        // One that is still open counts as cancelled
        self.answer.set(Some(sender));
        dialog.number = self.window.get_dialog().number.wrapping_add(1);
        self.window.set_dialog(dialog);
        self.window.set_asking(true);
        answer
    }

    fn about(&self) {
        drop(
            self.open_dialog(DialogContent {
                heading: concat!("UxCast ", env!("CARGO_PKG_VERSION")).into(),
                text: [
                    tr("Mirror the desktop to a UxPlay receiver"),
                    tr("Made entirely with AI"),
                    env!("CARGO_PKG_REPOSITORY"),
                    "© Stefan Sichler, GPL 3",
                ]
                .join("\n")
                .into(),
                ..Default::default()
            }),
        );
    }
}

impl View for Ui {
    fn show_sharing(&self, title: &str, stop: &str) {
        self.window.set_message("".into());
        self.window.set_status(title.into());
        self.window.set_stop_label(stop.into());
        if !self.window.get_sharing() {
            self.window.set_stopping(false);
            self.window.set_sharing(true);
        }
    }

    fn show_notes(&self, notes: &str) {
        self.window.set_notes(notes.into());
    }

    fn show_choices(&self) {
        self.window.set_sharing(false);
    }

    fn tell(&self, text: &str) {
        self.window.set_message(text.into());
        let window = self.window.as_weak();
        self.message
            .start(slint::TimerMode::SingleShot, MESSAGE, move || {
                if let Some(window) = window.upgrade() {
                    window.set_message("".into());
                }
            });
    }

    fn error(&self, heading: &str, message: &str) {
        drop(self.open_dialog(DialogContent {
            heading: heading.into(),
            text: message.into(),
            ..Default::default()
        }));
    }

    async fn ask(&self, question: Question<'_>) -> bool {
        let answer = self.open_dialog(DialogContent {
            heading: question.heading.into(),
            text: question.text.into(),
            key: question.key.into(),
            yes: question.yes.into(),
            careful: question.careful,
            ..Default::default()
        });
        answer.await.is_ok_and(|(yes, _)| yes)
    }

    async fn ask_pin(&self, heading: &str, text: &str) -> Option<String> {
        let answer = self.open_dialog(DialogContent {
            heading: heading.into(),
            text: text.into(),
            yes: tr("Connect").into(),
            pin: true,
            ..Default::default()
        });
        let (yes, pin) = answer.await.ok()?;
        yes.then(|| pin.into())
    }
}
