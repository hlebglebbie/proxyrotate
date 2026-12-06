//! The local rotating proxy on 127.0.0.1:5059.
//!
//! Every accepted connection is relayed through a live upstream picked
//! round-robin. A dead upstream is detected at connect time, or when it closes
//! before answering; in that case the same client request is replayed on the
//! next proxy, so a dying proxy costs the client nothing. Bytes the client
//! already pipelined are buffered and replayed too.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::net::{self, MAX_HEAD};
use crate::state::{App, Level, ProxyEntry};

/// How long a client may take to send its request head.
const CLIENT_HEAD_TIMEOUT: Duration = Duration::from_secs(20);
/// How long an upstream may take to answer a CONNECT.
const UPSTREAM_HEAD_TIMEOUT: Duration = Duration::from_secs(6);
/// How long a plain request may sit without any upstream response byte before
/// we stop waiting for a decisive answer (long polls simply continue).
const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(8);
/// Upper bound on replayed client bytes when a request is retried elsewhere.
const MAX_REPLAY: usize = 1 << 20;

#[derive(Debug)]
enum AttemptError {
    Connect,
    Head(u16),
    Silent,
}

impl AttemptError {
    fn kind(&self) -> String {
        match self {
            AttemptError::Connect => "connect failed".to_string(),
            AttemptError::Head(code) => format!("CONNECT rejected with {code}"),
            AttemptError::Silent => "upstream silent".to_string(),
        }
    }
}

/// Why one attempt failed, and whether the request can be replayed elsewhere.
struct RelayFail {
    err: AttemptError,
    /// Client bytes already forwarded upstream, safe to replay.
    consumed: Vec<u8>,
    /// Some response bytes already reached the client: no retry possible.
    wrote_client: bool,
    /// Enough replay state was kept to make another attempt.
    replayable: bool,
}

/// Gateway-style statuses that mean "this proxy could not do it", not "the site
/// said so". A 407 means the proxy wants credentials we do not have.
fn proxy_failure(code: u16) -> bool {
    matches!(code, 407 | 502 | 503 | 504)
}

struct Request {
    method: String,
    target: String,
    version: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn is_connect(&self) -> bool {
        self.method.eq_ignore_ascii_case("CONNECT")
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Re-emits the request line and headers for the upstream proxy.
    fn render(&self, absolute_target: Option<&str>, entry: &ProxyEntry) -> Vec<u8> {
        let target = absolute_target.unwrap_or(&self.target);
        let mut out = Vec::with_capacity(512);
        out.extend_from_slice(self.method.as_bytes());
        out.push(b' ');
        out.extend_from_slice(target.as_bytes());
        out.push(b' ');
        out.extend_from_slice(self.version.as_bytes());
        out.extend_from_slice(b"\r\n");
        for (k, v) in &self.headers {
            // Hop-by-hop headers aimed at *our* hop, not the upstream one.
            if k.eq_ignore_ascii_case("proxy-authorization")
                || k.eq_ignore_ascii_case("proxy-connection")
            {
                continue;
            }
            out.extend_from_slice(k.as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(v.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        if let Some(auth) = entry.auth.as_ref() {
            out.extend_from_slice(net::proxy_auth_value(auth).as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        out
    }
}

fn parse_request(head: &[u8]) -> Option<Request> {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split('\n').map(|l| l.trim_end_matches('\r'));
    let line = lines.next()?;
    let mut parts = line.split(' ').filter(|p| !p.is_empty());
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let version = parts.next().unwrap_or("HTTP/1.1").to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Some(Request {
        method,
        target,
        version,
        headers,
    })
}

fn plain_response(code: u16, reason: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nProxy-Agent: proxyrotator/{}\r\n\r\n{body}",
        body.len(),
        env!("CARGO_PKG_VERSION")
    )
    .into_bytes()
}

pub async fn run(app: Arc<App>) -> anyhow::Result<()> {
    let listener = TcpListener::bind(app.cfg.listen).await?;
    app.log(
        Level::Good,
        format!(
            "rotating proxy listening on http://{}  (round-robin upstreams, {} retries)",
            app.cfg.listen, app.cfg.retries
        ),
    );
    loop {
        match listener.accept().await {
            Ok((sock, peer)) => {
                sock.set_nodelay(true).ok();
                let app = app.clone();
                tokio::spawn(async move {
                    app.stats.active.fetch_add(1, Ordering::Relaxed);
                    let _ = serve(&app, sock, peer).await;
                    app.stats.active.fetch_sub(1, Ordering::Relaxed);
                });
            }
            Err(e) => {
                app.log(Level::Err, format!("accept failed: {e}"));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

async fn serve(app: &Arc<App>, mut client: TcpStream, peer: SocketAddr) -> std::io::Result<()> {
    let buf = net::read_head(&mut client, MAX_HEAD, Instant::now() + CLIENT_HEAD_TIMEOUT).await?;
    let head_len = crate::util::head_end(&buf).unwrap_or(buf.len());

    let req = match parse_request(&buf[..head_len]) {
        Some(r) => r,
        None => {
            client
                .write_all(&plain_response(400, "Bad Request", "malformed request\n"))
                .await?;
            return Ok(());
        }
    };
    app.stats.requests.fetch_add(1, Ordering::Relaxed);

    // Bytes the client already pipelined behind the head: a TLS ClientHello for
    // CONNECT, or the beginning of a request body.
    let mut early = buf[head_len..].to_vec();

    // A proxy upstream needs absolute-form targets for plain requests.
    let absolute_target = if req.is_connect() || req.target.starts_with("http") {
        None
    } else {
        req.header("host")
            .map(|h| format!("http://{h}{}", req.target))
    };

    let mut tried: Vec<SocketAddr> = Vec::with_capacity(app.cfg.retries);
    let mut last_err: Option<AttemptError> = None;
    let mut attempts = 0usize;
    // One slow, dead upstream must not keep the client waiting indefinitely.
    let request_deadline =
        Instant::now() + Duration::from_secs(app.cfg.request_deadline_secs.max(1));

    while attempts < app.cfg.retries {
        let left = request_deadline.saturating_duration_since(Instant::now());
        if left < Duration::from_millis(200) {
            break;
        }
        let Some(entry) = app.pick(&tried, req.is_connect()) else {
            break;
        };
        tried.push(entry.addr);
        attempts += 1;
        entry.note_use();

        match try_upstream(
            app,
            &mut client,
            &req,
            absolute_target.as_deref(),
            &entry,
            &early,
            left,
        )
        .await
        {
            Ok((up, down)) => {
                entry.mark_relay_ok();
                app.stats.relayed_ok.fetch_add(1, Ordering::Relaxed);
                app.stats.bytes_up.fetch_add(up, Ordering::Relaxed);
                app.stats.bytes_down.fetch_add(down, Ordering::Relaxed);
                return Ok(());
            }
            Err(f) => {
                let just_died = entry.mark_fail(app.cfg.dead_after_fails);
                if just_died.is_some() {
                    app.mark_dirty();
                    app.log(
                        Level::Warn,
                        format!(
                            "proxy evicted on live traffic: {} ({})",
                            entry.addr,
                            f.err.kind()
                        ),
                    );
                }
                last_err = Some(f.err);
                if f.wrote_client {
                    // The client already has part of the response; all we can do
                    // is let the broken connection close.
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "upstream died mid-response",
                    ));
                }
                if !f.replayable {
                    break;
                }
                // Replay whatever the client already sent to the next proxy.
                early.extend_from_slice(&f.consumed);
            }
        }
    }

    app.stats.relayed_fail.fetch_add(1, Ordering::Relaxed);
    if attempts == 0 {
        let (reason, body) = if app.total_count() == 0 {
            (
                "warming up",
                "no proxies loaded yet — fetching and verifying the public lists, retry in a few seconds\n",
            )
        } else if app.alive_count() == 0 {
            (
                "no live upstream",
                "no verified live upstream right now — every proxy failed its health check; the rotator keeps re-checking in the background\n",
            )
        } else {
            (
                "no suitable upstream",
                "live upstreams exist but none can tunnel HTTPS; https requests need a CONNECT-capable proxy\n",
            )
        };
        app.log(
            Level::Warn,
            format!(
                "{peer}: {reason} ({} alive / {} tracked)",
                app.alive_count(),
                app.total_count()
            ),
        );
        client
            .write_all(&plain_response(503, "Service Unavailable", body))
            .await?;
        return Ok(());
    }
    let body = format!(
        "all {} upstream proxies failed for {} {}\n",
        attempts, req.method, req.target
    );
    client
        .write_all(&plain_response(502, "Bad Gateway", &body))
        .await?;
    Err(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        format!(
            "{} {} -> {}",
            req.method,
            req.target,
            last_err
                .as_ref()
                .map(|e| e.kind())
                .unwrap_or_else(|| "no proxy".to_string())
        ),
    ))
}

/// Runs the request through one upstream.
///
/// `Ok((up, down))` means the client was fully served. `Err((error, consumed))`
/// means the upstream failed; `consumed` holds client bytes already forwarded to
/// it, so the caller can replay them on the next attempt.
async fn try_upstream(
    app: &Arc<App>,
    client: &mut TcpStream,
    req: &Request,
    absolute_target: Option<&str>,
    entry: &ProxyEntry,
    early: &[u8],
    budget: Duration,
) -> Result<(u64, u64), RelayFail> {
    let connect_timeout = app.cfg.connect_timeout().min(budget);
    let mut up = net::connect(entry.addr, connect_timeout)
        .await
        .map_err(|_| fail(AttemptError::Connect))?;
    let head = req.render(absolute_target, entry);
    let deadline = Instant::now() + UPSTREAM_HEAD_TIMEOUT.min(budget);

    if req.is_connect() {
        net::write_all(&mut up, &head, deadline)
            .await
            .map_err(|_| fail(AttemptError::Connect))?;
        let resp = net::read_head(&mut up, MAX_HEAD, deadline)
            .await
            .map_err(|_| fail(AttemptError::Silent))?;
        let code = net::status_code(&resp).ok_or_else(|| fail(AttemptError::Silent))?;
        if !net::is_ok_status(code) {
            return Err(fail(AttemptError::Head(code)));
        }
        // Tunnel established: pass the proxy's answer and then the ClientHello.
        client
            .write_all(&resp)
            .await
            .map_err(|_| fail(AttemptError::Silent))?;
        client.flush().await.ok();
        // The client already received "200 Connection established", so a tunnel
        // that dies now can no longer be transparently retried.
        return relay(client, &mut up, early, None).await.map_err(|mut f| {
            f.wrote_client = true;
            f.replayable = false;
            f
        });
    }

    // Plain HTTP: stream the request while waiting for the first reply byte, so
    // uploads never stall and a silent upstream can still be failed over.
    net::write_all(&mut up, &head, deadline)
        .await
        .map_err(|_| fail(AttemptError::Connect))?;
    relay(client, &mut up, early, Some(FIRST_BYTE_TIMEOUT.min(budget))).await
}

fn fail(err: AttemptError) -> RelayFail {
    RelayFail {
        err,
        consumed: Vec::new(),
        wrote_client: false,
        replayable: true,
    }
}

/// Full-duplex relay. With `peek_first` set, nothing is written to the client
/// until the upstream produces its first byte; client bytes are buffered so a
/// failed attempt can be replayed on another proxy.
async fn relay(
    client: &mut TcpStream,
    up: &mut TcpStream,
    early: &[u8],
    peek_first: Option<Duration>,
) -> Result<(u64, u64), RelayFail> {
    let (mut cr, mut cw) = tokio::io::split(client);
    let (mut ur, mut uw) = tokio::io::split(up);

    let mut up_bytes = 0u64;
    let mut down_bytes = 0u64;
    let mut cbuf = vec![0u8; 16 * 1024];
    let mut ubuf = vec![0u8; 16 * 1024];
    let mut client_open = true;
    let mut upstream_open = true;
    // Replay state: everything the client handed us while nothing had been sent
    // back yet. Bounded by MAX_REPLAY.
    let mut consumed: Vec<u8> = Vec::new();
    let mut replayable = true;

    if !early.is_empty() {
        if early.len() > MAX_REPLAY {
            replayable = false;
        } else {
            consumed.extend_from_slice(early);
        }
        uw.write_all(early)
            .await
            .map_err(|_| fail(AttemptError::Silent))?;
        up_bytes += early.len() as u64;
    }

    if let Some(t) = peek_first {
        // Buffer the response head before touching the client: a proxy that
        // cannot reach the target answers 407/502/503/504, and then the whole
        // request can still be retried on another proxy.
        let deadline = tokio::time::Instant::now() + t;
        let mut prefix: Vec<u8> = Vec::new();
        loop {
            if let Some(end) = crate::util::head_end(&prefix) {
                if let Some(code) = crate::net::status_code(&prefix[..end]) {
                    if crate::net::is_ok_status(code) || !proxy_failure(code) {
                        break;
                    }
                    return Err(RelayFail {
                        err: AttemptError::Head(code),
                        consumed,
                        wrote_client: false,
                        replayable,
                    });
                }
                break;
            }
            tokio::select! {
                biased;
                r = ur.read(&mut ubuf) => {
                    let n = r.map_err(|_| fail(AttemptError::Silent))?;
                    if n == 0 {
                        if prefix.is_empty() {
                            // Nothing reached the client yet: safe to retry.
                            return Err(RelayFail {
                                err: AttemptError::Silent,
                                consumed,
                                wrote_client: false,
                                replayable,
                            });
                        }
                        break;
                    }
                    prefix.extend_from_slice(&ubuf[..n]);
                    if prefix.len() > MAX_HEAD {
                        break;
                    }
                }
                r = cr.read(&mut cbuf), if client_open => {
                    let n = r.map_err(|_| fail(AttemptError::Silent))?;
                    if n == 0 {
                        client_open = false;
                        uw.shutdown().await.ok();
                    } else {
                        if replayable {
                            if consumed.len() + n <= MAX_REPLAY {
                                consumed.extend_from_slice(&cbuf[..n]);
                            } else {
                                replayable = false;
                                consumed = Vec::new();
                            }
                        }
                        uw.write_all(&cbuf[..n])
                            .await
                            .map_err(|_| fail(AttemptError::Silent))?;
                        up_bytes += n as u64;
                    }
                }
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
        if !prefix.is_empty() {
            cw.write_all(&prefix)
                .await
                .map_err(|_| lost(down_bytes))?;
            down_bytes += prefix.len() as u64;
        }
    }

    while client_open || upstream_open {
        if down_bytes == 0 && replayable && consumed.len() > MAX_REPLAY {
            replayable = false;
            consumed = Vec::new();
        }
        tokio::select! {
            biased;
            r = ur.read(&mut ubuf), if upstream_open => {
                match r {
                    Ok(0) | Err(_) => {
                        upstream_open = false;
                        cw.shutdown().await.ok();
                    }
                    Ok(n) => {
                        cw.write_all(&ubuf[..n])
                            .await
                            .map_err(|_| lost(down_bytes))?;
                        down_bytes += n as u64;
                    }
                }
            }
            r = cr.read(&mut cbuf), if client_open => {
                match r {
                    Ok(0) | Err(_) => {
                        client_open = false;
                        uw.shutdown().await.ok();
                    }
                    Ok(n) => {
                        if down_bytes == 0 && replayable {
                            if consumed.len() + n <= MAX_REPLAY {
                                consumed.extend_from_slice(&cbuf[..n]);
                            } else {
                                replayable = false;
                                consumed = Vec::new();
                            }
                        }
                        uw.write_all(&cbuf[..n])
                            .await
                            .map_err(|_| lost(down_bytes))?;
                        up_bytes += n as u64;
                    }
                }
            }
        }
    }
    Ok((up_bytes, down_bytes))
}

/// Failure after the relay started: report whether the client already got data so
/// the caller knows a retry is impossible.
fn lost(down_bytes: u64) -> RelayFail {
    RelayFail {
        err: AttemptError::Silent,
        consumed: Vec::new(),
        wrote_client: down_bytes > 0,
        replayable: false,
    }
}
