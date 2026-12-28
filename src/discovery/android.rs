//! Android: only Java can use the system's mDNS service, so the app searches
//! (`Receivers.kt`) and passes on what it found.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{AIRPLAY_SERVICE, Service};

/// The app puts the services here, as JSON.
const SERVICES: &str = "UXCAST_SERVICES";

/// An AirPlay service.
#[derive(Deserialize)]
struct Found {
    name: String,
    port: u16,
    addresses: Vec<String>,
    txt: HashMap<String, String>,
}

pub fn browse(_: Duration, found: impl FnMut(Service) -> bool) -> Result<()> {
    let services = std::env::var(SERVICES)
        .context("only the app can search for receivers on Android, use HOST:PORT")?;
    report(&services, found)
}

fn report(services: &str, mut found: impl FnMut(Service) -> bool) -> Result<()> {
    let services: Vec<Found> = serde_json::from_str(services).context("invalid receivers")?;
    for f in services {
        let address = |a: &String| a.parse::<IpAddr>().ok();
        let service = Service {
            kind: AIRPLAY_SERVICE,
            instance: f.name,
            host: String::new(),
            port: f.port,
            addresses: f.addresses.iter().filter_map(address).collect(),
            txt: f.txt,
        };
        if found(service) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn services_of_the_app() {
        let json = r#"[{"name": "TV", "port": 7000, "addresses": ["192.0.2.1", "fe80::1%wlan0"],
                        "txt": {"open": "1"}}]"#;
        let mut all = Vec::new();
        report(json, |s| {
            all.push(s);
            false
        })
        .unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!((all[0].instance.as_str(), all[0].port), ("TV", 7000));
        assert_eq!(all[0].addresses, ["192.0.2.1".parse::<IpAddr>().unwrap()]);
        assert_eq!(all[0].txt["open"], "1");
    }
}
