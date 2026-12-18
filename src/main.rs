//! uxcast - stream the Linux desktop to a UxPlay receiver.

mod capture;
mod cast;
mod clock;
mod connect;
mod discovery;
#[cfg(test)]
mod heap_count;
mod media;
mod proto;
mod tray;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};

use media::{AudioConfig, AudioSource, CodecChoice, Encoder, VideoConfig, VideoSource};

#[derive(Parser)]
#[command(version, about = "Stream the Linux desktop to a UxPlay receiver")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List receivers on the local network (mDNS)
    Scan {
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
        /// How long to listen, in seconds
        #[arg(short, long, default_value_t = 3.0)]
        timeout: f64,
    },
    /// Capture and encode without a receiver; print statistics
    Capture {
        /// Run time in seconds
        #[arg(short, long, default_value_t = 5.0)]
        time: f64,
        #[command(flatten)]
        media: MediaArgs,
        /// Also write the video to this file (raw H.264/H.265, e.g. for ffplay)
        #[arg(long, value_name = "FILE")]
        dump: Option<PathBuf>,
    },
    /// Connect to a receiver, set up streams and disconnect again (protocol test)
    Connect {
        /// Receiver name (as `scan` shows it) or HOST:PORT; default: the only usable receiver
        receiver: Option<String>,
        /// How long to keep the session, in seconds
        #[arg(long, default_value_t = 5.0)]
        hold: f64,
    },
    /// Stream screen and sound to a receiver until Ctrl+C
    Cast {
        /// Receiver name (as `scan` shows it) or HOST:PORT; default: the only usable receiver
        receiver: Option<String>,
        /// Stop after this many seconds
        #[arg(short, long)]
        time: Option<f64>,
        #[command(flatten)]
        media: MediaArgs,
        /// Also write the sent video to this file (raw H.264/H.265)
        #[arg(long, value_name = "FILE")]
        dump: Option<PathBuf>,
    },
}

#[derive(Args)]
struct MediaArgs {
    /// Video source
    #[arg(long, value_enum, default_value_t = VideoSource::Screen)]
    video: VideoSource,
    /// Audio source
    #[arg(long, value_enum, default_value_t = AudioSource::Monitor)]
    audio: AudioSource,
    /// No video
    #[arg(long, conflicts_with = "no_audio")]
    no_video: bool,
    /// No audio
    #[arg(long)]
    no_audio: bool,
    /// Video codec; auto: H.265 if the receiver accepts it and a hardware encoder works
    #[arg(long, value_enum, default_value_t = CodecChoice::Auto)]
    codec: CodecChoice,
    /// Video encoder
    #[arg(long, value_enum, default_value_t = Encoder::Auto)]
    encoder: Encoder,
    /// Video size (the screen is scaled to fit)
    #[arg(long, value_name = "WxH", default_value = "1920x1080", value_parser = parse_size)]
    size: (u32, u32),
    /// Frames per second
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=60))]
    fps: u32,
    /// Video bit rate in kbit/s
    #[arg(long, default_value_t = 6000, value_parser = clap::value_parser!(u32).range(100..=50000))]
    bitrate: u32,
}

impl MediaArgs {
    fn video(&self) -> Option<VideoConfig> {
        (!self.no_video).then(|| VideoConfig {
            source: self.video,
            codec: self.codec,
            encoder: self.encoder,
            width: self.size.0,
            height: self.size.1,
            fps: self.fps,
            bitrate_kbps: self.bitrate,
            keyframe_interval: self.fps * 2,
        })
    }

    fn audio(&self) -> Option<AudioConfig> {
        (!self.no_audio).then_some(AudioConfig { source: self.audio })
    }
}

fn parse_size(s: &str) -> Result<(u32, u32)> {
    let (w, h) = s.split_once('x').context("expected WIDTHxHEIGHT")?;
    let (w, h): (u32, u32) = (w.parse()?, h.parse()?);
    // even sizes for 4:2:0 chroma; limits of common H.264 decoders
    anyhow::ensure!(
        (160..=4096).contains(&w) && (120..=2304).contains(&h) && w % 2 == 0 && h % 2 == 0,
        "size must be even, 160x120 to 4096x2304"
    );
    Ok((w, h))
}

fn main() {
    let code = match run(Cli::parse()) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: {e:?}");
            1
        }
    };
    // Everything is torn down at this point. End without the C exit
    // handlers: after a stalled NVENC encoder, the NVIDIA driver's handler
    // blocks forever (seen with driver/GStreamer 1.24).
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    // SAFETY: no further code runs; output is flushed above
    unsafe { libc::_exit(code) }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Scan { json, timeout } => cmd_scan(json, timeout),
        Command::Capture { time, media, dump } => capture::run(
            time,
            media.video().as_ref(),
            media.audio().as_ref(),
            dump.as_deref(),
        ),
        Command::Connect { receiver, hold } => connect::run(receiver.as_deref(), hold),
        Command::Cast {
            receiver,
            time,
            media,
            dump,
        } => cast::run(&cast::Options {
            receiver: receiver.as_deref(),
            time,
            video: media.video().as_ref(),
            audio: media.audio().as_ref(),
            dump: dump.as_deref(),
        }),
    }
}

fn cmd_scan(json: bool, timeout: f64) -> Result<()> {
    let receivers = discovery::scan(Duration::from_secs_f64(timeout.max(0.0)))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&receivers)?);
        return Ok(());
    }
    if receivers.is_empty() {
        eprintln!("no receivers found");
        return Ok(());
    }
    for r in &receivers {
        let addr = r
            .addresses
            .first()
            .map(|a| a.to_string())
            .unwrap_or_default();
        let port = |p: Option<u16>| p.map_or("-".into(), |p| p.to_string());
        println!(
            "{}  {}  airplay:{} raop:{}  features:{}  {}{}{}",
            r.name,
            addr,
            port(r.airplay_port),
            port(r.raop_port),
            r.features.map_or("-".into(), |f| format!("{f:#x}")),
            r.model.as_deref().unwrap_or("-"),
            if r.password { "  (password)" } else { "" },
            if r.open {
                "  [usable]"
            } else {
                "  (no open mode: not usable)"
            },
        );
    }
    Ok(())
}
