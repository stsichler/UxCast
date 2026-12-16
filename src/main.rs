//! uxcast - stream the Linux desktop to a UxPlay receiver.

mod discovery;

use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};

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
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Scan { json, timeout } => cmd_scan(json, timeout),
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
        let addr = r.addresses.first().map(|a| a.to_string()).unwrap_or_default();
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
            if r.open { "  [usable]" } else { "  (no open mode: not usable)" },
        );
    }
    Ok(())
}
