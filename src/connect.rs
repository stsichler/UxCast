//! Choosing a receiver, and `uxcast connect` (protocol test without media).

use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::discovery::{self, Receiver};
use crate::proto::{Session, Target};

const SCAN_TIME: Duration = Duration::from_secs(3);
const FEEDBACK_INTERVAL: Duration = Duration::from_secs(2);

/// Find the receiver: `HOST:PORT`, a name from mDNS, or the only usable one.
pub fn resolve(spec: Option<&str>) -> Result<Target> {
    if let Some(addr) = spec.and_then(|s| s.parse::<SocketAddr>().ok()) {
        return Ok(Target {
            name: addr.to_string(),
            addr,
            public_key: None,
            features: None,
        });
    }
    let found = discovery::scan(SCAN_TIME)?;
    let usable: Vec<&Receiver> = found.iter().filter(|r| r.open).collect();
    let chosen = match spec {
        Some(name) => {
            let r = found
                .iter()
                .find(|r| r.name.eq_ignore_ascii_case(name))
                .with_context(|| format!("receiver {name:?} not found"))?;
            if !r.open {
                bail!("receiver {name:?} does not accept uxcast (UxPlay needs option -open)");
            }
            r
        }
        None => match usable.as_slice() {
            [r] => *r,
            [] => bail!("no usable receiver found (UxPlay with option -open)"),
            many => {
                let names: Vec<&str> = many.iter().map(|r| r.name.as_str()).collect();
                bail!("several receivers found, choose one: {}", names.join(", "));
            }
        },
    };
    target(chosen)
}

fn target(r: &Receiver) -> Result<Target> {
    let port = r.airplay_port.context("receiver has no AirPlay port")?;
    // prefer IPv4: link-local IPv6 addresses would need a scope id
    let ip = r
        .addresses
        .iter()
        .find(|a| a.is_ipv4())
        .or(r.addresses.first())
        .with_context(|| format!("no address for {}", r.name))?;
    let public_key = match &r.public_key {
        Some(hex) => Some(parse_key(hex).context("invalid pk in mDNS record")?),
        None => None,
    };
    Ok(Target {
        name: r.name.clone(),
        addr: SocketAddr::new(*ip, port),
        public_key,
        features: r.features,
    })
}

fn parse_key(hex: &str) -> Result<[u8; 32]> {
    if hex.len() != 64 || !hex.is_ascii() {
        bail!("expected 64 hex digits");
    }
    let mut key = [0u8; 32];
    for (i, b) in key.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)?;
    }
    Ok(key)
}

pub fn run(spec: Option<&str>, hold: f64) -> Result<()> {
    let target = resolve(spec)?;
    println!("connecting to {} ({})", target.name, target.addr);
    let mut session = Session::connect(&target)?;
    println!(
        "paired{}, session set up",
        if target.public_key.is_some() {
            " (receiver key verified)"
        } else {
            " (receiver key not checked)"
        }
    );
    let mirror = session.setup_mirror()?;
    println!("mirror stream: data port {}", mirror.data_port);
    let any = if session.peer_addr()?.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let control = UdpSocket::bind(any)?;
    let audio = session.setup_audio(control.local_addr()?.port())?;
    println!(
        "audio stream: data port {}, control port {}",
        audio.data_port, audio.control_port
    );
    session.record()?;
    println!("recording, holding the session for {hold:.0} s");
    let end = Instant::now() + Duration::from_secs_f64(hold.max(0.0));
    while Instant::now() < end {
        std::thread::sleep(FEEDBACK_INTERVAL.min(end.saturating_duration_since(Instant::now())));
        session.feedback()?;
    }
    let timing = session.timing_requests();
    session.teardown()?;
    println!("torn down; receiver asked for our time {timing} times");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_hex() {
        let k = parse_key(&"0f".repeat(32)).unwrap();
        assert_eq!(k, [0x0f; 32]);
        assert!(parse_key("0f").is_err());
        assert!(parse_key(&"zz".repeat(32)).is_err());
    }
}
