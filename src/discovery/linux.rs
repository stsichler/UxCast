//! Browsing with the system's mDNS service, Avahi, via D-Bus.

use std::collections::HashMap;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use zbus::MatchRule;
use zbus::blocking::MessageIterator;
use zbus::blocking::connection::{Builder, Connection};
use zbus::message::Type;

use super::{AIRPLAY_SERVICE, RAOP_SERVICE, Service};

/// Limit for each answer. Long: the system may have to start Avahi first.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

const AVAHI: &str = "org.freedesktop.Avahi";
const SERVER: &str = "org.freedesktop.Avahi.Server";

/// Any network interface or IP version.
const ANY: i32 = -1;
const IPV4: i32 = 0;
const IPV6: i32 = 1;

/// Signal `ItemNew`: network interface, IP version, name, type, domain, flags.
type Item = (i32, i32, String, String, String, u32);

/// Signal `Found`: network interface, IP version, name, type, domain, host,
/// IP version of the address, address, port, TXT record, flags.
#[rustfmt::skip]
type Resolved = (i32, i32, String, String, String, String, i32, String, u16, Vec<Vec<u8>>, u32);

/// Report services to `found` until it returns true, at most for `timeout`.
pub fn browse(timeout: Duration, found: impl FnMut(Service) -> bool) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let bus = Builder::system()
        .and_then(|b| b.method_timeout(ANSWER_TIMEOUT).build())
        .context("no D-Bus system bus, which leads to Avahi")?;
    let result = search(&bus, deadline, found);
    // Ends our queries, and the thread that reads the signals
    let _ = bus.close();
    result
}

fn search(
    bus: &Connection,
    deadline: Instant,
    mut found: impl FnMut(Service) -> bool,
) -> Result<()> {
    // Listen first: Avahi reports at once what it knows already
    let rule = MatchRule::builder().msg_type(Type::Signal).sender(AVAHI)?;
    let mut signals = MessageIterator::for_match_rule(rule.build(), bus, None)?;
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        while let Some(Ok(signal)) = signals.next() {
            if tx.send(signal).is_err() {
                break;
            }
        }
    });

    let mut server = None;
    for kind in [AIRPLAY_SERVICE, RAOP_SERVICE] {
        let query = (ANY, ANY, service_type(kind), "local", 0u32);
        let reply = bus
            .call_method(Some(AVAHI), "/", Some(SERVER), "ServiceBrowserNew", &query)
            .context(
                "cannot search for receivers: Avahi does not answer (is avahi-daemon running?); \
                 HOST:PORT works without it",
            )?;
        server = reply.header().sender().map(|s| s.to_owned());
    }

    while let Ok(signal) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        let header = signal.header();
        // Others on the bus can send us signals, too
        if header.sender() != server.as_ref() {
            continue;
        }
        let interface = header.interface().map_or("", |i| i.as_str());
        let member = header.member().map_or("", |m| m.as_str());
        match (interface.rsplit('.').next(), member) {
            (Some("ServiceBrowser"), "ItemNew") => {
                let (net, version, name, kind, domain, _): Item = signal.body().deserialize()?;
                // Each resolver reports only one address
                for address in [IPV4, IPV6] {
                    let query = (net, version, &name, &kind, &domain, address, 0u32);
                    bus.call_method(Some(AVAHI), "/", Some(SERVER), "ServiceResolverNew", &query)
                        .context("cannot ask Avahi for a receiver")?;
                }
            }
            (Some("ServiceBrowser"), "Failure") => {
                let error: String = signal.body().deserialize()?;
                bail!("cannot search for receivers: Avahi reports {error}");
            }
            // (`Failure` of a resolver: no such address, or gone)
            (Some("ServiceResolver"), "Found") => {
                let service = service(signal.body().deserialize()?);
                if service.is_some_and(&mut found) {
                    break;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Avahi's name for a service: `_airplay._tcp.local.` → `_airplay._tcp`.
fn service_type(kind: &str) -> &str {
    kind.trim_end_matches(".local.")
}

fn service(resolved: Resolved) -> Option<Service> {
    let (_, _, instance, kind, _, host, _, address, port, txt, _) = resolved;
    let kind = [AIRPLAY_SERVICE, RAOP_SERVICE]
        .into_iter()
        .find(|k| service_type(k) == kind)?;
    let mut entries = HashMap::new();
    for entry in txt {
        let entry = String::from_utf8_lossy(&entry);
        let (key, value) = entry.split_once('=').unwrap_or((&entry, ""));
        // If a key comes twice, the first one counts (RFC 6763)
        entries
            .entry(key.to_owned())
            .or_insert_with(|| value.to_owned());
    }
    Some(Service {
        kind,
        instance,
        host: host + ".",
        port,
        addresses: vec![address.parse().ok()?],
        txt: entries,
    })
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use super::*;

    fn resolved(kind: &str, address: &str) -> Resolved {
        let txt = ["deviceid=0a:1b:2c:3d:4e:5f", "pw", "a=b=c", "a=2"];
        (
            2,
            IPV4,
            "My TV".into(),
            kind.into(),
            "local".into(),
            "host.local".into(),
            IPV4,
            address.into(),
            7000,
            txt.map(|e| e.as_bytes().to_vec()).into(),
            0,
        )
    }

    #[test]
    fn service_from_avahi() {
        let s = service(resolved("_airplay._tcp", "192.0.2.40")).unwrap();
        assert_eq!((s.kind, s.port), (AIRPLAY_SERVICE, 7000));
        assert_eq!((&*s.instance, &*s.host), ("My TV", "host.local."));
        assert_eq!(s.addresses, ["192.0.2.40".parse::<IpAddr>().unwrap()]);
        assert_eq!(s.txt["deviceid"], "0a:1b:2c:3d:4e:5f");
        assert_eq!((&*s.txt["pw"], &*s.txt["a"]), ("", "b=c"));

        let s = service(resolved("_raop._tcp", "2001:db8::1")).unwrap();
        assert_eq!(s.kind, RAOP_SERVICE);
        assert!(service(resolved("_ipp._tcp", "192.0.2.40")).is_none());
        assert!(service(resolved("_raop._tcp", "none")).is_none());
    }
}
