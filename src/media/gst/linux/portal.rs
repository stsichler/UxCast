//! Screen capture on Wayland: the desktop's ScreenCast portal hands out a
//! PipeWire stream, which `pipewiresrc` reads.
//!
//! The portal asks the user what to share. For screens its restore token is kept
//! in `$XDG_STATE_HOME/uxcast/screencast-token`, so later runs need no dialog
//! (if the desktop supports that).

use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use zbus::blocking::connection::{Builder, Connection};
use zbus::blocking::proxy::{Proxy, SignalIterator};
use zbus::zvariant::{self, DynamicType, ObjectPath, OwnedValue, Structure, Value};

use super::outputs;
use super::window_crop::WINDOW as CROP;
use crate::media::gst::pace;
use crate::media::sources::{Choice, Part};

/// Screen-sized buffers to ask the compositor for. By default it allocates
/// 16 (over 400 MB on a high-resolution laptop screen).
const BUFFERS: u32 = 5;

/// Limit for answers that do not wait for the user. Long: the desktop may
/// have to start the portal first.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

const DESKTOP: &str = "org.freedesktop.portal.Desktop";
const DESKTOP_PATH: &str = "/org/freedesktop/portal/desktop";

/// Values of the ScreenCast interface.
const MONITOR: u32 = 1;
const WINDOW: u32 = 2;
const CURSOR_HIDDEN: u32 = 1;
const CURSOR_EMBEDDED: u32 = 2;
const UNTIL_REVOKED: u32 = 2;

type Options<'a> = HashMap<&'a str, Value<'a>>;
type Results = HashMap<String, OwnedValue>;

/// Set when the desktop has closed the session.
type Closed = (Mutex<bool>, Condvar);

/// A running screen cast; ends with the connection to the desktop.
pub struct ScreenCast {
    fd: OwnedFd,
    node: u32,
    window: bool,
    closed: Arc<Closed>,
    _connection: Connection,
}

impl ScreenCast {
    /// Ask the portal for a screen or window. Shows the desktop's selection
    /// dialog, except for [`Part::All`] if a stored token is still valid.
    pub fn open(part: &Part) -> Result<Self> {
        if let Part::Monitor(Choice::Named(_)) | Part::Window(Choice::Named(_)) = part {
            bail!(
                "on Wayland only the desktop can show what there is to choose from: use \
                 --monitor ask or --window ask"
            );
        }
        open(part).context("screen sharing via the desktop portal failed")
    }

    /// Whether the desktop has ended the cast, e.g. because the user stopped
    /// it in the panel; waits for that up to `wait`. Often no new frames
    /// arrive then, and no error either; or the stream fails just before.
    pub fn closed(&self, wait: Duration) -> bool {
        let (flag, changed) = &*self.closed;
        let flag = flag.lock().unwrap_or_else(PoisonError::into_inner);
        let (flag, _) = changed
            .wait_timeout_while(flag, wait, |closed| !*closed)
            .unwrap_or_else(PoisonError::into_inner);
        *flag
    }

    /// Pipeline source reading this cast at up to `fps` frames per second.
    /// The compositor sends frames only when the screen changes; the caller
    /// has to repeat the last one. (Not with `keepalive-time`: pipewiresrc
    /// 1.6 can then deadlock when two threads release buffers.) `uxcastpace`
    /// picks frames in step with the screen and sets their format: PipeWire
    /// reports a bogus pixel aspect ratio (1/2147483647), which would distort
    /// scaling, and a variable frame rate, which made encoders write odd
    /// timing (e.g. 240 fps) that UxPlay could not play.
    ///
    /// `gpu`: frames stay in graphics memory (DMA-BUF).
    pub fn source(&self, fps: u32, gpu: bool) -> String {
        // Which screen it is stays unknown, so all have to fit
        let rates = outputs::refresh_rates().unwrap_or_default();
        let limit = !rates.is_empty() && rates.iter().all(|&hz| pace::fits(hz, fps));
        let crop = if self.window {
            format!(" ! videocrop name={CROP}")
        } else {
            String::new()
        };
        let memory = if gpu { "(memory:DMABuf)" } else { "" };
        format!(
            // The compositor's time of each frame (do-timestamp=false), not
            // its arrival: frames that waited are stamped late otherwise
            "pipewiresrc fd={} path={} do-timestamp=false max-buffers={BUFFERS} \
             ! video/x-raw{memory} ! uxcastpace fps={fps} limit={limit}{crop}",
            self.fd.as_raw_fd(),
            self.node,
        )
    }
}

/// Set the returned flag when the desktop closes the session.
fn watch(mut signal: SignalIterator<'static>) -> Arc<Closed> {
    let closed = Arc::new(Closed::default());
    let flag = closed.clone();
    std::thread::spawn(move || {
        // `None`: the connection to the desktop is gone
        signal.next();
        *flag.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
        flag.1.notify_all();
    });
    closed
}

/// The ScreenCast portal.
struct Portal {
    connection: Connection,
    screencast: Proxy<'static>,
    /// Our name on the bus as part of object paths.
    sender: String,
}

impl Portal {
    fn connect() -> Result<Self> {
        let connection = Builder::session()
            .and_then(|b| b.method_timeout(ANSWER_TIMEOUT).build())
            .context("no D-Bus session bus")?;
        let name = connection.unique_name().context("no name on the bus")?;
        let sender = name.trim_start_matches(':').replace('.', "_");
        let screencast = proxy(&connection, DESKTOP_PATH.try_into()?, "ScreenCast")?;
        Ok(Self {
            connection,
            screencast,
            sender,
        })
    }

    /// Call a method that answers with a signal, maybe after a dialog.
    /// `token` names the request; `body` must have it as `handle_token`.
    fn request<B>(&self, method: &str, token: &str, body: &B) -> Result<Results>
    where
        B: serde::Serialize + DynamicType,
    {
        let path = format!("{DESKTOP_PATH}/request/{}/{token}", self.sender);
        // Listen first: the answer may come before the method returns
        let request = proxy(&self.connection, path.try_into()?, "Request")?;
        let mut responses = request.receive_signal("Response")?;
        self.screencast.call_method(method, body)?;
        let response = responses.next().context("no answer from the desktop")?;
        let (code, results): (u32, Results) = response.body().deserialize()?;
        match code {
            0 => Ok(results),
            1 => bail!("cancelled"),
            _ => bail!("refused by the desktop"),
        }
    }
}

/// Interface `org.freedesktop.portal.{interface}` of the desktop's object `path`.
fn proxy(
    connection: &Connection,
    path: ObjectPath<'static>,
    interface: &str,
) -> zbus::Result<Proxy<'static>> {
    let interface = format!("org.freedesktop.portal.{interface}");
    Proxy::new_owned(connection.clone(), DESKTOP, path, interface)
}

fn open(part: &Part) -> Result<ScreenCast> {
    let window = matches!(part, Part::Window(_));
    let portal = Portal::connect()?;
    let screencast = &portal.screencast;
    let cursors: u32 = screencast
        .get_property("AvailableCursorModes")
        .context("no ScreenCast portal (is xdg-desktop-portal running?)")?;

    if window {
        let types: u32 = screencast.get_property("AvailableSourceTypes")?;
        if types & WINDOW == 0 {
            bail!("this desktop cannot share single windows");
        }
    }
    let options = Options::from([
        ("handle_token", "uxcast_create".into()),
        ("session_handle_token", "uxcast".into()),
    ]);
    let created = portal.request("CreateSession", "uxcast_create", &(options,))?;
    let session = session_path(&created).context("no session from the desktop")?;
    let closed = proxy(&portal.connection, session.clone(), "Session")?;
    let closed = watch(closed.receive_signal("Closed")?);

    let cursor = if cursors & CURSOR_EMBEDDED != 0 {
        CURSOR_EMBEDDED
    } else {
        CURSOR_HIDDEN
    };
    let mut options = Options::from([
        ("handle_token", "uxcast_select".into()),
        ("types", if window { WINDOW } else { MONITOR }.into()),
        ("multiple", false.into()),
        ("cursor_mode", cursor.into()),
    ]);
    // A window is chosen anew each time; it may show something else by now
    if !window {
        options.insert("persist_mode", UNTIL_REVOKED.into());
    }
    let token = (*part == Part::All)
        .then(|| std::fs::read_to_string(token_path()).ok())
        .flatten();
    if let Some(token) = &token {
        options.insert("restore_token", token.trim().into());
    }
    portal
        .request("SelectSources", "uxcast_select", &(&session, options))
        .context("screen selection")?;

    let options = Options::from([("handle_token", "uxcast_start".into())]);
    let started = portal
        .request("Start", "uxcast_start", &(&session, "", options))
        .context("screen sharing was cancelled or refused")?;
    if let Some(Value::Str(token)) = started.get("restore_token").map(|t| &**t) {
        save_token(token);
    }
    let node = first_node(&started).context("nothing selected")?;
    let fd: zvariant::OwnedFd =
        screencast.call("OpenPipeWireRemote", &(&session, Options::new()))?;
    Ok(ScreenCast {
        fd: fd.into(),
        node,
        window,
        closed,
        _connection: portal.connection,
    })
}

/// The new session: a string, though the documentation promises a path.
fn session_path(created: &Results) -> Option<ObjectPath<'static>> {
    match &**created.get("session_handle")? {
        Value::Str(path) => ObjectPath::try_from(path.to_string()).ok(),
        Value::ObjectPath(path) => Some(path.to_owned()),
        _ => None,
    }
}

/// PipeWire node of the first stream; `streams` has the type `a(ua{sv})`.
fn first_node(started: &Results) -> Option<u32> {
    let Value::Array(streams) = &**started.get("streams")? else {
        return None;
    };
    let stream: &Structure = match streams.first()? {
        Value::Structure(stream) => stream,
        _ => return None,
    };
    match stream.fields().first()? {
        Value::U32(node) => Some(*node),
        _ => None,
    }
}

fn token_path() -> PathBuf {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("."));
    state.join("uxcast/screencast-token")
}

fn save_token(token: &str) {
    let path = token_path();
    let saved = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&path, token));
    if let Err(e) = saved {
        crate::status::warning!("cannot save {}: {e}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn results(key: &str, value: Value) -> Results {
        Results::from([(key.to_owned(), value.try_into().unwrap())])
    }

    #[test]
    fn session_as_string_or_path() {
        let path = ObjectPath::from_static_str_unchecked("/session/1_2/uxcast");
        let found = |v| session_path(&results("session_handle", v));
        assert_eq!(found(path.as_str().into()), Some(path.clone()));
        assert_eq!(found(path.clone().into()), Some(path.clone()));
        assert_eq!(found("no path".into()), None);
        assert_eq!(found(7u32.into()), None);
        assert_eq!(session_path(&Results::new()), None);
    }

    #[test]
    fn node_of_the_first_stream() {
        let stream = |node: u32| (node, Options::from([("size", (640, 480).into())]));
        let found = |v| first_node(&results("streams", v));
        assert_eq!(found(vec![stream(42), stream(43)].into()), Some(42));
        assert_eq!(found(Vec::<(u32, Options)>::new().into()), None);
        assert_eq!(found("none".into()), None);
        assert_eq!(first_node(&Results::new()), None);
    }
}
