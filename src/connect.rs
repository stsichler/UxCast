//! Choosing a receiver, and `uxcast connect` (protocol test without media).

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::discovery::{self, Receiver};
use crate::proto::{Session, Target, udp_socket};
use crate::trust;

const SCAN_TIME: Duration = Duration::from_secs(3);

/// Find the receiver: `HOST:PORT`, a name from mDNS, or the only usable one.
pub fn resolve(spec: Option<&str>) -> Result<Target> {
    if let Some(addr) = spec.and_then(|s| s.parse::<SocketAddr>().ok()) {
        return Ok(Target {
            name: addr.to_string(),
            addr,
            by_address: true,
            features: None,
        });
    }
    let found = discovery::scan_until(SCAN_TIME, |found| {
        spec.is_some_and(|name| found.iter().any(|r| is_named(r, name) && is_complete(r)))
    })?;
    let usable: Vec<&Receiver> = found.iter().filter(|r| r.open).collect();
    let chosen = match spec {
        Some(name) => {
            let r = found
                .iter()
                .find(|r| is_named(r, name))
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

fn is_named(r: &Receiver, name: &str) -> bool {
    crate::trust::same_name(&r.name, name)
}

/// Whether all is known that [`target`] needs. The services and addresses of a
/// receiver are found one by one.
fn is_complete(r: &Receiver) -> bool {
    r.open && r.airplay_port.is_some() && r.addresses.iter().any(|a| a.is_ipv4())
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
    Ok(Target {
        name: r.name.clone(),
        addr: SocketAddr::new(*ip, port),
        by_address: false,
        features: r.features,
    })
}

/// Connect to a receiver the user trusts.
pub fn open(target: &Target, accept_new: bool) -> Result<Session> {
    Session::connect(target, &mut trust::User::new(target, accept_new)?)
}

pub fn run(spec: Option<&str>, hold: f64, accept_new: bool) -> Result<()> {
    let target = resolve(spec)?;
    println!("connecting to {} ({})", target.name, target.addr);
    let mut session = open(&target, accept_new)?;
    println!("paired, session set up");
    let mirror = session.setup_mirror()?;
    println!("mirror stream: data port {}", mirror.data_port);
    let control = udp_socket(session.peer_addr()?.ip())?;
    let audio = session.setup_audio(control.local_addr()?.port(), true)?;
    println!(
        "audio stream: data port {}, control port {}",
        audio.data_port, audio.control_port
    );
    session.record()?;
    println!("recording, holding the session for {hold:.0} s");
    let end = Instant::now() + Duration::from_secs_f64(hold.max(0.0));
    while Instant::now() < end {
        let left = end.saturating_duration_since(Instant::now());
        std::thread::sleep(Session::FEEDBACK_INTERVAL.min(left));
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
    fn names_ignore_case_beyond_ascii_too() {
        let r = Receiver {
            name: "KÜCHE".into(),
            ..Default::default()
        };
        assert!(is_named(&r, "küche"));
        assert!(!is_named(&r, "kuche"));
    }

    #[test]
    fn a_receiver_is_complete_with_airplay_and_ipv4() {
        let mut r = Receiver {
            raop_port: Some(7000),
            addresses: vec!["fe80::1".parse().unwrap()],
            ..Default::default()
        };
        assert!(!is_complete(&r));
        (r.open, r.airplay_port) = (true, Some(7000));
        assert!(!is_complete(&r));
        r.addresses.push("192.0.2.40".parse().unwrap());
        assert!(is_complete(&r));
        r.open = false;
        assert!(!is_complete(&r));
    }
}
