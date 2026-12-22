//! Screen capture on Wayland: the desktop's ScreenCast portal hands out a
//! PipeWire stream, which `pipewiresrc` reads.
//!
//! The portal asks the user which screen to share. Its restore token is kept
//! in `$XDG_STATE_HOME/uxcast/screencast-token`, so later runs need no dialog
//! (if the desktop supports that).

use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
use ashpd::desktop::{PersistMode, Session};
use ashpd::zbus::block_on;
use futures_util::StreamExt;

use super::outputs;
use crate::media::gst::pace;

/// Screen-sized buffers to ask the compositor for. By default it allocates
/// 16 (over 400 MB on a high-resolution laptop screen).
const BUFFERS: u32 = 5;

type CastSession = Session<'static, Screencast<'static>>;

/// Set when the desktop has closed the session.
type Closed = (Mutex<bool>, Condvar);

/// A running screen cast; ends when dropped.
pub struct ScreenCast {
    fd: OwnedFd,
    node: u32,
    closed: Arc<Closed>,
    _session: Arc<CastSession>,
    _proxy: Screencast<'static>,
}

impl ScreenCast {
    /// Ask the portal for a screen (shows the desktop's selection dialog
    /// unless a stored token is still valid).
    pub fn open() -> Result<Self> {
        block_on(open()).context("screen sharing via the desktop portal failed")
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
        let memory = if gpu { "(memory:DMABuf)" } else { "" };
        format!(
            // The compositor's time of each frame (do-timestamp=false), not
            // its arrival: frames that waited are stamped late otherwise
            "pipewiresrc fd={} path={} do-timestamp=false max-buffers={BUFFERS} \
             ! video/x-raw{memory} ! uxcastpace fps={fps} limit={limit}",
            self.fd.as_raw_fd(),
            self.node,
        )
    }
}

/// Set the returned flag when the desktop closes the session.
fn watch(session: Arc<CastSession>) -> Arc<Closed> {
    let closed = Arc::new(Closed::default());
    let flag = closed.clone();
    std::thread::spawn(move || {
        let wait = async {
            let mut signal = std::pin::pin!(session.receive_closed().await?);
            // `None`: the connection to the desktop is gone
            signal.next().await;
            anyhow::Ok(())
        };
        match block_on(wait) {
            Ok(()) => {
                *flag.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
                flag.1.notify_all();
            }
            Err(e) => eprintln!("warning: cannot notice the end of screen sharing: {e:#}"),
        }
    });
    closed
}

async fn open() -> Result<ScreenCast> {
    let proxy = Screencast::new()
        .await
        .context("no ScreenCast portal (is xdg-desktop-portal running?)")?;
    let session = Arc::new(proxy.create_session().await?);
    let closed = watch(session.clone());
    let cursor = if proxy
        .available_cursor_modes()
        .await?
        .contains(CursorMode::Embedded)
    {
        CursorMode::Embedded
    } else {
        CursorMode::Hidden
    };
    let token = std::fs::read_to_string(token_path()).ok();
    proxy
        .select_sources(
            &session,
            cursor,
            SourceType::Monitor.into(),
            false,
            token.as_deref().map(str::trim),
            PersistMode::ExplicitlyRevoked,
        )
        .await?
        .response()
        .context("screen selection")?;
    let streams = proxy
        .start(&session, None)
        .await?
        .response()
        .context("screen sharing was cancelled or refused")?;
    if let Some(t) = streams.restore_token() {
        save_token(t);
    }
    let stream = streams.streams().first().context("no screen selected")?;
    let node = stream.pipe_wire_node_id();
    let fd = proxy.open_pipe_wire_remote(&session).await?;
    Ok(ScreenCast {
        fd,
        node,
        closed,
        _session: session,
        _proxy: proxy,
    })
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
        eprintln!("warning: cannot save {}: {e}", path.display());
    }
}
