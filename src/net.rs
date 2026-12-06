//! Byte-level HTTP helpers shared by the probe loop and the serving path.

use std::io;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout_at;

use crate::state::Auth;
use crate::util::{base64, find, head_end};

pub const MAX_HEAD: usize = 64 * 1024;

pub async fn connect(addr: std::net::SocketAddr, t: Duration) -> io::Result<TcpStream> {
    let sock = timeout_at(
        tokio::time::Instant::now() + t,
        TcpStream::connect(addr),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect timeout"))??;
    sock.set_nodelay(true).ok();
    Ok(sock)
}

/// Reads until the end of the HTTP header block. Returns everything read so
/// far, including any bytes that belong to the body.
pub async fn read_head(
    stream: &mut TcpStream,
    cap: usize,
    deadline: Instant,
) -> io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 4096];
    loop {
        if head_end(&buf).is_some_and(|end| end > 0) {
            return Ok(buf);
        }
        let n = timeout_at(tokio::time::Instant::from_std(deadline), stream.read(&mut tmp))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "read head timeout"))??;
        if n == 0 {
            if buf.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "upstream closed before response",
                ));
            }
            return Ok(buf);
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > cap {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "response head too large",
            ));
        }
    }
}

/// Reads until `marker` shows up in `buf` (already partially filled) or the
/// deadline passes. Used to inspect a response body without waiting for EOF.
pub async fn read_until_marker(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    marker: &[u8],
    cap: usize,
    deadline: Instant,
) -> io::Result<bool> {
    let mut tmp = [0u8; 4096];
    loop {
        if find(buf, marker).is_some() {
            return Ok(true);
        }
        if buf.len() > cap {
            return Ok(false);
        }
        let n = timeout_at(tokio::time::Instant::from_std(deadline), stream.read(&mut tmp))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "read body timeout"))??;
        if n == 0 {
            return Ok(find(buf, marker).is_some());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

pub fn proxy_auth_value(auth: &Auth) -> String {
    format!(
        "Proxy-Authorization: Basic {}\r\n",
        base64(format!("{}:{}", auth.0, auth.1).as_bytes())
    )
}

/// `CONNECT` request for an upstream proxy.
pub fn connect_request(target: &str, auth: Option<&Auth>) -> Vec<u8> {
    let mut req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(a) = auth {
        req.push_str(&proxy_auth_value(a));
    }
    req.push_str("\r\n");
    req.into_bytes()
}

/// Parses the numeric status code out of a response head.
pub fn status_code(head: &[u8]) -> Option<u16> {
    let line_end = head.iter().position(|&b| b == b'\r' || b == b'\n')?;
    let line = std::str::from_utf8(&head[..line_end]).ok()?;
    let mut parts = line.split_whitespace();
    let _version = parts.next()?;
    parts.next()?.parse().ok()
}

pub fn is_ok_status(code: u16) -> bool {
    (200..300).contains(&code)
}

/// Writes all bytes and flushes, honouring the deadline.
pub async fn write_all(
    stream: &mut TcpStream,
    data: &[u8],
    deadline: Instant,
) -> io::Result<()> {
    timeout_at(tokio::time::Instant::from_std(deadline), async {
        stream.write_all(data).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "write timeout"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_parsing() {
        assert_eq!(status_code(b"HTTP/1.1 200 Connection established\r\n\r\n"), Some(200));
        assert_eq!(status_code(b"HTTP/1.0 407 Auth\r\n"), Some(407));
        assert_eq!(status_code(b"garbage"), None);
    }
}
