//! Browsing with our own mDNS client.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use mdns_sd::{ServiceDaemon, ServiceEvent};

use super::{AIRPLAY_SERVICE, RAOP_SERVICE, Service};

pub fn browse(timeout: Duration) -> Result<Vec<Service>> {
    let daemon = ServiceDaemon::new().context("cannot start mDNS daemon")?;
    let rx_airplay = daemon
        .browse(AIRPLAY_SERVICE)
        .context("mDNS browse failed")?;
    let rx_raop = daemon.browse(RAOP_SERVICE).context("mDNS browse failed")?;

    let deadline = Instant::now() + timeout;
    let mut found = Vec::new();
    // Both channels are drained in turns; short waits keep both responsive.
    while Instant::now() < deadline {
        for (kind, rx) in [(AIRPLAY_SERVICE, &rx_airplay), (RAOP_SERVICE, &rx_raop)] {
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50));
            if let Ok(ServiceEvent::ServiceResolved(s)) = rx.recv_timeout(wait) {
                found.push(Service {
                    kind,
                    instance: instance_name(&s.fullname, kind),
                    host: s.host.clone(),
                    port: s.port,
                    addresses: s.addresses.iter().map(|a| a.to_ip_addr()).collect(),
                    txt: s.txt_properties.clone().into_property_map_str(),
                });
            }
        }
    }
    let _ = daemon.shutdown();
    Ok(found)
}

/// Instance part of a full service name (`Name._airplay._tcp.local.` → `Name`).
fn instance_name(fullname: &str, service: &str) -> String {
    let inst = fullname
        .strip_suffix(service)
        .map(|s| s.trim_end_matches('.'))
        .unwrap_or(fullname);
    // undo DNS-SD escaping (`\.`, `\\`, `\064`)
    let mut out = Vec::new();
    let b = inst.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(u8::is_ascii_digit) {
            let n: u32 = inst[i + 1..i + 4].parse().unwrap_or(0);
            out.push(n.min(255) as u8);
            i += 4;
        } else if b[i] == b'\\' && i + 1 < b.len() {
            out.push(b[i + 1]);
            i += 2;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_name_unescapes() {
        assert_eq!(
            instance_name("0A1B2C3D4E5F\\064TV._raop._tcp.local.", RAOP_SERVICE),
            "0A1B2C3D4E5F@TV"
        );
        assert_eq!(
            instance_name("A\\.B._airplay._tcp.local.", AIRPLAY_SERVICE),
            "A.B"
        );
        assert_eq!(
            instance_name("TV._airplay._tcp.local.", AIRPLAY_SERVICE),
            "TV"
        );
    }
}
