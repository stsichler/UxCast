//! `uxcast cast`: stream to a receiver until stopped (Ctrl+C) or the time is up.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::connect;
use crate::media::alac::{FRAME_SAMPLES, SAMPLE_RATE};
use crate::media::{AudioConfig, AudioStream, CodecChoice, Dump, VideoConfig, VideoStream};
use crate::proto::{AudioSender, MirrorSender, Session, Target, udp_socket};
use crate::status::{self, AudioStats, Event, Reason, VideoStats};
use crate::sync::lock;
use crate::{os, tray};

const POLL: Duration = Duration::from_millis(100);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long capture and encoder may take to start after being asked to stop.
const START_TIMEOUT: Duration = Duration::from_secs(1);

static STOP: AtomicBool = AtomicBool::new(false);
/// Held while `STOP` changes, so that [`stopped_within`] does not miss it.
static STOP_LOCK: Mutex<()> = Mutex::new(());
static STOPPED: Condvar = Condvar::new();

/// The receiver has accepted the session.
static CONNECTED: AtomicBool = AtomicBool::new(false);
/// Everything has started; from now on somebody looks at `STOP`.
static STREAMING: AtomicBool = AtomicBool::new(false);

fn stop() {
    let _lock = lock(&STOP_LOCK);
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

/// Stop for the program that started this one, whatever happens right now:
/// connecting, a question to the user or the choice of a window can take long.
/// Then the process ends, and the receiver notices the closed connections.
fn stop_for_program() {
    stop_because(Reason::User);
    if CONNECTED.load(Ordering::Relaxed) {
        std::thread::sleep(START_TIMEOUT);
    }
    // The Android app ends its process itself, once it has told its window
    if !STREAMING.load(Ordering::Relaxed) && cfg!(not(target_os = "android")) {
        os::exit_now(0);
    }
}

/// Wait for [`stop`], at most for `time`. Returns whether it was called.
fn stopped_within(time: Duration) -> bool {
    let running = |_: &mut ()| !STOP.load(Ordering::Relaxed);
    let _lock = STOPPED.wait_timeout_while(lock(&STOP_LOCK), time, running);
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
struct SentVideo {
    codec: &'static str,
    encoder: &'static str,
    frames: u64,
    bytes: u64,
}

#[derive(Default)]
struct SentAudio {
    frames: u64,
    bytes: u64,
    resent: u64,
}

#[derive(Default)]
struct Stats {
    video: SentVideo,
    audio: SentAudio,
    seconds: f64,
}

pub fn run(opts: &Options) -> Result<()> {
    if opts.video.is_none() && opts.audio.is_none() {
        bail!("nothing to stream");
    }
    if status::is_json() {
        status::listen(stop_for_program);
    }
    opts.video.map(VideoConfig::check).transpose()?;
    let target = connect::resolve(opts.receiver)?;
    status::report(&Event::Connecting {
        receiver: &target.name,
        address: target.addr.to_string(),
    });
    let video = opts.video.map(|v| video_config(v, &target)).transpose()?;
    let mut session = connect::open(&target, opts.accept_new)?;
    CONNECTED.store(true, Ordering::Relaxed);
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
            codec: s.video.codec,
            encoder: s.video.encoder,
            frames: s.video.frames,
            kbps: kbps(s.video.bytes),
        }),
        audio: opts.audio.is_some().then(|| AudioStats {
            frames: s.audio.frames,
            seconds: s.audio.frames as f64 * FRAME_SAMPLES as f64 / f64::from(SAMPLE_RATE),
            kbps: kbps(s.audio.bytes),
            resent: s.audio.resent,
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

/// Send video until stopped.
fn send_video(
    mut stream: VideoStream,
    mut sender: MirrorSender,
    mut dump: Dump,
) -> Result<SentVideo> {
    let _stop = StopAtEnd;
    let mut frames = 0;
    while !STOP.load(Ordering::Relaxed) {
        if stream.closed(Duration::ZERO) {
            stop_because(Reason::Desktop);
            break;
        }
        let Some(frame) = stream.next(POLL)? else {
            continue;
        };
        let sent = sender.send(frame)?;
        frames += u64::from(sent);
        dump.frame(frame, sent)?;
    }
    dump.finish()?;
    Ok(SentVideo {
        codec: stream.codec().name(),
        encoder: stream.encoder_name(),
        frames,
        bytes: sender.bytes(),
    })
}

/// Send sound until stopped, but none before `live` is set.
fn send_audio(
    mut stream: AudioStream,
    mut sender: AudioSender,
    live: &AtomicBool,
) -> Result<SentAudio> {
    let _stop = StopAtEnd;
    let mut frames = 0;
    while !STOP.load(Ordering::Relaxed) {
        let frame = stream.next(POLL)?;
        if let Some(f) = frame.filter(|_| live.load(Ordering::Relaxed)) {
            sender.send(&f)?;
            frames += 1;
        }
    }
    Ok(SentAudio {
        frames,
        bytes: sender.bytes(),
        resent: sender.resent(),
    })
}

/// Keep the session alive until stopped or until `end`.
fn keep_alive(session: &mut Session, end: Option<Instant>) -> Result<()> {
    // The first one at once: the start may have taken long
    let mut next_feedback = Instant::now();
    loop {
        let until = end.map_or(next_feedback, |e| e.min(next_feedback));
        if stopped_within(until.saturating_duration_since(Instant::now())) {
            return Ok(());
        }
        if end.is_some_and(|e| Instant::now() >= e) {
            stop_because(Reason::Time);
            return Ok(());
        }
        if Instant::now() >= next_feedback {
            session
                .feedback()
                .map_err(|e| e.context("receiver does not answer"))?;
            next_feedback += Session::FEEDBACK_INTERVAL;
        }
    }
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
            let control = udp_socket(peer)?;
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
    let dump = Dump::create(opts.dump)?;
    let live = AtomicBool::new(false);

    std::thread::scope(|s| {
        let live = &live;
        let audio_thread =
            audio.map(|(stream, sender)| s.spawn(move || send_audio(stream, sender, live)));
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
        STREAMING.store(true, Ordering::Relaxed);
        status::report(&Event::Streaming);
        tray::show(receiver, || stop_because(Reason::Panel));
        let start = Instant::now();
        let end = opts
            .time
            .map(|t| start + Duration::from_secs_f64(t.max(0.0)));
        let video_thread = video.map(|(stream, mut sender)| {
            sender.latency = opts.latency;
            s.spawn(move || send_video(stream, sender, dump))
        });

        let kept = keep_alive(session, end);
        stop();
        tray::hide();
        exit_if_stuck();
        let seconds = start.elapsed().as_secs_f64();
        let video = video_thread.map(|t| t.join().expect("video thread panicked"));
        let audio = audio_thread.map(|t| t.join().expect("audio thread panicked"));
        // The first error counts
        kept?;
        Ok(Stats {
            video: video
                .transpose()
                .map_err(|e| e.context("video"))?
                .unwrap_or_default(),
            audio: audio
                .transpose()
                .map_err(|e| e.context("audio"))?
                .unwrap_or_default(),
            seconds,
        })
    })
}
