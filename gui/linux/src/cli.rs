//! The program `uxcast`, which does all the work: its lists and the events of
//! `uxcast cast --json` (see `src/status.rs` there).

use std::ffi::{OsStr, OsString};

use gtk::gio::{self, prelude::*};
use gtk::glib;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::i18n::{tr, tr_with};

/// Seconds to listen for receivers, each time.
const SCAN_SECONDS: &str = "3";

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Receiver {
    pub name: String,
    /// Whether it accepts UxCast.
    pub open: bool,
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
        encoder: String,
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
    std::env::current_exe()
        .ok()
        .map(|own| own.with_file_name("uxcast"))
        .filter(|p| p.is_file())
        .map_or("uxcast".into(), Into::into)
}

fn start(args: &[&str], flags: gio::SubprocessFlags) -> Result<gio::Subprocess, String> {
    let program = program();
    let mut all = vec![program.as_os_str()];
    all.extend(args.iter().map(OsStr::new));
    gio::Subprocess::newv(&all, flags)
        .map_err(|e| tr_with("Cannot start uxcast: {error}", &[("error", e.message())]))
}

/// Run `uxcast` to the end; returns what it prints.
pub async fn run(args: &[&str]) -> Result<String, String> {
    let pipes = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE;
    let process = start(args, pipes)?;
    let text = |t: Option<glib::GString>| t.map(String::from).unwrap_or_default();
    let (out, err) = process
        .communicate_utf8_future(None)
        .await
        .map_err(|e| e.message().to_string())?;
    if process.is_successful() {
        Ok(text(out))
    } else {
        Err(first_error(&text(err)))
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

/// The receivers that accept UxCast.
pub async fn receivers() -> Result<Vec<Receiver>, String> {
    let mut all: Vec<Receiver> = list(&["scan", "--json", "--timeout", SCAN_SECONDS]).await?;
    all.retain(|r| r.open);
    Ok(all)
}

pub async fn sources() -> Result<Sources, String> {
    list(&["sources", "--json"]).await
}

/// A running cast. It ends when this is dropped, or this program ends: that
/// closes its standard input.
pub struct Cast {
    process: gio::Subprocess,
    events: gio::DataInputStream,
}

impl Cast {
    pub fn start(receiver: &str, args: &[String]) -> Result<Self, String> {
        let mut all = vec!["cast", "--json"];
        all.extend(args.iter().map(String::as_str));
        all.extend(["--", receiver]);
        let pipes = gio::SubprocessFlags::STDIN_PIPE | gio::SubprocessFlags::STDOUT_PIPE;
        let process = start(&all, pipes)?;
        let out = process.stdout_pipe().ok_or("no output of uxcast")?;
        Ok(Self {
            events: gio::DataInputStream::new(&out),
            process,
        })
    }

    /// The next event; `None` when the cast has ended.
    pub async fn next(&self) -> Option<Event> {
        let line = self.events.read_line_utf8_future(glib::Priority::DEFAULT);
        let line = line.await.ok()??;
        // A line this version does not understand does no harm
        Some(serde_json::from_str(&line).unwrap_or(Event::Other))
    }

    /// Answer a question. If the cast has ended meanwhile, `next` tells.
    pub fn answer(&self, answer: &str) {
        if let Some(pipe) = self.process.stdin_pipe() {
            let line = format!("{answer}\n");
            let _ = pipe.write_all(line.as_bytes(), gio::Cancellable::NONE);
        }
    }

    /// For stopping it from elsewhere, at any time.
    pub fn stopper(&self) -> impl Fn() + 'static {
        const SIGTERM: i32 = 15;
        let process = self.process.clone();
        move || process.send_signal(SIGTERM)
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
