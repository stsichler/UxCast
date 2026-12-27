//! A session with a receiver: connect, pair, SETUP, streams, RECORD, TEARDOWN.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ed25519_dalek::SigningKey;
use sha2::{Digest, Sha512};

use super::pairing::{self, Paired};
use super::plist::{self, Dictionary, Value};
use super::rtsp::{BINARY_PLIST, Rtsp};
use super::timing::TimingServer;
use super::{from_plist, random};
use crate::media::alac;
use crate::os;
use crate::status::{self, Event};

/// Connecting and waiting for a reply; UxPlay answers within milliseconds.
const TIMEOUT: Duration = Duration::from_secs(5);
/// Setting up a stream: UxPlay replies when its output has started. The first
/// time that can take more than 5 s on a Raspberry Pi.
const SETUP_TIMEOUT: Duration = Duration::from_secs(20);
/// Waiting for the TEARDOWN reply after an error.
const ABORT_TIMEOUT: Duration = Duration::from_secs(1);
/// Stream types in SETUP.
const STREAM_MIRROR: u64 = 110;
const STREAM_AUDIO: u64 = 96;
/// Audio compression type ALAC, and its `audioFormat` bit (44100/16/2).
const CT_ALAC: u64 = 2;
const AUDIO_FORMAT_ALAC_44100_16_2: u64 = 0x40000;

const PIN_ATTEMPTS: usize = 3;
/// Status flag (TXT `sf`): the receiver shows a PIN for pairing.
const STATUS_PIN: u64 = 0x8;

/// Decides whether a receiver is the one the user means.
pub trait Trust {
    /// Our key; a receiver recognizes us by it after PIN pairing.
    fn own_key(&self) -> SigningKey;
    /// Whether this is the receiver's known key; fails if it has another one.
    fn is_known(&self, key: &[u8; 32]) -> Result<bool>;
    /// Let the user decide about an unknown key; fails if they refuse.
    fn confirm(&mut self, key: &[u8; 32]) -> Result<()>;
    /// Ask the user for the PIN that the receiver shows.
    fn ask_pin(&mut self) -> Result<String>;
    /// The key is certain, by PIN.
    fn remember(&mut self, key: &[u8; 32]);
    /// Others can compute the receiver's private key.
    fn warn_guessable(&mut self);
}

/// Where to connect.
pub struct Target {
    pub name: String,
    pub addr: SocketAddr,
    /// `name` is only the address the user gave.
    pub by_address: bool,
    /// AirPlay feature mask from mDNS, if known.
    pub features: Option<u64>,
}

impl Target {
    /// Whether the receiver accepts H.265 (feature bit 42,
    /// SupportsScreenMultiCodec); `None` if unknown.
    pub fn supports_h265(&self) -> Option<bool> {
        self.features.map(|f| f & (1 << 42) != 0)
    }
}

#[derive(Debug)]
pub struct MirrorSetup {
    /// TCP port for the video stream.
    pub data_port: u16,
    /// Part of the video key derivation.
    pub stream_connection_id: u64,
}

#[derive(Debug)]
pub struct AudioSetup {
    /// UDP port for audio RTP packets.
    pub data_port: u16,
    /// UDP port for sync packets and resend requests.
    pub control_port: u16,
}

pub struct Session {
    rtsp: Rtsp,
    timing: TimingServer,
    url: String,
    /// Stream key (open mode) and audio IV.
    pub aes_key: [u8; 16],
    pub aes_iv: [u8; 16],
}

impl Session {
    /// Connect, make sure it is the right receiver and send the first SETUP
    /// (keys and timing).
    pub fn connect(target: &Target, trust: &mut dyn Trust) -> Result<Self> {
        let (device_id, name) = identity();
        let (mut rtsp, paired) = authenticate(target, trust, &device_id)?;
        let local = rtsp.local_addr()?.ip();
        let timing = TimingServer::start(local)?;
        let aes_iv: [u8; 16] = random();
        let host = match local {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("[{ip}]"),
        };
        let url = format!("rtsp://{host}/{}", u64::from_be_bytes(random()));

        let mut d = Dictionary::new();
        d.insert("eiv".into(), Value::Data(aes_iv.to_vec()));
        d.insert("deviceID".into(), device_id.into());
        d.insert("name".into(), name.into());
        d.insert("model".into(), "UxCast".into());
        d.insert("sourceVersion".into(), env!("CARGO_PKG_VERSION").into());
        d.insert("timingProtocol".into(), "NTP".into());
        d.insert("timingPort".into(), u64::from(timing.port()).into());
        let r = rtsp.request("SETUP", &url, Some(BINARY_PLIST), &plist::write(d))?;
        let reply = from_plist(&r.body).context("SETUP")?;
        let Ok(timing_port) = port(&reply, "timingPort") else {
            bail!("SETUP: receiver did not accept the session (no timing port in reply)");
        };
        let mut receiver = rtsp.peer_addr()?;
        receiver.set_port(timing_port);
        timing.open_firewall(receiver)?;
        Ok(Self {
            rtsp,
            timing,
            url,
            aes_key: pairing::open_mode_key(&paired.shared_secret),
            aes_iv,
        })
    }

    pub fn peer_addr(&self) -> Result<SocketAddr> {
        self.rtsp.peer_addr()
    }

    /// Number of time requests from the receiver answered so far.
    pub fn timing_requests(&self) -> u64 {
        self.timing.answered()
    }

    /// Set up the screen mirroring stream (H.264).
    pub fn setup_mirror(&mut self) -> Result<MirrorSetup> {
        let id = u64::from_be_bytes(random()) >> 1; // positive as a signed int64
        let mut s = Dictionary::new();
        s.insert("type".into(), STREAM_MIRROR.into());
        s.insert("streamConnectionID".into(), id.into());
        let reply = self.setup_stream(s, STREAM_MIRROR)?;
        let data_port = port(&reply, "dataPort")?;
        Ok(MirrorSetup {
            data_port,
            stream_connection_id: id,
        })
    }

    /// Set up the audio stream (ALAC 44100/16/2). `control_port` is our UDP
    /// port for the receiver's resend requests. `with_video`: play it in time
    /// with the mirrored screen.
    pub fn setup_audio(&mut self, control_port: u16, with_video: bool) -> Result<AudioSetup> {
        let mut s = Dictionary::new();
        s.insert("type".into(), STREAM_AUDIO.into());
        s.insert("ct".into(), CT_ALAC.into());
        s.insert("spf".into(), (alac::FRAME_SAMPLES as u64).into());
        s.insert("audioFormat".into(), AUDIO_FORMAT_ALAC_44100_16_2.into());
        s.insert("controlPort".into(), u64::from(control_port).into());
        s.insert("isMedia".into(), true.into());
        s.insert("usingScreen".into(), with_video.into());
        let reply = self.setup_stream(s, STREAM_AUDIO)?;
        Ok(AudioSetup {
            data_port: port(&reply, "dataPort")?,
            control_port: port(&reply, "controlPort")?,
        })
    }

    fn setup_stream(&mut self, stream: Dictionary, kind: u64) -> Result<Dictionary> {
        let mut d = Dictionary::new();
        d.insert(
            "streams".into(),
            Value::Array(vec![Value::Dictionary(stream)]),
        );
        self.rtsp.set_timeout(SETUP_TIMEOUT)?;
        let r = self
            .rtsp
            .request("SETUP", &self.url, Some(BINARY_PLIST), &plist::write(d))?;
        self.rtsp.set_timeout(TIMEOUT)?;
        let reply = from_plist(&r.body).context("SETUP")?;
        let streams = reply
            .get("streams")
            .and_then(Value::as_array)
            .context("SETUP: no streams in reply")?;
        streams
            .iter()
            .filter_map(Value::as_dictionary)
            .find(|s| get_u64(s, "type") == Some(kind))
            .cloned()
            .with_context(|| format!("SETUP: receiver did not set up stream type {kind}"))
    }

    pub fn record(&mut self) -> Result<()> {
        self.rtsp.request("RECORD", &self.url, None, &[])?;
        Ok(())
    }

    /// How often the receiver expects [`Self::feedback`].
    pub const FEEDBACK_INTERVAL: Duration = Duration::from_secs(2);

    /// Heartbeat.
    pub fn feedback(&mut self) -> Result<()> {
        self.rtsp.request("POST", "/feedback", None, &[])?;
        Ok(())
    }

    /// End the session (all streams).
    pub fn teardown(mut self) -> Result<()> {
        self.rtsp.request("TEARDOWN", &self.url, None, &[])?;
        Ok(())
    }

    /// End the session after an error: try TEARDOWN, but do not wait long
    /// for a receiver that may be gone.
    pub fn abort(mut self) {
        let _ = self.rtsp.set_timeout(ABORT_TIMEOUT);
        let _ = self.rtsp.request("TEARDOWN", &self.url, None, &[]);
    }
}

/// Connect and agree on a secret with the receiver the user means, and only
/// with that one: everything else on the network is untrusted.
fn authenticate(target: &Target, trust: &mut dyn Trust, device_id: &str) -> Result<(Rtsp, Paired)> {
    let own = trust.own_key();
    loop {
        let mut rtsp = Rtsp::connect(target.addr, TIMEOUT)?;
        let pin = wants_pin(&mut rtsp)?;
        let id = receiver_id(&mut rtsp)?;
        let key = pairing::receiver_key(&mut rtsp, &own)?;
        let mut trusted = trust.is_known(&key)?;
        if pin && !trusted {
            pair_with_pin(&mut rtsp, trust, device_id, &key)?;
            trusted = true;
        }
        let paired = match pairing::verify(&mut rtsp, &own, &key)? {
            Some(p) => p,
            None => {
                pair_with_pin(&mut rtsp, trust, device_id, &key)?;
                trusted = true;
                pairing::verify(&mut rtsp, &own, &key)?
                    .context("receiver does not accept our key, despite the PIN")?
            }
        };
        if id.is_some_and(|id| pairing::is_guessable(&key, &id)) {
            trust.warn_guessable();
        }
        if trusted {
            return Ok((rtsp, paired));
        }
        // UxPlay drops silent connections: do not keep it waiting for the user
        drop(rtsp);
        trust.confirm(&key)?;
    }
}

fn pair_with_pin(
    rtsp: &mut Rtsp,
    trust: &mut dyn Trust,
    device_id: &str,
    key: &[u8; 32],
) -> Result<()> {
    for _ in 0..PIN_ATTEMPTS {
        pairing::show_pin(rtsp)?;
        let pin = trust.ask_pin()?;
        match pairing::pair_with_pin(rtsp, &trust.own_key(), device_id, &pin)? {
            Some(k) if k == *key => {
                trust.remember(key);
                return Ok(());
            }
            Some(_) => bail!("the receiver's key was replaced on the way: someone interferes"),
            None => status::report(&Event::WrongPin),
        }
    }
    bail!("PIN pairing failed")
}

/// Whether the receiver demands PIN pairing from new senders (UxPlay `-pin`).
fn wants_pin(rtsp: &mut Rtsp) -> Result<bool> {
    let mut d = Dictionary::new();
    d.insert("qualifier".into(), Value::Array(vec!["txtRAOP".into()]));
    let r = rtsp.send("GET", "/info", Some(BINARY_PLIST), &plist::write(d))?;
    let reply = from_plist(&r.body).unwrap_or_default();
    let txt = reply.get("txtRAOP").and_then(Value::as_data);
    let flags = txt.and_then(|t| txt_value(t, "sf"));
    let flags = flags.and_then(|f| u64::from_str_radix(f.trim_start_matches("0x"), 16).ok());
    Ok(flags.is_some_and(|f| f & STATUS_PIN != 0))
}

fn receiver_id(rtsp: &mut Rtsp) -> Result<Option<String>> {
    let r = rtsp.send("GET", "/info", None, &[])?;
    let reply = from_plist(&r.body).unwrap_or_default();
    let id = reply.get("deviceID").and_then(Value::as_string);
    Ok(id.map(String::from))
}

/// A value from a DNS TXT record (strings `key=value`, each after its length).
fn txt_value<'a>(mut txt: &'a [u8], key: &str) -> Option<&'a str> {
    while let Some((&len, rest)) = txt.split_first() {
        let (entry, rest) = rest.split_at_checked(len.into())?;
        match std::str::from_utf8(entry).ok()?.split_once('=') {
            Some((k, v)) if k == key => return Some(v),
            _ => txt = rest,
        }
    }
    None
}

fn get_u64(d: &Dictionary, key: &str) -> Option<u64> {
    d.get(key)?.as_unsigned_integer()
}

fn port(d: &Dictionary, key: &str) -> Result<u16> {
    get_u64(d, key)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|&p| p != 0)
        .with_context(|| format!("SETUP: no valid {key} in reply"))
}

/// Device id (stable per machine, MAC-like) and name (host name).
fn identity() -> (String, String) {
    let h = Sha512::new()
        .chain_update(b"uxcast device id")
        .chain_update(os::machine_id())
        .finalize();
    let mut id = [h[0], h[1], h[2], h[3], h[4], h[5]];
    id[0] = (id[0] | 0x02) & !0x01; // locally administered, unicast
    let device_id = id
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":");
    let name = os::host_name()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "uxcast".into());
    (device_id, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_id_is_stable_and_local() {
        let (a, _) = identity();
        assert_eq!(a, identity().0);
        assert_eq!(a.len(), 17);
        let first = u8::from_str_radix(&a[..2], 16).unwrap();
        assert_eq!(first & 0x03, 0x02);
    }

    #[test]
    fn txt_records() {
        let txt = b"\x05a=b=c\x00\x03key\x07sf=0x8c";
        assert_eq!(txt_value(txt, "a"), Some("b=c"));
        assert_eq!(txt_value(txt, "sf"), Some("0x8c"));
        assert_eq!(txt_value(txt, "key"), None);
        assert_eq!(txt_value(b"\x09sf=1", "sf"), None);
    }

    /// Knows one key; everything else fails the test.
    struct OnlyKnows([u8; 32]);

    impl Trust for OnlyKnows {
        fn own_key(&self) -> SigningKey {
            SigningKey::from_bytes(&[1; 32])
        }
        fn is_known(&self, key: &[u8; 32]) -> Result<bool> {
            Ok(*key == self.0)
        }
        fn confirm(&mut self, _: &[u8; 32]) -> Result<()> {
            panic!("asked the user")
        }
        fn ask_pin(&mut self) -> Result<String> {
            panic!("asked for a PIN")
        }
        fn remember(&mut self, _: &[u8; 32]) {
            panic!("trusted a key")
        }
        fn warn_guessable(&mut self) {}
    }

    /// Connect to a receiver that claims to have the known key but signs with
    /// `signs_with`.
    fn connect_to_claimed(known: &SigningKey, signs_with: SigningKey) -> Result<()> {
        use std::io::{BufRead, BufReader, Read, Write};
        let public = known.verifying_key().to_bytes();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut stream = BufReader::new(listener.accept().unwrap().0);
            loop {
                let (mut head, mut len) = (String::new(), 0);
                while !head.ends_with("\r\n\r\n") {
                    let start = head.len();
                    if stream.read_line(&mut head).unwrap_or(0) == 0 {
                        return;
                    }
                    if let Some(n) = head[start..].strip_prefix("Content-Length: ") {
                        len = n.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; len];
                stream.read_exact(&mut body).unwrap();
                let reply = match head.split(' ').nth(1).unwrap() {
                    "/pair-setup" => public.to_vec(),
                    "/pair-verify" if body[0] == 1 => {
                        pairing::tests::verify_reply(&signs_with, &body)
                    }
                    _ => Vec::new(),
                };
                let head = format!("RTSP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n", reply.len());
                let reply = [head.as_bytes(), &reply].concat();
                stream.get_mut().write_all(&reply).unwrap();
            }
        });
        let target = Target {
            name: "TV".into(),
            addr,
            by_address: false,
            features: None,
        };
        authenticate(&target, &mut OnlyKnows(public), "0A:1B:2C:3D:4E:5F").map(drop)
    }

    #[test]
    fn a_receiver_must_own_the_key_it_shows() {
        let key = SigningKey::from_bytes(&[2; 32]);
        connect_to_claimed(&key, key.clone()).unwrap();
        let e = connect_to_claimed(&key, SigningKey::from_bytes(&[3; 32])).unwrap_err();
        assert!(e.to_string().contains("signature"), "{e:?}");
    }

    #[test]
    fn stream_reply_parsing() {
        let mut s = Dictionary::new();
        s.insert("type".into(), 96u64.into());
        s.insert("dataPort".into(), 7100u64.into());
        s.insert("controlPort".into(), 0u64.into());
        assert_eq!(port(&s, "dataPort").unwrap(), 7100);
        assert!(port(&s, "controlPort").is_err());
        assert!(port(&s, "eventPort").is_err());
        let bytes = plist::write(s);
        assert_eq!(get_u64(&from_plist(&bytes).unwrap(), "type"), Some(96));
    }
}
