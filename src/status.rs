//! What `uxcast cast` tells: as text for people or, with `--json`, one JSON
//! object per line for programs, e.g. a graphical interface.
//!
//! With `--json` everything is on standard output, and standard input takes
//! one line each: the answers to `ask_trust` (`yes` or `no`) and `ask_pin`,
//! and `stop` at any time. If it is closed, the cast ends: nobody
//! should share the screen unnoticed because the other program has crashed.
//! `stopped` only follows if the cast was streaming.

use std::fmt;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};

use serde::Serialize;

use crate::sync::lock;

static JSON: AtomicBool = AtomicBool::new(false);

/// Report as JSON from now on.
pub fn use_json() {
    JSON.store(true, Ordering::Relaxed);
}

pub fn is_json() -> bool {
    JSON.load(Ordering::Relaxed)
}

/// Lines from standard input that wait for a question.
static ANSWERS: Mutex<Option<Receiver<String>>> = Mutex::new(None);
/// More of them are ignored: nobody asked.
const MAX_ANSWERS: usize = 16;

/// Read standard input from now on, for [`answer`]. Calls `stop` when it says so
/// or is closed.
pub fn listen(stop: fn()) {
    let (sender, answers) = sync_channel(MAX_ANSWERS);
    *lock(&ANSWERS) = Some(answers);
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            match line {
                Ok(line) if line.trim() != "stop" => {
                    let _ = sender.try_send(line);
                }
                _ => break,
            }
        }
        stop();
    });
}

/// Wait for the answer to a question; `None` if there will be none.
pub fn answer() -> Option<String> {
    lock(&ANSWERS).as_ref()?.recv().ok()
}

/// Why a cast ends without an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// Ctrl+C or `stop`.
    User,
    /// In the menu of the icon.
    Panel,
    /// The desktop ended the screen sharing, or the window was closed.
    Desktop,
    /// The time given is up.
    Time,
}

#[derive(Debug, Serialize)]
pub struct VideoStats {
    pub codec: &'static str,
    pub encoder: &'static str,
    pub frames: u64,
    pub kbps: u64,
}

#[derive(Debug, Serialize)]
pub struct AudioStats {
    pub frames: u64,
    pub seconds: f64,
    pub kbps: u64,
    pub resent: u64,
}

/// Names and fields are an interface for other programs: only add to them.
#[derive(Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event<'a> {
    Connecting {
        receiver: &'a str,
        address: String,
    },
    /// The receiver at this address has this name.
    KnownAs {
        receiver: &'a str,
        known_as: &'a str,
    },
    /// Question: is this the receiver's key?
    AskTrust {
        receiver: &'a str,
        #[serde(serialize_with = "in_one_line")]
        key: &'a str,
        /// Other name under which the key is known.
        known_as: Option<&'a str>,
    },
    /// Question: which PIN does the receiver show?
    AskPin {
        receiver: &'a str,
    },
    WrongPin,
    Trusted {
        receiver: &'a str,
    },
    /// The receiver has another key than before; an error follows.
    KeyChanged {
        receiver: &'a str,
        #[serde(serialize_with = "in_one_line")]
        key: &'a str,
    },
    Video {
        codec: &'a str,
        /// Technical name, e.g. the element of GStreamer.
        encoder: &'a str,
        /// Name for users, as `uxcast encoders` shows it.
        encoder_label: &'a str,
    },
    Streaming,
    Stopping {
        reason: Reason,
    },
    Stopped {
        seconds: f64,
        video: Option<VideoStats>,
        audio: Option<AudioStats>,
        time_requests: u64,
    },
    Warning {
        message: String,
    },
    Error {
        message: String,
    },
}

/// The key without the line breaks for people.
fn in_one_line<S: serde::Serializer>(key: &str, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(&key.split_whitespace().collect::<String>())
}

impl fmt::Display for Event<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Connecting { receiver, address } => {
                write!(f, "connecting to {receiver} ({address})")
            }
            Self::KnownAs { receiver, known_as } => {
                write!(f, "{receiver} is known as {known_as:?}")
            }
            Self::AskTrust {
                receiver,
                key,
                known_as,
            } => {
                write!(f, "{receiver:?} is not a known receiver. Its key:\n{key}")?;
                if let Some(other) = known_as {
                    write!(f, "\nThis key is already known as {other:?}.")?;
                }
                write!(f, "\nTrust it from now on (yes/no)? ")
            }
            Self::AskPin { receiver } => write!(f, "PIN shown by {receiver:?}: "),
            Self::WrongPin => write!(f, "wrong PIN"),
            Self::Trusted { receiver } => write!(f, "{receiver:?} is now a known receiver"),
            // The error says it all
            Self::KeyChanged { .. } => Ok(()),
            Self::Video { codec, encoder, .. } => write!(f, "video: {codec} ({encoder})"),
            Self::Streaming => write!(f, "streaming (Ctrl+C to stop)"),
            Self::Stopping { reason } => match reason {
                Reason::User | Reason::Time => Ok(()),
                Reason::Panel => write!(f, "stopped in the panel"),
                Reason::Desktop => write!(
                    f,
                    "screen sharing was stopped on the desktop, or the window closed"
                ),
            },
            Self::Stopped {
                seconds,
                video,
                audio,
                time_requests,
            } => {
                write!(f, "stopped after {seconds:.1} s: ")?;
                if let Some(v) = video {
                    let VideoStats {
                        codec,
                        encoder,
                        frames,
                        kbps,
                    } = v;
                    write!(
                        f,
                        "video {frames} frames ({codec} {encoder}, {kbps} kbit/s)"
                    )?;
                }
                if video.is_some() && audio.is_some() {
                    write!(f, ", ")?;
                }
                if let Some(a) = audio {
                    let AudioStats {
                        frames,
                        seconds,
                        kbps,
                        resent,
                    } = a;
                    write!(
                        f,
                        "audio {frames} frames ({seconds:.1} s, {kbps} kbit/s, {resent} resent)"
                    )?;
                }
                write!(f, "; {time_requests} time requests")
            }
            Self::Warning { message } => write!(f, "warning: {message}"),
            Self::Error { message } => write!(f, "Error: {message}"),
        }
    }
}

/// Tell the user or the program that started this one. Does not fail if nobody
/// listens any more.
pub fn report(event: &Event) {
    let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
    if is_json() {
        if let Ok(line) = serde_json::to_string(event) {
            let _ = writeln!(out, "{line}").and_then(|()| out.flush());
        }
        return;
    }
    let text = event.to_string();
    let _ = match event {
        _ if text.is_empty() => Ok(()),
        // The answer follows on the same line
        Event::AskTrust { .. } | Event::AskPin { .. } => write!(err, "{text}"),
        Event::WrongPin | Event::Warning { .. } | Event::Error { .. } => writeln!(err, "{text}"),
        _ => writeln!(out, "{text}"),
    };
}

/// Report a warning; arguments as for `format!`.
macro_rules! warning {
    ($($arg:tt)*) => {
        $crate::status::report(&$crate::status::Event::Warning {
            message: format!($($arg)*),
        })
    };
}
pub(crate) use warning;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_as_json_and_text() {
        let json = |e: &Event| serde_json::to_string(e).unwrap();
        let ask = Event::AskTrust {
            receiver: "TV",
            key: "    0a:\n    1b",
            known_as: None,
        };
        assert_eq!(
            json(&ask),
            r#"{"event":"ask_trust","receiver":"TV","key":"0a:1b","known_as":null}"#
        );
        assert!(ask.to_string().ends_with("(yes/no)? "));
        assert_eq!(json(&Event::Streaming), r#"{"event":"streaming"}"#);
        let stopping = Event::Stopping {
            reason: Reason::Desktop,
        };
        assert_eq!(
            json(&stopping),
            r#"{"event":"stopping","reason":"desktop"}"#
        );
        let stopped = Event::Stopped {
            seconds: 2.0,
            video: Some(VideoStats {
                codec: "H.264",
                encoder: "x264enc",
                frames: 60,
                kbps: 6000,
            }),
            audio: None,
            time_requests: 3,
        };
        assert_eq!(
            stopped.to_string(),
            "stopped after 2.0 s: video 60 frames (H.264 x264enc, 6000 kbit/s); 3 time requests"
        );
    }
}
