//! Find AirPlay receivers (UxPlay) on the LAN via mDNS / DNS-SD.
//!
//! A receiver announces two services: `_airplay._tcp` (instance name = device
//! name, TXT key `deviceid`) and `_raop._tcp` (instance name
//! `<DEVICEID-HEX>@<name>`). Both are merged into one [`Receiver`] by device id.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use mdns_sd::{ServiceDaemon, ServiceEvent};
use serde::Serialize;

pub const AIRPLAY_SERVICE: &str = "_airplay._tcp.local.";
pub const RAOP_SERVICE: &str = "_raop._tcp.local.";

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Receiver {
    /// Device name as shown to users.
    pub name: String,
    /// Device id (MAC-like, `aa:bb:cc:dd:ee:ff`).
    pub device_id: Option<String>,
    /// mDNS host name, e.g. `host.local.`.
    pub host: String,
    pub addresses: Vec<IpAddr>,
    pub airplay_port: Option<u16>,
    pub raop_port: Option<u16>,
    pub model: Option<String>,
    pub source_version: Option<String>,
    /// 64-bit feature mask (TXT `features` / `ft`: `0xLOW,0xHIGH`).
    pub features: Option<u64>,
    /// Ed25519 public key of the receiver (hex), TXT `pk`.
    pub public_key: Option<String>,
    /// Receiver requires a password (TXT `pw` / `pw=true`).
    pub password: bool,
    /// Receiver accepts senders without FairPlay (UxPlay `-open`, TXT `open=1`).
    /// Only such receivers can be used by uxcast.
    pub open: bool,
}

/// Fields parsed from one service's TXT record.
#[derive(Debug, Default, PartialEq)]
pub struct TxtInfo {
    pub device_id: Option<String>,
    pub model: Option<String>,
    pub source_version: Option<String>,
    pub features: Option<u64>,
    pub public_key: Option<String>,
    pub password: bool,
    pub open: bool,
}

/// Parse a feature mask: `0x527FFEE6,0x0` (low, high 32 bits) or `0x5A7FFFF7`.
pub fn parse_features(s: &str) -> Option<u64> {
    fn word(w: &str) -> Option<u64> {
        let w = w.trim();
        let hex = w.strip_prefix("0x").or_else(|| w.strip_prefix("0X"));
        let v = match hex {
            Some(h) => u64::from_str_radix(h, 16).ok()?,
            None => w.parse().ok()?,
        };
        (v <= u32::MAX as u64).then_some(v)
    }
    match s.split_once(',') {
        Some((lo, hi)) => Some(word(lo)? | word(hi)? << 32),
        None => word(s),
    }
}

/// Normalize a device id to lowercase `aa:bb:cc:dd:ee:ff`; accepts that form
/// or 12 hex digits without separators (as in the RAOP instance name).
pub fn normalize_device_id(s: &str) -> Option<String> {
    let hex: String = s.chars().filter(|c| *c != ':' && *c != '-').collect();
    if hex.len() != 12 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let hex = hex.to_ascii_lowercase();
    Some(
        (0..6)
            .map(|i| &hex[2 * i..2 * i + 2])
            .collect::<Vec<_>>()
            .join(":"),
    )
}

fn truthy(v: &str) -> bool {
    matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes")
}

/// Parse an `_airplay._tcp` TXT record.
pub fn parse_airplay_txt(txt: &HashMap<String, String>) -> TxtInfo {
    let get = |k: &str| txt.get(k).filter(|v| !v.is_empty()).cloned();
    TxtInfo {
        device_id: txt.get("deviceid").and_then(|v| normalize_device_id(v)),
        model: get("model"),
        source_version: get("srcvers"),
        features: txt.get("features").and_then(|v| parse_features(v)),
        public_key: get("pk"),
        password: txt.get("pw").is_some_and(|v| truthy(v)),
        open: txt.get("open").is_some_and(|v| truthy(v)),
    }
}

/// Parse a `_raop._tcp` TXT record; the device id comes from the instance name.
pub fn parse_raop_txt(instance: &str, txt: &HashMap<String, String>) -> TxtInfo {
    let get = |k: &str| txt.get(k).filter(|v| !v.is_empty()).cloned();
    TxtInfo {
        device_id: instance
            .split_once('@')
            .and_then(|(id, _)| normalize_device_id(id)),
        model: get("am"),
        source_version: get("vs"),
        features: txt.get("ft").and_then(|v| parse_features(v)),
        public_key: get("pk"),
        password: txt.get("pw").is_some_and(|v| truthy(v)),
        // UxPlay announces open mode only via _airplay._tcp
        open: false,
    }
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

/// One resolved service, before merging.
struct Found {
    service: &'static str,
    instance: String,
    host: String,
    port: u16,
    addresses: Vec<IpAddr>,
    txt: TxtInfo,
}

/// Merge AirPlay and RAOP announcements of the same device. AirPlay values
/// win; RAOP fills gaps. Services without a device id stay separate.
fn merge(found: Vec<Found>) -> Vec<Receiver> {
    let mut by_key: BTreeMap<String, Receiver> = BTreeMap::new();
    // AirPlay first, so its values take precedence
    let (airplay, raop): (Vec<_>, Vec<_>) = found
        .into_iter()
        .partition(|f| f.service == AIRPLAY_SERVICE);
    for f in airplay.into_iter().chain(raop) {
        let is_airplay = f.service == AIRPLAY_SERVICE;
        let key = f
            .txt
            .device_id
            .clone()
            .unwrap_or_else(|| format!("{}|{}", f.service, f.instance));
        let r = by_key.entry(key).or_default();
        if r.name.is_empty() {
            r.name = if is_airplay {
                f.instance.clone()
            } else {
                f.instance
                    .split_once('@')
                    .map_or(f.instance.clone(), |(_, n)| n.to_string())
            };
        }
        if r.host.is_empty() {
            r.host = f.host;
        }
        for a in f.addresses {
            if !r.addresses.contains(&a) {
                r.addresses.push(a);
            }
        }
        if is_airplay {
            r.airplay_port = Some(f.port);
        } else {
            r.raop_port = Some(f.port);
        }
        let t = f.txt;
        r.device_id = r.device_id.take().or(t.device_id);
        r.model = r.model.take().or(t.model);
        r.source_version = r.source_version.take().or(t.source_version);
        r.features = r.features.or(t.features);
        r.public_key = r.public_key.take().or(t.public_key);
        r.password |= t.password;
        r.open |= t.open;
    }
    let mut list: Vec<Receiver> = by_key.into_values().collect();
    for r in &mut list {
        // IPv4 first, then by value
        r.addresses.sort_by_key(|a| (a.is_ipv6(), *a));
    }
    list.sort_by(|a, b| a.name.cmp(&b.name));
    list
}

/// Browse the LAN for `timeout` and return all receivers found.
pub fn scan(timeout: Duration) -> Result<Vec<Receiver>> {
    let daemon = ServiceDaemon::new().context("cannot start mDNS daemon")?;
    let rx_airplay = daemon
        .browse(AIRPLAY_SERVICE)
        .context("mDNS browse failed")?;
    let rx_raop = daemon.browse(RAOP_SERVICE).context("mDNS browse failed")?;

    let deadline = Instant::now() + timeout;
    let mut found = Vec::new();
    // Both channels are drained in turns; short waits keep both responsive.
    while Instant::now() < deadline {
        for (service, rx) in [(AIRPLAY_SERVICE, &rx_airplay), (RAOP_SERVICE, &rx_raop)] {
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50));
            if let Ok(ServiceEvent::ServiceResolved(s)) = rx.recv_timeout(wait) {
                let txt: HashMap<String, String> = s.txt_properties.clone().into_property_map_str();
                let instance = instance_name(&s.fullname, service);
                let info = if service == AIRPLAY_SERVICE {
                    parse_airplay_txt(&txt)
                } else {
                    parse_raop_txt(&instance, &txt)
                };
                found.push(Found {
                    service,
                    instance,
                    host: s.host.clone(),
                    port: s.port,
                    addresses: s.addresses.iter().map(|a| a.to_ip_addr()).collect(),
                    txt: info,
                });
            }
        }
    }
    let _ = daemon.shutdown();
    Ok(merge(found))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn txt(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn features_two_words() {
        assert_eq!(parse_features("0x527FFEE6,0x0"), Some(0x527F_FEE6));
        assert_eq!(parse_features("0x5A7FFFF7,0x1E"), Some(0x1E_5A7F_FFF7));
    }

    #[test]
    fn features_one_word_and_errors() {
        assert_eq!(parse_features("0x5A7FFFF7"), Some(0x5A7F_FFF7));
        assert_eq!(parse_features("12"), Some(12));
        assert_eq!(parse_features("0xZZ"), None);
        assert_eq!(parse_features("0x1,"), None);
        assert_eq!(parse_features("0x100000000"), None);
    }

    #[test]
    fn device_id_forms() {
        let want = Some("0a:1b:2c:3d:4e:5f".to_string());
        assert_eq!(normalize_device_id("0A:1B:2C:3D:4E:5F"), want);
        assert_eq!(normalize_device_id("0A1B2C3D4E5F"), want);
        assert_eq!(normalize_device_id("0A1B2C3D4E5"), None);
        assert_eq!(normalize_device_id("G83ADD34257F"), None);
    }

    #[test]
    fn airplay_txt_from_uxplay() {
        // TXT record as announced by UxPlay 1.71
        let t = txt(&[
            ("deviceid", "0a:1b:2c:3d:4e:5f"),
            ("features", "0x527FFEE6,0x0"),
            ("flags", "0x4"),
            ("model", "AppleTV3,2"),
            (
                "pk",
                "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff",
            ),
            ("pw", "false"),
            ("srcvers", "220.68"),
            ("vv", "2"),
        ]);
        let i = parse_airplay_txt(&t);
        assert_eq!(i.device_id.as_deref(), Some("0a:1b:2c:3d:4e:5f"));
        assert_eq!(i.features, Some(0x527F_FEE6));
        assert_eq!(i.model.as_deref(), Some("AppleTV3,2"));
        assert_eq!(i.source_version.as_deref(), Some("220.68"));
        assert!(i.public_key.as_deref().unwrap().starts_with("001122"));
        assert!(!i.password);
        assert!(!i.open);
    }

    #[test]
    fn open_flag() {
        assert!(parse_airplay_txt(&txt(&[("open", "1")])).open);
        assert!(!parse_airplay_txt(&txt(&[("open", "0")])).open);
        let ap = parse_airplay_txt(&txt(&[("deviceid", "0a:1b:2c:3d:4e:5f"), ("open", "1")]));
        let ra = parse_raop_txt("0A1B2C3D4E5F@TV", &txt(&[]));
        let list = merge(vec![
            found(RAOP_SERVICE, "0A1B2C3D4E5F@TV", 7000, ra),
            found(AIRPLAY_SERVICE, "TV", 7000, ap),
        ]);
        assert!(list[0].open);
    }

    #[test]
    fn password_flag() {
        assert!(parse_airplay_txt(&txt(&[("pw", "true")])).password);
        assert!(parse_raop_txt("x@y", &txt(&[("pw", "1")])).password);
        assert!(!parse_airplay_txt(&txt(&[])).password);
    }

    #[test]
    fn raop_txt_and_instance() {
        let t = txt(&[
            ("ft", "0x527FFEE6,0x0"),
            ("am", "AppleTV3,2"),
            ("vs", "220.68"),
        ]);
        let i = parse_raop_txt("0A1B2C3D4E5F@TV", &t);
        assert_eq!(i.device_id.as_deref(), Some("0a:1b:2c:3d:4e:5f"));
        assert_eq!(i.features, Some(0x527F_FEE6));
        assert_eq!(i.model.as_deref(), Some("AppleTV3,2"));
    }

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

    fn found(service: &'static str, instance: &str, port: u16, txt: TxtInfo) -> Found {
        Found {
            service,
            instance: instance.into(),
            host: "host.local.".into(),
            port,
            addresses: vec!["192.0.2.40".parse().unwrap()],
            txt,
        }
    }

    #[test]
    fn merge_by_device_id() {
        let ap = parse_airplay_txt(&txt(&[("deviceid", "0a:1b:2c:3d:4e:5f"), ("model", "M")]));
        let ra = parse_raop_txt("0A1B2C3D4E5F@TV", &txt(&[("am", "other"), ("vs", "1.0")]));
        // RAOP arrives first; AirPlay values must still win
        let list = merge(vec![
            found(RAOP_SERVICE, "0A1B2C3D4E5F@TV", 7000, ra),
            found(AIRPLAY_SERVICE, "TV", 7000, ap),
        ]);
        assert_eq!(list.len(), 1);
        let r = &list[0];
        assert_eq!(r.name, "TV");
        assert_eq!(r.model.as_deref(), Some("M"));
        assert_eq!(r.source_version.as_deref(), Some("1.0"));
        assert_eq!((r.airplay_port, r.raop_port), (Some(7000), Some(7000)));
        assert_eq!(r.addresses.len(), 1);
    }

    #[test]
    fn merge_without_device_id_keeps_apart() {
        let list = merge(vec![
            found(AIRPLAY_SERVICE, "A", 1, TxtInfo::default()),
            found(AIRPLAY_SERVICE, "B", 2, TxtInfo::default()),
        ]);
        assert_eq!(list.len(), 2);
    }
}
