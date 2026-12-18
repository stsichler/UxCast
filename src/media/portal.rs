//! Screen capture on Wayland: the desktop's ScreenCast portal hands out a
//! PipeWire stream, which `pipewiresrc` reads.
//!
//! The portal asks the user which screen to share. Its restore token is kept
//! in `$XDG_STATE_HOME/uxcast/screencast-token`, so later runs need no dialog
//! (if the desktop supports that).

use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};
use ashpd::zbus::block_on;
use futures_util::StreamExt;

/// Screen-sized buffers to ask the compositor for. By default it allocates
/// 16 (over 400 MB on a high-resolution laptop screen).
const BUFFERS: u32 = 4;

/// A running screen cast; ends when dropped.
pub struct ScreenCast {
    fd: OwnedFd,
    node: u32,
    closed: Arc<AtomicBool>,
    _session: Arc<Session<Screencast>>,
    _proxy: Screencast,
}

impl ScreenCast {
    /// Ask the portal for a screen (shows the desktop's selection dialog
    /// unless a stored token is still valid).
    pub fn open() -> Result<Self> {
        block_on(open()).context("screen sharing via the desktop portal failed")
    }

    /// Whether the desktop has ended the cast, e.g. because the user stopped
    /// it in the panel. No new frames arrive then, and no error either.
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Pipeline source reading this cast at up to `fps` frames per second.
    /// The compositor sends frames only when the screen changes; the caller
    /// has to repeat the last one. (Not with `keepalive-time`: pipewiresrc
    /// 1.6 can then deadlock when two threads release buffers.) `videorate`
    /// drops extra frames (without holding frames back, unlike its default
    /// mode). PipeWire reports a bogus pixel aspect ratio (1/2147483647),
    /// which would distort scaling, and a variable frame rate, which made
    /// encoders write odd timing (e.g. 240 fps) that UxPlay could not play.
    ///
    /// `gpu`: frames stay in graphics memory (DMA-BUF).
    pub fn source(&self, fps: u32, gpu: bool) -> String {
        let memory = if gpu { "(memory:DMABuf)" } else { "" };
        format!(
            "pipewiresrc fd={} path={} do-timestamp=true max-buffers={BUFFERS} \
             ! video/x-raw{memory} ! videorate drop-only=true max-rate={fps} \
             ! capssetter caps=video/x-raw,pixel-aspect-ratio=1/1,framerate={fps}/1",
            self.fd.as_raw_fd(),
            self.node,
        )
    }
}

/// Set the returned flag when the desktop closes the session.
fn watch(session: Arc<Session<Screencast>>) -> Arc<AtomicBool> {
    let closed = Arc::new(AtomicBool::new(false));
    let flag = closed.clone();
    std::thread::spawn(move || {
        let wait = async {
            let mut signal = std::pin::pin!(session.receive_closed().await?);
            // `None`: the connection to the desktop is gone
            signal.next().await;
            anyhow::Ok(())
        };
        match block_on(wait) {
            Ok(()) => flag.store(true, Ordering::Relaxed),
            Err(e) => eprintln!("warning: cannot notice the end of screen sharing: {e:#}"),
        }
    });
    closed
}

async fn open() -> Result<ScreenCast> {
    let proxy = Screencast::new()
        .await
        .context("no ScreenCast portal (is xdg-desktop-portal running?)")?;
    let session = Arc::new(proxy.create_session(Default::default()).await?);
    let closed = watch(session.clone());
    let cursor = if proxy
        .available_cursor_modes()
        .await?
        .contains(CursorMode::EMBEDDED)
    {
        CursorMode::EMBEDDED
    } else {
        CursorMode::HIDDEN
    };
    let token = std::fs::read_to_string(token_path()).ok();
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_cursor_mode(cursor)
                .set_sources(SourceType::MONITOR)
                .set_multiple(false)
                .set_restore_token(token.as_deref().map(str::trim))
                .set_persist_mode(PersistMode::ExplicitlyRevoked),
        )
        .await?
        .response()
        .context("screen selection")?;
    let streams = proxy
        .start(&session, None, Default::default())
        .await?
        .response()
        .context("screen sharing was cancelled or refused")?;
    if let Some(t) = streams.restore_token() {
        save_token(t);
    }
    let stream = streams.streams().first().context("no screen selected")?;
    let node = stream.pipe_wire_node_id();
    let fd = proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await?;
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

/// Whether this is a Wayland session (X11 capture would only see XWayland).
pub fn is_wayland_session() -> bool {
    match std::env::var("XDG_SESSION_TYPE") {
        Ok(t) => t == "wayland",
        Err(_) => std::env::var_os("WAYLAND_DISPLAY").is_some(),
    }
}
