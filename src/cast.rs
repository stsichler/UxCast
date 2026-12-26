//! `uxcast cast`: stream to a receiver until stopped (Ctrl+C) or the time is up.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::net::{SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::connect;
use crate::media::alac::{FRAME_SAMPLES, SAMPLE_RATE};
use crate::media::{self, AudioConfig, AudioStream, CodecChoice, VideoConfig, VideoStream};
use crate::proto::{AudioSender, MirrorSender, Session, Target};
use crate::status::{self, AudioStats, Event, Reason, VideoStats};
use crate::{os, tray};

const FEEDBACK_INTERVAL: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(100);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

static STOP: AtomicBool = AtomicBool::new(false);
/// Held while `STOP` changes, so that [`stopped_within`] does not miss it.
static STOP_LOCK: Mutex<()> = Mutex::new(());
static STOPPED: Condvar = Condvar::new();

fn stop() {
    let _lock = STOP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    STOP.store(true, Ordering::Relaxed);
    STOPPED.notify_all();
}

/// Like [`stop`], and tell why; only the first reason counts.
fn stop_because(reason: Reason) {
    static TOLD: AtomicBool = AtomicBool::new(false);
    if !STOP.load(Ordering::Relaxed) && !TOLD.swap(true, Ordering::Relaxed) {
        status::report(&Event::Stopping { reason });
    }
    stop();
}

/// Stop when standard input says so or is closed (see [`status`]).
fn listen() {
    std::thread::spawn(|| {
        for line in std::io::stdin().lines() {
            match line {
                Ok(line) if line.trim() != "stop" => {}
                _ => break,
            }
        }
        stop_because(Reason::User);
    });
}

/// Wait for [`stop`], at most for `time`. Returns whether it was called.
fn stopped_within(time: Duration) -> bool {
    let lock = STOP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let running = |_: &mut ()| !STOP.load(Ordering::Relaxed);
    let _lock = STOPPED.wait_timeout_while(lock, time, running);
    STOP.load(Ordering::Relaxed)
}

/// Stops everything when a thread ends, even if it panics.
struct StopAtEnd;

impl Drop for StopAtEnd {
    fn drop(&mut self) {
        stop();
    }
}

/// End the process if stopping takes longer than [`STOP_TIMEOUT`], e.g.
/// because a GStreamer element hangs. The receiver notices the closed
/// connections.
fn exit_if_stuck() {
    std::thread::spawn(|| {
        std::thread::sleep(STOP_TIMEOUT);
        let message = "stopping takes too long (capture or encoder hangs), giving up";
        status::report(&Event::Error {
            message: message.into(),
        });
        os::exit_now(1)
    });
}

pub struct Options<'a> {
    pub receiver: Option<&'a str>,
    /// Trust an unknown receiver without asking.
    pub accept_new: bool,
    pub time: Option<f64>,
    pub video: Option<&'a VideoConfig>,
    pub audio: Option<&'a AudioConfig>,
    /// How long after the capture the receiver plays.
    pub latency: Duration,
    /// Also write the sent video to this file (Annex B).
    pub dump: Option<&'a Path>,
}

#[derive(Default)]
struct Stats {
    /// Names of codec and encoder.
    encoder: (&'static str, &'static str),
    video_frames: u64,
    video_bytes: u64,
    audio_frames: u64,
    audio_bytes: u64,
    resent: u64,
    seconds: f64,
}

pub fn run(opts: &Options) -> Result<()> {
    if opts.video.is_none() && opts.audio.is_none() {
        bail!("nothing to stream");
    }
    opts.video.map(VideoConfig::check).transpose()?;
    let target = connect::resolve(opts.receiver)?;
    status::report(&Event::Connecting {
        receiver: &target.name,
        address: target.addr.to_string(),
    });
    let video = opts.video.map(|v| video_config(v, &target)).transpose()?;
    let mut session = connect::open(&target, opts.accept_new)?;
    if status::is_json() {
        listen();
    }
    os::on_stop_request(|| stop_because(Reason::User)); // not earlier: Ctrl+C ends questions to the user
    let s = match stream(&mut session, &target.name, opts, video.as_ref()) {
        Ok(s) => s,
        Err(e) => {
            session.abort();
            return Err(e);
        }
    };
    let timing = session.timing_requests();
    session.teardown()?;
    let kbps = |bytes: u64| {
        if s.seconds > 0.0 {
            (bytes as f64 * 8.0 / s.seconds / 1000.0).round() as u64
        } else {
            0
        }
    };
    status::report(&Event::Stopped {
        seconds: s.seconds,
        video: video.is_some().then(|| VideoStats {
            codec: s.encoder.0,
            encoder: s.encoder.1,
            frames: s.video_frames,
            kbps: kbps(s.video_bytes),
        }),
        audio: opts.audio.is_some().then(|| AudioStats {
            frames: s.audio_frames,
            seconds: s.audio_frames as f64 * FRAME_SAMPLES as f64 / f64::from(SAMPLE_RATE),
            kbps: kbps(s.audio_bytes),
            resent: s.resent,
        }),
        time_requests: timing,
    });
    Ok(())
}

/// Video settings for this receiver: H.265 only if it announces support.
fn video_config(cfg: &VideoConfig, target: &Target) -> Result<VideoConfig> {
    let mut cfg = cfg.clone();
    match (cfg.codec, target.supports_h265()) {
        (CodecChoice::Auto, Some(true)) => {}
        (CodecChoice::Auto, _) => cfg.codec = CodecChoice::H264,
        (CodecChoice::H265, Some(false)) => {
            bail!(
                "{} does not accept H.265 (UxPlay: start it with -h265)",
                target.name
            )
        }
        _ => {}
    }
    Ok(cfg)
}

/// Start capturing the screen, and connect to the receiver's port for it.
fn start_video(
    cfg: &VideoConfig,
    addr: SocketAddr,
    key: &[u8; 16],
    connection: u64,
) -> Result<(VideoStream, MirrorSender)> {
    let sender = MirrorSender::connect(addr, key, connection, cfg.width, cfg.height)?;
    let stream = VideoStream::start(cfg)?;
    status::report(&Event::Video {
        codec: stream.codec().name(),
        encoder: stream.encoder_name(),
        encoder_label: stream.encoder_label(),
    });
    Ok((stream, sender))
}

fn stream(
    session: &mut Session,
    receiver: &str,
    opts: &Options,
    video: Option<&VideoConfig>,
) -> Result<Stats> {
    let peer = session.peer_addr()?.ip();
    let mirror_ports = video.map(|_| session.setup_mirror()).transpose()?;
    let audio_ports = match opts.audio {
        Some(_) => {
            let control = UdpSocket::bind(if peer.is_ipv4() {
                "0.0.0.0:0"
            } else {
                "[::]:0"
            })?;
            let ports = session.setup_audio(control.local_addr()?.port(), video.is_some())?;
            Some((control, ports))
        }
        None => None,
    };
    session.record()?;

    // UxPlay delays everything by the age of the first frame it gets. So sound,
    // which can take a second to open, comes first, and then runs unheard until
    // the video has started.
    let audio = match (opts.audio, audio_ports) {
        (Some(cfg), Some((control, p))) => {
            let mut sender = AudioSender::new(
                control,
                SocketAddr::new(peer, p.data_port),
                SocketAddr::new(peer, p.control_port),
                &session.aes_key,
                &session.aes_iv,
            )?;
            sender.latency = opts.latency;
            Some((AudioStream::start(cfg)?, sender))
        }
        _ => None,
    };
    let mut file = match opts.dump {
        Some(p) => Some(BufWriter::new(
            File::create(p).with_context(|| format!("cannot create {}", p.display()))?,
        )),
        None => None,
    };
    let live = AtomicBool::new(false);

    std::thread::scope(|s| {
        let audio_thread = audio.map(|(mut stream, mut sender)| {
            let live = &live;
            s.spawn(move || -> Result<(u64, u64, u64)> {
                let _stop = StopAtEnd;
                let mut frames = 0;
                while !STOP.load(Ordering::Relaxed) {
                    let frame = stream.next(POLL)?;
                    if let Some(f) = frame.filter(|_| live.load(Ordering::Relaxed)) {
                        sender.send(&f)?;
                        frames += 1;
                    }
                }
                Ok((frames, sender.bytes(), sender.resent()))
            })
        });
        let video = match (video, mirror_ports) {
            (Some(cfg), Some(m)) => {
                let addr = SocketAddr::new(peer, m.data_port);
                // ends the sound if this fails
                let started = start_video(cfg, addr, &session.aes_key, m.stream_connection_id);
                Some(started.inspect_err(|_| stop())?)
            }
            _ => None,
        };
        live.store(true, Ordering::Relaxed);
        status::report(&Event::Streaming);
        tray::show(receiver, || stop_because(Reason::Panel));
        let start = Instant::now();
        let end = opts
            .time
            .map(|t| start + Duration::from_secs_f64(t.max(0.0)));
        let video_thread = video.map(|(mut stream, mut sender)| {
            sender.latency = opts.latency;
            s.spawn(
                move || -> Result<((&'static str, &'static str), u64, u64)> {
                    let _stop = StopAtEnd;
                    let (mut frames, mut codec_data) = (0, Vec::new());
                    while !STOP.load(Ordering::Relaxed) {
                        if stream.closed(Duration::ZERO) {
                            stop_because(Reason::Desktop);
                            break;
                        }
                        let Some(f) = stream.next(POLL)? else {
                            continue;
                        };
                        if let Some(cd) = &f.codec_data {
                            codec_data.clone_from(cd);
                        }
                        if sender.send(f)? {
                            frames += 1;
                            if let Some(w) = &mut file {
                                media::write_annex_b(w, &codec_data, f)?;
                            }
                        }
                    }
                    if let Some(w) = &mut file {
                        w.flush()?;
                    }
                    let encoder = (stream.codec().name(), stream.encoder_name());
                    Ok((encoder, frames, sender.bytes()))
                },
            )
        });

        let mut error = None;
        // The first one at once: the start may have taken long
        let mut next_feedback = Instant::now();
        loop {
            let until = end.map_or(next_feedback, |e| e.min(next_feedback));
            if stopped_within(until.saturating_duration_since(Instant::now())) {
                break;
            }
            if end.is_some_and(|e| Instant::now() >= e) {
                stop_because(Reason::Time);
                break;
            }
            if Instant::now() >= next_feedback {
                if let Err(e) = session.feedback() {
                    error = Some(e.context("receiver does not answer"));
                    break;
                }
                next_feedback += FEEDBACK_INTERVAL;
            }
        }
        stop();
        tray::hide();
        exit_if_stuck();
        let mut stats = Stats {
            seconds: start.elapsed().as_secs_f64(),
            ..Default::default()
        };
        if let Some(t) = video_thread {
            match t.join().expect("video thread panicked") {
                Ok((enc, frames, bytes)) => {
                    (stats.encoder, stats.video_frames, stats.video_bytes) = (enc, frames, bytes)
                }
                Err(e) => error = error.or(Some(e.context("video"))),
            }
        }
        if let Some(t) = audio_thread {
            match t.join().expect("audio thread panicked") {
                Ok((frames, bytes, resent)) => {
                    (stats.audio_frames, stats.audio_bytes, stats.resent) = (frames, bytes, resent)
                }
                Err(e) => error = error.or(Some(e.context("audio"))),
            }
        }
        match error {
            Some(e) => Err(e),
            None => Ok(stats),
        }
    })
}
