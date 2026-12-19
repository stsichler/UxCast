//! RTSP control connection (plain TCP, as AirPlay with legacy pairing uses it).

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{Context, Result, bail};

pub const BINARY_PLIST: &str = "application/x-apple-binary-plist";
pub const OCTET_STREAM: &str = "application/octet-stream";
const USER_AGENT: &str = concat!("UxCast/", env!("CARGO_PKG_VERSION"));
const MAX_BODY: usize = 1 << 20;

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    #[allow(dead_code)] // for later use (Audio-Latency, Connection)
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub struct Rtsp {
    writer: TcpStream,
    reader: BufReader<TcpStream>,
    cseq: u32,
}

impl Rtsp {
    pub fn connect(addr: SocketAddr, timeout: Duration) -> Result<Self> {
        let stream = TcpStream::connect_timeout(&addr, timeout)
            .with_context(|| format!("cannot connect to {addr}"))?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_nodelay(true)?;
        Ok(Self {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
            cseq: 0,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.writer.local_addr()?)
    }

    /// Change how long to wait for sending and for replies.
    pub fn set_timeout(&self, timeout: Duration) -> Result<()> {
        self.writer.set_read_timeout(Some(timeout))?;
        self.writer.set_write_timeout(Some(timeout))?;
        Ok(())
    }

    pub fn peer_addr(&self) -> Result<SocketAddr> {
        Ok(self.writer.peer_addr()?)
    }

    /// Send a request and read the response; fails unless the status is 200.
    pub fn request(
        &mut self,
        method: &str,
        url: &str,
        content_type: Option<&str>,
        body: &[u8],
    ) -> Result<Response> {
        let r = self.send(method, url, content_type, body)?;
        if r.status != 200 {
            bail!(
                "{method} {url}: receiver answered {} {}",
                r.status,
                r.reason
            );
        }
        Ok(r)
    }

    /// Send a request and read the response, whatever its status.
    pub fn send(
        &mut self,
        method: &str,
        url: &str,
        content_type: Option<&str>,
        body: &[u8],
    ) -> Result<Response> {
        self.cseq += 1;
        let mut head = format!(
            "{method} {url} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: {USER_AGENT}\r\n",
            self.cseq
        );
        if let Some(ct) = content_type {
            head += &format!("Content-Type: {ct}\r\n");
        }
        head += &format!("Content-Length: {}\r\n\r\n", body.len());
        let mut msg = head.into_bytes();
        msg.extend_from_slice(body);
        self.writer
            .write_all(&msg)
            .with_context(|| format!("{method} {url}: send failed"))?;
        read_response(&mut self.reader)
            .with_context(|| format!("{method} {url}: no valid response"))
    }
}

fn read_response(r: &mut impl BufRead) -> Result<Response> {
    let mut line = String::new();
    let read_line = |r: &mut dyn BufRead, line: &mut String| -> Result<()> {
        line.clear();
        if r.read_line(line)? == 0 {
            bail!("connection closed");
        }
        Ok(())
    };
    read_line(r, &mut line)?;
    let mut parts = line.trim_end().splitn(3, ' ');
    let (Some(proto), Some(code)) = (parts.next(), parts.next()) else {
        bail!("bad status line {line:?}")
    };
    if !proto.starts_with("RTSP/") && !proto.starts_with("HTTP/") {
        bail!("bad status line {line:?}");
    }
    let status = code
        .parse()
        .with_context(|| format!("bad status line {line:?}"))?;
    let reason = parts.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    loop {
        read_line(r, &mut line)?;
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        let (k, v) = l
            .split_once(':')
            .with_context(|| format!("bad header {l:?}"))?;
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let len = match headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
    {
        Some((_, v)) => v.parse::<usize>().context("bad Content-Length")?,
        None => 0,
    };
    if len > MAX_BODY {
        bail!("response body too large ({len} bytes)");
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body)?;
    Ok(Response {
        status,
        reason,
        headers,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_response_with_body() {
        let raw = b"RTSP/1.0 200 OK\r\nCSeq: 2\r\nContent-Length: 3\r\nAudio-Latency: 0\r\n\r\nabcRTSP/1.0 400 Bad Request\r\n\r\n";
        let mut r = &raw[..];
        let a = read_response(&mut r).unwrap();
        assert_eq!(
            (a.status, a.reason.as_str(), a.body.as_slice()),
            (200, "OK", &b"abc"[..])
        );
        assert_eq!(a.header("audio-latency"), Some("0"));
        let b = read_response(&mut r).unwrap();
        assert_eq!(
            (b.status, b.reason.as_str(), b.body.len()),
            (400, "Bad Request", 0)
        );
        assert!(read_response(&mut r).is_err());
    }

    #[test]
    fn rejects_garbage() {
        assert!(read_response(&mut &b"hello\r\n\r\n"[..]).is_err());
        assert!(
            read_response(&mut &b"RTSP/1.0 200 OK\r\nContent-Length: 9\r\n\r\nabc"[..]).is_err()
        );
    }
}
