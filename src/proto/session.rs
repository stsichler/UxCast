//! A session with a receiver: connect, pair, SETUP, streams, RECORD, TEARDOWN.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use plist::{Dictionary, Value};
use sha2::{Digest, Sha512};

use super::pairing;
use super::random;
use super::rtsp::{BINARY_PLIST, Rtsp};
use super::timing::TimingServer;
use crate::media::alac;

/// Connecting and waiting for a reply; UxPlay answers within milliseconds.
const TIMEOUT: Duration = Duration::from_secs(5);
/// Waiting for the TEARDOWN reply after an error.
const ABORT_TIMEOUT: Duration = Duration::from_secs(1);
/// Stream types in SETUP.
const STREAM_MIRROR: u64 = 110;
const STREAM_AUDIO: u64 = 96;
/// Audio compression type ALAC, and its `audioFormat` bit (44100/16/2).
const CT_ALAC: u64 = 2;
const AUDIO_FORMAT_ALAC_44100_16_2: u64 = 0x40000;

/// Where to connect.
pub struct Target {
    pub name: String,
    pub addr: SocketAddr,
    /// Receiver's Ed25519 key from mDNS (TXT `pk`); checked when pairing.
    pub public_key: Option<[u8; 32]>,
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
    /// Connect, pair and send the first SETUP (keys and timing).
    pub fn connect(target: &Target) -> Result<Self> {
        let mut rtsp = Rtsp::connect(target.addr, TIMEOUT)?;
        let paired = pairing::pair(&mut rtsp, target.public_key.as_ref())?;
        let local = rtsp.local_addr()?.ip();
        let timing = TimingServer::start(local)?;
        let aes_iv: [u8; 16] = random();
        let host = match local {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("[{ip}]"),
        };
        let url = format!("rtsp://{host}/{}", u64::from_be_bytes(random()));

        let (device_id, name) = identity();
        let mut d = Dictionary::new();
        d.insert("eiv".into(), Value::Data(aes_iv.to_vec()));
        d.insert("deviceID".into(), device_id.into());
        d.insert("name".into(), name.into());
        d.insert("model".into(), "UxCast".into());
        d.insert("sourceVersion".into(), env!("CARGO_PKG_VERSION").into());
        d.insert("timingProtocol".into(), "NTP".into());
        d.insert("timingPort".into(), u64::from(timing.port()).into());
        let r = rtsp.request("SETUP", &url, Some(BINARY_PLIST), &to_plist(d)?)?;
        let reply = from_plist(&r.body)?;
        if get_u64(&reply, "timingPort").is_none() {
            bail!("SETUP: receiver did not accept the session (no timing port in reply)");
        }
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
    /// port for the receiver's resend requests.
    pub fn setup_audio(&mut self, control_port: u16) -> Result<AudioSetup> {
        let mut s = Dictionary::new();
        s.insert("type".into(), STREAM_AUDIO.into());
        s.insert("ct".into(), CT_ALAC.into());
        s.insert("spf".into(), (alac::FRAME_SAMPLES as u64).into());
        s.insert("audioFormat".into(), AUDIO_FORMAT_ALAC_44100_16_2.into());
        s.insert("controlPort".into(), u64::from(control_port).into());
        s.insert("isMedia".into(), true.into());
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
        let r = self
            .rtsp
            .request("SETUP", &self.url, Some(BINARY_PLIST), &to_plist(d)?)?;
        let reply = from_plist(&r.body)?;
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

    /// Heartbeat; the receiver expects one every two seconds.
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

fn to_plist(d: Dictionary) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &Value::Dictionary(d))?;
    Ok(out)
}

fn from_plist(body: &[u8]) -> Result<Dictionary> {
    let v: Value = plist::from_bytes(body).context("SETUP: reply is not a plist")?;
    v.into_dictionary()
        .context("SETUP: reply is not a dictionary")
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
    let machine_id = std::fs::read("/etc/machine-id").unwrap_or_default();
    let h = Sha512::new()
        .chain_update(b"uxcast device id")
        .chain_update(&machine_id)
        .finalize();
    let mut id = [h[0], h[1], h[2], h[3], h[4], h[5]];
    id[0] = (id[0] | 0x02) & !0x01; // locally administered, unicast
    let device_id = id
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":");
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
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
    fn stream_reply_parsing() {
        let mut s = Dictionary::new();
        s.insert("type".into(), 96u64.into());
        s.insert("dataPort".into(), 7100u64.into());
        s.insert("controlPort".into(), 0u64.into());
        assert_eq!(port(&s, "dataPort").unwrap(), 7100);
        assert!(port(&s, "controlPort").is_err());
        assert!(port(&s, "eventPort").is_err());
        let bytes = to_plist(s).unwrap();
        assert_eq!(get_u64(&from_plist(&bytes).unwrap(), "type"), Some(96));
    }
}
