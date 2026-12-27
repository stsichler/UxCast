//! uxcast - stream the Linux or Windows desktop, or the screen of an Android
//! device, to a UxPlay receiver.

// The app does not use everything (see `app.rs`), nor has it `main`
#![cfg_attr(target_os = "android", allow(dead_code))]

#[cfg(target_os = "android")]
mod app;
mod capture;
mod cast;
mod clock;
mod connect;
mod discovery;
#[cfg(test)]
mod heap_count;
mod hex;
mod media;
mod os;
mod proto;
mod status;
mod sync;
#[cfg_attr(target_os = "android", path = "tray/android.rs")]
mod tray;
mod trust;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

use media::sources::Part;
use media::{AudioConfig, AudioSource, CodecChoice, Encoder, VideoConfig, VideoSource, Zoom};

#[derive(Parser)]
#[command(version, about)]
#[command(help_template = "{about}\n\n{usage-heading} {usage}{after-help}\n\nOptions:\n{options}")]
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
        /// How long to listen
        #[arg(short, long, value_name = "SECONDS", default_value_t = 3.0)]
        timeout: f64,
    },
    /// Stream screen and sound to a receiver until Ctrl+C
    Cast {
        /// Receiver name (as `scan` shows it) or HOST:PORT; default: the only usable receiver
        receiver: Option<String>,
        /// Trust an unknown receiver without asking
        #[arg(long)]
        accept_new: bool,
        /// For programs: report as JSON lines, take answers and `stop` from standard input
        #[arg(long)]
        json: bool,
        /// Stop after this time
        #[arg(short, long, value_name = "SECONDS")]
        time: Option<f64>,
        /// Play this much later; evens out a slow network
        #[arg(long, value_name = "MS", default_value_t = 100, value_parser = clap::value_parser!(u64).range(..=1000))]
        latency: u64,
        #[command(flatten)]
        media: MediaArgs,
        /// Also write the sent video to this file (raw H.264/H.265)
        #[arg(long, value_name = "FILE")]
        dump: Option<PathBuf>,
    },
    /// List monitors and windows for --monitor and --window
    Sources {
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// List the video encoders of this computer for --encoder
    Encoders {
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Capture and encode without a receiver; print statistics
    Capture {
        /// Run time
        #[arg(short, long, value_name = "SECONDS", default_value_t = 5.0)]
        time: f64,
        #[command(flatten)]
        media: MediaArgs,
        /// Also write the video to this file (raw H.264/H.265, e.g. for ffplay)
        #[arg(long, value_name = "FILE")]
        dump: Option<PathBuf>,
    },
    /// List the receivers you trust
    Known,
    /// Forget the key of a receiver, e.g. after UxPlay was reinstalled
    Forget {
        /// Receiver name, as `known` shows it
        name: String,
    },
    /// Connect to a receiver, set up streams and disconnect again (protocol test)
    Connect {
        /// Receiver name (as `scan` shows it) or HOST:PORT; default: the only usable receiver
        receiver: Option<String>,
        /// Trust an unknown receiver without asking
        #[arg(long)]
        accept_new: bool,
        /// How long to keep the session
        #[arg(long, value_name = "SECONDS", default_value_t = 5.0)]
        hold: f64,
    },
}

#[derive(Args)]
struct MediaArgs {
    /// Video source
    #[arg(long, value_enum, value_name = "SOURCE", default_value_t = VideoSource::Screen)]
    video: VideoSource,
    #[cfg_attr(
        target_os = "linux",
        doc = "Only this monitor (see `sources`); on Wayland `ask`: the desktop asks which one"
    )]
    #[cfg_attr(
        windows,
        doc = "This monitor (see `sources`) instead of the primary one"
    )]
    #[arg(long, value_name = "NAME", conflicts_with = "no_video")]
    monitor: Option<String>,
    #[cfg_attr(
        target_os = "linux",
        doc = "Only this window: its title, part of it, or its id (see `sources`); on Wayland \
               `ask`: the desktop asks which one"
    )]
    #[cfg_attr(
        windows,
        doc = "Only this window: its title, part of it, or its id (see `sources`)"
    )]
    #[arg(long, value_name = "TITLE", conflicts_with_all = ["monitor", "no_video"])]
    window: Option<String>,
    /// Audio source
    #[arg(long, value_enum, value_name = "SOURCE", default_value_t = AudioSource::Monitor)]
    audio: AudioSource,
    /// No video
    #[arg(long, conflicts_with = "no_audio")]
    no_video: bool,
    /// No audio
    #[arg(long)]
    no_audio: bool,
    /// Video codec; auto: H.265 if receiver and hardware encoder support it
    #[arg(long, value_enum, default_value_t = CodecChoice::Auto)]
    codec: CodecChoice,
    /// Video encoder
    #[arg(long, value_enum, default_value_t = Encoder::Auto)]
    encoder: Encoder,
    /// Video size
    #[arg(long, value_name = "WxH", default_value = "1920x1080", value_parser = parse_size)]
    size: (u32, u32),
    /// How to scale a screen of another shape than the video
    #[arg(long, value_enum, default_value_t = Zoom::Fit)]
    zoom: Zoom,
    /// Frames per second
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=60))]
    fps: u32,
    /// Video bit rate
    #[arg(long, value_name = "KBIT/S", default_value_t = 6000, value_parser = clap::value_parser!(u32).range(100..=50000))]
    bitrate: u32,
}

impl MediaArgs {
    fn video(&self) -> Option<VideoConfig> {
        (!self.no_video).then(|| VideoConfig {
            source: self.video,
            part: match (&self.monitor, &self.window) {
                (Some(name), _) => Part::Monitor(name.as_str().into()),
                (_, Some(title)) => Part::Window(title.as_str().into()),
                _ => Part::All,
            },
            codec: self.codec,
            encoder: self.encoder,
            width: self.size.0,
            height: self.size.1,
            zoom: self.zoom,
            fps: self.fps,
            bitrate_kbps: self.bitrate,
            keyframe_interval: self.fps * 2,
        })
    }

    fn audio(&self) -> Option<AudioConfig> {
        (!self.no_audio).then_some(AudioConfig { source: self.audio })
    }
}

const EXAMPLES: &str = "  uxcast scan                      List receivers
  uxcast cast                      Stream to the only receiver
  uxcast cast \"Living Room\" -t 60  Stream to this receiver for 60 s
  uxcast cast TV --no-audio        Stream without sound
";

/// The command line; `uxcast --help` shows the parameters of all commands.
fn cli() -> clap::Command {
    Cli::command().after_help(overview())
}

fn overview() -> String {
    let mut cli = Cli::command().disable_help_subcommand(true);
    cli.build(); // completes the arguments
    let media = MediaArgs::augment_args(clap::Command::new("media"))
        .disable_help_flag(true)
        .help_template("{options}");
    let is_media = |arg: &clap::Arg| media.get_arguments().any(|m| m.get_id() == arg.get_id());
    let mut text = String::from("Commands:\n");
    for command in cli.get_subcommands() {
        text += &format!("  {}", command.get_name());
        for arg in command
            .get_arguments()
            .filter(|a| !is_media(a) && a.get_id() != "help")
        {
            let value = arg.get_value_names().map(|names| &names[0]);
            text += &match (arg.get_short(), value) {
                (Some(short), Some(value)) => format!(" [-{short} <{value}>]"),
                _ if arg.is_positional() => format!(" {arg}"),
                _ => format!(" [{arg}]"),
            };
        }
        if command.get_arguments().any(is_media) {
            text += " [MEDIA OPTIONS]";
        }
        let about = command.get_about().map(ToString::to_string);
        text += &format!("\n          {}\n", about.unwrap_or_default());
    }
    let media = media.clone().render_help().to_string();
    text +=
        "\nRECEIVER is a name that `scan` shows, or HOST:PORT; default: the only usable receiver\n";
    text += &format!("\nMedia options:\n{}\n", media.trim_end());
    text += &format!("\nExamples:\n{EXAMPLES}");
    text += "\nMore on a command: uxcast <COMMAND> --help";
    text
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
    let cli = Cli::from_arg_matches(&cli().get_matches()).unwrap_or_else(|e| e.exit());
    let code = run_and_report(cli);
    // Everything is torn down at this point. End without the C exit
    // handlers: after a stalled NVENC encoder, the NVIDIA driver's handler
    // blocks forever (seen with driver/GStreamer 1.24).
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    os::exit_now(code)
}

/// Returns the exit code.
fn run_and_report(cli: Cli) -> i32 {
    match run(cli) {
        Ok(()) => 0,
        Err(e) => {
            let message = if status::is_json() {
                format!("{e:#}")
            } else {
                format!("{e:?}")
            };
            status::report(&status::Event::Error { message });
            1
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Scan { json, timeout } => cmd_scan(json, timeout),
        Command::Sources { json } => cmd_sources(json),
        Command::Encoders { json } => cmd_encoders(json),
        Command::Capture { time, media, dump } => capture::run(
            time,
            media.video().as_ref(),
            media.audio().as_ref(),
            dump.as_deref(),
        ),
        Command::Known => trust::list(),
        Command::Forget { name } => trust::forget(&name),
        Command::Connect {
            receiver,
            hold,
            accept_new,
        } => connect::run(receiver.as_deref(), hold, accept_new),
        Command::Cast {
            receiver,
            accept_new,
            json,
            time,
            latency,
            media,
            dump,
        } => {
            if json {
                status::use_json();
            }
            cast::run(&cast::Options {
                receiver: receiver.as_deref(),
                accept_new,
                time,
                latency: Duration::from_millis(latency),
                video: media.video().as_ref(),
                audio: media.audio().as_ref(),
                dump: dump.as_deref(),
            })
        }
    }
}

fn cmd_sources(json: bool) -> Result<()> {
    let sources = media::list_sources()?;
    if json {
        let ask = sources.is_none();
        let (monitors, windows) = sources.unwrap_or_default();
        let all = serde_json::json!({ "ask": ask, "monitors": monitors, "windows": windows });
        println!("{}", serde_json::to_string_pretty(&all)?);
        return Ok(());
    }
    let Some((monitors, windows)) = sources else {
        println!("On Wayland the desktop shows what there is: use --monitor ask or --window ask");
        return Ok(());
    };
    println!("Monitors:");
    for m in monitors {
        let primary = if m.primary { "  (primary)" } else { "" };
        println!("  {}  {}x{}{primary}", m.name, m.width, m.height);
    }
    println!("Windows:");
    for w in windows {
        println!("  {:#x}  {}  ({})", w.id, w.title, w.program);
    }
    Ok(())
}

fn cmd_encoders(json: bool) -> Result<()> {
    media::init()?;
    let all = Encoder::CANDIDATES.iter().filter(|e| e.available());
    let all = all.filter_map(|e| Some((e.to_possible_value()?.get_name().to_owned(), e.label())));
    if json {
        let all: Vec<_> = all
            .map(|(name, label)| serde_json::json!({ "name": name, "label": label }))
            .collect();
        println!("{}", serde_json::to_string_pretty(&all)?);
        return Ok(());
    }
    for (name, label) in all {
        println!("{name}  {label}");
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_shows_the_parameters_of_all_commands() {
        cli().debug_assert();
        let help = cli().render_help().to_string();
        let mut plain = Cli::command();
        plain.build();
        for command in plain.get_subcommands().filter(|c| c.get_name() != "help") {
            assert!(help.contains(&format!("\n  {}", command.get_name())));
            for arg in command.get_arguments() {
                let short = arg.get_short().map(|s| format!("[-{s} <"));
                let shown = help.contains(&arg.to_string())
                    || short.is_some_and(|short| help.contains(&short));
                assert!(shown, "{arg} is missing");
            }
        }
        assert!(help.contains("cast [RECEIVER] "));
    }
}
