//! Continuous health probing.
//!
//! Two independent loops keep the pool honest:
//!   * `fast_sweep`  — re-probes alive proxies every `alive_check_secs`, so a
//!     proxy that dies is out of rotation within seconds;
//!   * `inventory_sweep` — walks the never-tested and long-dead proxies to grow
//!     the pool.
//!
//! A probe is three-tiered because free lists are full of proxies that only
//! speak plain HTTP: CONNECT+request end-to-end, CONNECT handshake, and finally
//! a plain absolute-form request. Proxies that fail the CONNECT tiers are still
//! usable for `http://` traffic and are marked as such.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::net::{self, MAX_HEAD};
use crate::state::{App, Level, ProxyEntry, Status};

/// What a successful probe looks like. A body marker defeats proxies that serve
/// their own canned `204`/`404` page to look healthy.
#[derive(Clone, Copy)]
enum Expect {
    Status(u16),
    Body(&'static str),
}

/// Cheap check: the upstream completes an HTTPS tunnel handshake.
const TUNNEL_TARGETS: &[(&str, u16)] = &[("www.gstatic.com", 443), ("www.cloudflare.com", 443)];

/// Plain forward proxy without CONNECT (no tunnel support at all).
const PLAIN_TARGETS: &[(&str, &str, Expect)] = &[
    (
        "detectportal.firefox.com",
        "/success.txt",
        Expect::Body("success"),
    ),
    ("www.gstatic.com", "/generate_204", Expect::Status(204)),
];

const MIN_SLICE: Duration = Duration::from_millis(350);

pub struct ProbeResult {
    pub latency_ms: u32,
    /// True when the proxy can tunnel (CONNECT), i.e. works for https.
    pub connects: bool,
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// Does a response head+body satisfy the expectation?
async fn satisfied(
    stream: &mut tokio::net::TcpStream,
    resp: &mut Vec<u8>,
    expect: Expect,
    deadline: Instant,
) -> bool {
    let Some(code) = net::status_code(resp) else {
        return false;
    };
    match expect {
        Expect::Status(want) => code == want,
        Expect::Body(marker) => {
            if !net::is_ok_status(code) {
                return false;
            }
            let marker = marker.as_bytes();
            net::read_until_marker(stream, resp, marker, 16 * 1024, deadline)
                .await
                .unwrap_or(false)
        }
    }
}

/// Cached rustls config with the real webpki roots, so a tunnelled handshake is
/// verified exactly like a browser would verify it.
fn tls_config() -> Option<std::sync::Arc<rustls::ClientConfig>> {
    static CONFIG: std::sync::OnceLock<Option<std::sync::Arc<rustls::ClientConfig>>> =
        std::sync::OnceLock::new();
    CONFIG
        .get_or_init(|| {
            // ring (not aws-lc) keeps the build cmake-free; see main().
            #[allow(deprecated)]
            let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let cfg = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .ok()?
                .with_root_certificates(roots)
                .with_no_client_auth();
            Some(std::sync::Arc::new(cfg))
        })
        .clone()
}

/// Drives a real TLS handshake through the tunnel (SNI + certificate check).
/// Returns the handshake time, or None when the upstream is not a usable TLS
/// path: a proxy that answers `200` and then hijacks or drops the stream, or one
/// that terminates TLS with its own certificate, is rejected here.
async fn verified_tls_handshake(
    stream: &mut tokio::net::TcpStream,
    host: &str,
    deadline: Instant,
) -> Option<u32> {
    let t0 = Instant::now();
    let name = rustls::pki_types::ServerName::try_from(host.to_string()).ok()?;
    let mut conn = rustls::ClientConnection::new(tls_config()?, name).ok()?;

    let mut out = Vec::with_capacity(2048);
    conn.write_tls(&mut out).ok()?;
    net::write_all(stream, &out, deadline).await.ok()?;

    let mut buf = vec![0u8; 16 * 1024];
    while conn.is_handshaking() {
        let left = remaining(deadline);
        if left < MIN_SLICE {
            return None;
        }
        let n = tokio::time::timeout(left, tokio::io::AsyncReadExt::read(stream, &mut buf))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        let mut cursor = &buf[..n];
        conn.read_tls(&mut cursor).ok()?;
        // Certificate verification happens here; MITM boxes fail at this point.
        conn.process_new_packets().ok()?;
        let mut pending = Vec::new();
        conn.write_tls(&mut pending).ok()?;
        if !pending.is_empty() {
            net::write_all(stream, &pending, deadline).await.ok()?;
        }
    }
    Some(t0.elapsed().as_millis().max(1) as u32)
}

/// CONNECT handshake plus a verified TLS handshake through the tunnel.
async fn try_tunnel(entry: &ProxyEntry, host: &str, port: u16, budget: Duration) -> Option<u32> {
    let t0 = Instant::now();
    let deadline = t0 + budget;
    let mut s = net::connect(entry.addr, budget).await.ok()?;
    let target = format!("{host}:{port}");
    let req = net::connect_request(&target, entry.auth.as_ref());
    net::write_all(&mut s, &req, deadline).await.ok()?;
    let head = net::read_head(&mut s, MAX_HEAD, deadline).await.ok()?;
    if !net::is_ok_status(net::status_code(&head)?) {
        return None;
    }
    if port != 443 {
        return Some(t0.elapsed().as_millis().max(1) as u32);
    }
    verified_tls_handshake(&mut s, host, deadline)
        .await
        .map(|_| t0.elapsed().as_millis().max(1) as u32)
}

async fn try_plain(
    entry: &ProxyEntry,
    host: &str,
    path: &str,
    expect: Expect,
    budget: Duration,
) -> Option<u32> {
    let t0 = Instant::now();
    let deadline = t0 + budget;
    let mut s = net::connect(entry.addr, budget).await.ok()?;
    let mut req = format!(
        "GET http://{host}{path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: proxyrotator\r\nAccept: */*\r\nConnection: close\r\n"
    );
    if let Some(a) = entry.auth.as_ref() {
        req.push_str(&net::proxy_auth_value(a));
    }
    req.push_str("\r\n");
    net::write_all(&mut s, req.as_bytes(), deadline).await.ok()?;
    let mut resp = net::read_head(&mut s, MAX_HEAD, deadline).await.ok()?;
    satisfied(&mut s, &mut resp, expect, deadline)
        .await
        .then(|| t0.elapsed().as_millis().max(1) as u32)
}

/// Probes one proxy inside a single shared time budget.
///
/// Tier 1 (what https traffic needs): CONNECT plus a real, certificate-verified
/// TLS handshake through the tunnel. Tier 2: a plain absolute-form request with
/// a body marker, for proxies that cannot tunnel at all.
pub async fn probe(entry: &ProxyEntry, app: &App) -> Option<ProbeResult> {
    let budget = app.cfg.probe_timeout();
    let deadline = Instant::now() + budget;
    let slice = budget / 2;

    for (host, port) in TUNNEL_TARGETS {
        let left = remaining(deadline).min(slice).max(MIN_SLICE);
        if let Some(ms) = try_tunnel(entry, host, *port, left).await {
            return Some(ProbeResult {
                latency_ms: ms,
                connects: true,
            });
        }
    }

    // Tier 2 gets a floor of its own so a half-slow proxy is not lost to the
    // budget consumed above.
    for (host, path, expect) in PLAIN_TARGETS {
        let left = remaining(deadline).max(slice / 2);
        if let Some(ms) = try_plain(entry, host, path, *expect, left).await {
            return Some(ProbeResult {
                latency_ms: ms,
                connects: false,
            });
        }
    }
    None
}

fn record(app: &App, entry: &ProxyEntry, result: Option<ProbeResult>) {
    match result {
        Some(r) => {
            app.stats.probes_ok.fetch_add(1, Ordering::Relaxed);
            if let Some(prev) = entry.mark_ok(r.latency_ms, r.connects) {
                app.mark_dirty();
                let cap = if r.connects { "https" } else { "http-only" };
                let msg = match prev {
                    Status::Untested => format!(
                        "proxy alive: {} ({} ms, {cap}, {})",
                        entry.addr, r.latency_ms, entry.source
                    ),
                    Status::Dead => format!(
                        "proxy revived: {} ({} ms, {cap})",
                        entry.addr, r.latency_ms
                    ),
                    Status::Alive => return,
                };
                app.log(Level::Good, msg);
            }
        }
        None => {
            app.stats.probes_fail.fetch_add(1, Ordering::Relaxed);
            // Two strikes before evicting a working proxy: one blip on our own
            // uplink must not wipe the pool. Unverified proxies go at once.
            let transition = if entry.status() == Status::Alive {
                entry.mark_fail(2)
            } else {
                entry.mark_dead()
            };
            if transition.is_some() {
                app.mark_dirty();
                if transition == Some(Status::Alive) {
                    app.log(
                        Level::Warn,
                        format!("proxy dropped: {} (failed every check)", entry.addr),
                    );
                }
            }
        }
    }
}

async fn probe_batch(
    app: &Arc<App>,
    batch: Vec<Arc<ProxyEntry>>,
    concurrency: usize,
) -> (usize, usize) {
    if batch.is_empty() {
        return (0, 0);
    }
    let sem = Arc::new(Semaphore::new(concurrency.max(1)));
    let mut set: JoinSet<(Arc<ProxyEntry>, Option<ProbeResult>)> = JoinSet::new();
    for entry in batch {
        let permit = sem.clone().acquire_owned().await;
        let Ok(permit) = permit else { break };
        let app2 = app.clone();
        set.spawn(async move {
            let _permit = permit;
            let res = probe(&entry, &app2).await;
            (entry, res)
        });
    }
    let (mut ok, mut bad) = (0usize, 0usize);
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((entry, result)) => {
                if result.is_some() {
                    ok += 1;
                } else {
                    bad += 1;
                }
                record(app, &entry, result);
            }
            Err(e) => app.log(Level::Err, format!("probe task failed: {e}")),
        }
    }
    (ok, bad)
}

/// Re-checks alive proxies whose last verification is stale.
pub async fn fast_sweep(app: Arc<App>) {
    let batch = app.health_candidates(256);
    if batch.is_empty() {
        tokio::time::sleep(Duration::from_millis(200)).await;
        return;
    }
    let t0 = Instant::now();
    let n = batch.len();
    let (ok, bad) = probe_batch(&app, batch, app.cfg.probe_concurrency.min(192)).await;
    app.rebuild();
    let note = format!(
        "health {ok}/{n} ok in {:.1}s · {} alive ({} https)",
        t0.elapsed().as_secs_f32(),
        app.alive_count(),
        app.alive_connect_count()
    );
    if app.cfg.headless && bad > 0 {
        app.log(Level::Info, note.clone());
    }
    app.set_health_note(note);
    tokio::time::sleep(Duration::from_millis(200)).await;
}

/// Probes never-tested proxies and retries long-dead ones.
pub async fn inventory_sweep(app: Arc<App>) {
    let batch = app.inventory_candidates(app.cfg.probe_batch);
    if batch.is_empty() {
        app.set_sweep_note(format!("inventory complete · {} tracked", app.total_count()));
        tokio::time::sleep(Duration::from_secs(1)).await;
        return;
    }
    let t0 = Instant::now();
    let n = batch.len();
    let (ok, bad) = probe_batch(&app, batch, app.cfg.probe_concurrency).await;
    app.rebuild();
    let note = format!(
        "inventory {ok} alive / {bad} dead of {n} in {:.1}s · {} alive / {} tracked",
        t0.elapsed().as_secs_f32(),
        app.alive_count(),
        app.total_count()
    );
    if app.cfg.headless {
        app.log(Level::Info, note.clone());
    }
    app.set_sweep_note(note);
    tokio::time::sleep(Duration::from_millis(300)).await;
}

/// Re-probes every known proxy once (TUI `t` key).
pub async fn retest_all(app: Arc<App>) {
    let snap = app.snapshot();
    app.log(
        Level::Info,
        format!("re-probing all {} known proxies", snap.len()),
    );
    let (ok, bad) = probe_batch(
        &app,
        snap.iter().cloned().collect(),
        app.cfg.probe_concurrency,
    )
    .await;
    app.log(
        Level::Good,
        format!("re-probe finished: {ok} ok, {bad} dead"),
    );
    app.rebuild();
}
