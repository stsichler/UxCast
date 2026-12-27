//! The program `uxcast`, which does all the work: its lists and the events of
//! `uxcast cast --json` (see `src/status.rs` there).

use std::cell::RefCell;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::process::{ChildStdin, Command, Stdio};
use std::rc::Rc;
use std::thread;

use futures_channel::{mpsc, oneshot};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::i18n::{tr, tr_with};

/// Seconds to listen for receivers, each time.
const SCAN_SECONDS: &str = "3";

#[derive(Debug, Deserialize)]
struct Receiver {
    name: String,
    /// Whether it accepts UxCast.
    open: bool,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
pub struct Sources {
    /// Only the desktop may show what there is (Wayland).
    pub ask: bool,
    pub monitors: Vec<Monitor>,
    pub windows: Vec<Window>,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Monitor {
    pub name: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Window {
    pub id: String,
    pub title: String,
    pub program: String,
}

/// A video encoder of this computer.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Encoder {
    /// For `--encoder`.
    pub name: String,
    pub label: String,
}

/// What `uxcast cast --json` tells, as far as shown here.
#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    AskTrust {
        key: String,
        known_as: Option<String>,
    },
    AskPin,
    WrongPin,
    KeyChanged {
        key: String,
    },
    Video {
        codec: String,
        encoder_label: String,
    },
    Streaming,
    Stopping {
        reason: Reason,
    },
    Warning {
        message: String,
    },
    Error {
        message: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Desktop,
    #[serde(other)]
    Other,
}

/// `uxcast` next to this program, else the one in `PATH`.
fn program() -> OsString {
    let name = format!("uxcast{}", std::env::consts::EXE_SUFFIX);
    std::env::current_exe()
        .ok()
        .map(|own| own.with_file_name(&name))
        .filter(|p| p.is_file())
        .map_or(name.into(), Into::into)
}

fn command(args: &[&str]) -> Command {
    let mut command = Command::new(program());
    command.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

fn cannot_start(e: &std::io::Error) -> String {
    tr_with("Cannot start uxcast: {error}", &[("error", &e.to_string())])
}

/// Run `uxcast` to the end; returns what it prints.
pub async fn run(args: &[&str]) -> Result<String, String> {
    let mut command = command(args);
    command.stdin(Stdio::null());
    let (done, result) = oneshot::channel();
    thread::spawn(move || done.send(command.output()));
    let output = result.await.map_err(|e| e.to_string())?;
    let output = output.map_err(|e| cannot_start(&e))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into())
    } else {
        Err(first_error(&String::from_utf8_lossy(&output.stderr)))
    }
}

/// The error without the causes, which are for the terminal.
fn first_error(output: &str) -> String {
    let error = output.trim().trim_start_matches("Error: ");
    let error = error.split("\n\nCaused by:").next().unwrap_or(error);
    error.into()
}

async fn list<T: DeserializeOwned>(args: &[&str]) -> Result<T, String> {
    serde_json::from_str(&run(args).await?)
        .map_err(|_| tr("uxcast and uxcast-gui are of different versions").into())
}

/// Names of the receivers that accept UxCast.
pub async fn receivers() -> Result<Vec<String>, String> {
    let all: Vec<Receiver> = list(&["scan", "--json", "--timeout", SCAN_SECONDS]).await?;
    Ok(all.into_iter().filter(|r| r.open).map(|r| r.name).collect())
}

/// Without a list the whole screen remains.
pub async fn sources() -> Sources {
    list(&["sources", "--json"]).await.unwrap_or_default()
}

/// The encoders of this computer, looked up once; without a list there is only
/// the automatic choice.
pub async fn encoders() -> Vec<Encoder> {
    thread_local! {
        static KNOWN: RefCell<Vec<Encoder>> = RefCell::default();
    }
    let known = KNOWN.with_borrow(Vec::clone);
    if !known.is_empty() {
        return known;
    }
    let all: Vec<Encoder> = list(&["encoders", "--json"]).await.unwrap_or_default();
    KNOWN.set(all.clone());
    all
}

/// A running cast. It ends when this is dropped, or this program ends: that
/// closes its standard input.
pub struct Cast {
    stopper: Stopper,
    events: mpsc::UnboundedReceiver<Event>,
}

/// For stopping a cast from elsewhere, at any time.
#[derive(Clone)]
pub struct Stopper {
    input: Rc<RefCell<Option<ChildStdin>>>,
}

impl Cast {
    pub fn start(receiver: &str, args: &[String]) -> Result<Self, String> {
        let mut all = vec!["cast", "--json"];
        all.extend(args.iter().map(String::as_str));
        all.extend(["--", receiver]);
        let mut command = command(&all);
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        if cfg!(windows) {
            command.stderr(Stdio::null()); // there is no terminal
        }
        let mut process = command.spawn().map_err(|e| cannot_start(&e))?;
        let input = process.stdin.take();
        let output = process.stdout.take().ok_or("no output of uxcast")?;
        let stopper = Stopper {
            input: Rc::new(RefCell::new(input)),
        };
        let (sender, events) = mpsc::unbounded();
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else { break };
                // A line this version does not understand does no harm
                let event = serde_json::from_str(&line).unwrap_or(Event::Other);
                // Read on if nobody listens: the cast must not get stuck
                let _ = sender.unbounded_send(event);
            }
            let _ = process.wait();
        });
        Ok(Self { stopper, events })
    }

    /// The next event; `None` when the cast has ended.
    pub async fn next(&mut self) -> Option<Event> {
        self.events.recv().await.ok()
    }

    /// Answer a question. If the cast has ended meanwhile, `next` tells.
    pub fn answer(&self, answer: &str) {
        if let Some(input) = &mut *self.stopper.input.borrow_mut() {
            let _ = writeln!(input, "{answer}");
        }
    }

    pub fn stopper(&self) -> Stopper {
        self.stopper.clone()
    }
}

impl Drop for Cast {
    fn drop(&mut self) {
        self.stopper.stop();
    }
}

impl Stopper {
    /// Closes the input of the cast, which then ends.
    pub fn stop(&self) {
        self.input.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_of_uxcast() {
        let event = |line| serde_json::from_str::<Event>(line).unwrap();
        assert_eq!(
            event(r#"{"event":"ask_trust","receiver":"TV","key":"0a:1b","known_as":null}"#),
            Event::AskTrust {
                key: "0a:1b".into(),
                known_as: None
            }
        );
        assert_eq!(
            event(r#"{"event":"ask_pin","receiver":"TV"}"#),
            Event::AskPin
        );
        assert_eq!(
            event(
                r#"{"event":"video","codec":"H.265","encoder":"vah265enc","encoder_label":"VA-API"}"#
            ),
            Event::Video {
                codec: "H.265".into(),
                encoder_label: "VA-API".into()
            }
        );
        let stopping = |reason| Event::Stopping { reason };
        assert_eq!(
            event(r#"{"event":"stopping","reason":"desktop"}"#),
            stopping(Reason::Desktop)
        );
        assert_eq!(
            event(r#"{"event":"stopping","reason":"user"}"#),
            stopping(Reason::Other)
        );
        assert_eq!(
            event(r#"{"event":"stopped","seconds":1.5,"video":null}"#),
            Event::Other
        );
        assert_eq!(
            event(r#"{"event":"from_a_newer_version","x":1}"#),
            Event::Other
        );
    }

    #[test]
    fn error_without_causes() {
        let output = "Error: no D-Bus\n\nCaused by:\n    access denied\n";
        assert_eq!(first_error(output), "no D-Bus");
        assert_eq!(first_error("no terminal"), "no terminal");
    }

    #[test]
    fn lists_of_uxcast() {
        let r: Vec<Receiver> =
            serde_json::from_str(r#"[{"name":"TV","open":true,"airplay_port":7000}]"#).unwrap();
        assert_eq!((r[0].name.as_str(), r[0].open), ("TV", true));
        let s: Sources = serde_json::from_str(
            r#"{"ask":false,"monitors":[{"name":"DP-1","x":0,"y":0,"width":1920,"height":1080,
            "primary":true}],"windows":[{"id":"0x1","title":"Film","program":"player"}]}"#,
        )
        .unwrap();
        assert_eq!(
            (s.monitors[0].width, s.windows[0].id.as_str()),
            (1920, "0x1")
        );
    }
}
