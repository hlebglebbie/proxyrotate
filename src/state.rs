//! Shared runtime state: the proxy pool, live statistics and the log ring.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering::*};
use std::sync::{Arc, Mutex, RwLock};

use arc_swap::ArcSwap;

use crate::config::Config;
use crate::util::now_ms;

pub type Auth = Arc<(String, String)>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Untested = 0,
    Alive = 1,
    Dead = 2,
}

impl Status {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Status::Alive,
            2 => Status::Dead,
            _ => Status::Untested,
        }
    }
    /// Sort rank for the UI: alive first, then untested, then dead.
    pub fn rank(self) -> u8 {
        match self {
            Status::Alive => 0,
            Status::Untested => 1,
            Status::Dead => 2,
        }
    }
}

/// One upstream proxy. All mutable fields are atomics so the hot serving path
/// never has to take a lock.
pub struct ProxyEntry {
    pub addr: SocketAddr,
    pub auth: Option<Auth>,
    pub source: &'static str,
    status: AtomicU8,
    pub latency_ms: AtomicU32,
    pub ok: AtomicU32,
    pub fail: AtomicU32,
    streak_fail: AtomicU32,
    pub last_check_ms: AtomicU64,
    pub last_used_ms: AtomicU64,
    /// Proven to support CONNECT, i.e. usable for https:// traffic.
    connects: AtomicBool,
}

impl ProxyEntry {
    fn new(addr: SocketAddr, auth: Option<Auth>, source: &'static str) -> Self {
        Self {
            addr,
            auth,
            source,
            status: AtomicU8::new(Status::Untested as u8),
            latency_ms: AtomicU32::new(0),
            ok: AtomicU32::new(0),
            fail: AtomicU32::new(0),
            streak_fail: AtomicU32::new(0),
            last_check_ms: AtomicU64::new(0),
            last_used_ms: AtomicU64::new(0),
            connects: AtomicBool::new(false),
        }
    }

    pub fn status(&self) -> Status {
        Status::from_u8(self.status.load(Relaxed))
    }

    pub fn is_alive(&self) -> bool {
        self.status.load(Relaxed) == Status::Alive as u8
    }

    pub fn latency(&self) -> u32 {
        self.latency_ms.load(Relaxed)
    }

    pub fn connect_capable(&self) -> bool {
        self.connects.load(Relaxed)
    }

    /// Successful probe or successful relay. Returns `Some(previous)` on a
    /// status transition so callers can log it.
    pub fn mark_ok(&self, latency_ms: u32, connects: bool) -> Option<Status> {
        self.latency_ms.store(latency_ms.max(1), Relaxed);
        // Capability is sticky: a proxy that once tunnelled is worth retrying
        // for https even if a single probe fell back to plain HTTP.
        if connects {
            self.connects.store(true, Relaxed);
        }
        self.ok.fetch_add(1, Relaxed);
        self.streak_fail.store(0, Relaxed);
        self.last_check_ms.store(now_ms(), Relaxed);
        let prev = self.status.swap(Status::Alive as u8, Relaxed);
        let prev = Status::from_u8(prev);
        (prev != Status::Alive).then_some(prev)
    }

    /// Successful relay through this proxy: it is proven working, so refresh
    /// its freshness without disturbing the measured probe latency.
    pub fn mark_relay_ok(&self) {
        self.ok.fetch_add(1, Relaxed);
        self.streak_fail.store(0, Relaxed);
        self.last_check_ms.store(now_ms(), Relaxed);
    }

    pub fn mark_fail(&self, dead_after: u32) -> Option<Status> {        self.fail.fetch_add(1, Relaxed);
        let streak = self.streak_fail.fetch_add(1, Relaxed) + 1;
        self.last_check_ms.store(now_ms(), Relaxed);
        if streak >= dead_after.max(1) {
            let prev = self.status.swap(Status::Dead as u8, Relaxed);
            let prev = Status::from_u8(prev);
            return (prev != Status::Dead).then_some(prev);
        }
        None
    }

    /// Probe finished without a verdict (timeout on a dead proxy).
    pub fn mark_dead(&self) -> Option<Status> {
        self.fail.fetch_add(1, Relaxed);
        self.last_check_ms.store(now_ms(), Relaxed);
        let prev = self.status.swap(Status::Dead as u8, Relaxed);
        let prev = Status::from_u8(prev);
        (prev != Status::Dead).then_some(prev)
    }

    pub fn note_use(&self) {
        self.last_used_ms.store(now_ms(), Relaxed);
    }
}

/// Structural index of every known proxy.
#[derive(Default)]
struct Pool {
    entries: Vec<Arc<ProxyEntry>>,
    index: HashMap<SocketAddr, usize>,
}

#[derive(Default)]
pub struct Stats {
    pub requests: AtomicU64,
    pub relayed_ok: AtomicU64,
    pub relayed_fail: AtomicU64,
    pub active: AtomicU64,
    pub bytes_up: AtomicU64,
    pub bytes_down: AtomicU64,
    pub probes_ok: AtomicU64,
    pub probes_fail: AtomicU64,
    pub fetches: AtomicU64,
}

#[derive(Clone)]
pub struct LogLine {
    pub ts_ms: u64,
    pub level: Level,
    pub msg: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Good,
    Warn,
    Err,
}

const LOG_CAP: usize = 500;

pub struct App {
    pub cfg: Config,
    pool: RwLock<Pool>,
    /// Every proxy, refreshed by the maintenance task (lock-free reads for UI).
    snapshot: ArcSwap<Vec<Arc<ProxyEntry>>>,
    /// Only the alive ones, the round-robin source for the serving path.
    alive: ArcSwap<Vec<Arc<ProxyEntry>>>,
    /// Alive *and* CONNECT-capable: used for https requests.
    alive_connect: ArcSwap<Vec<Arc<ProxyEntry>>>,
    cursor: AtomicU64,
    pub stats: Stats,
    logs: Mutex<VecDeque<LogLine>>,
    dirty: AtomicBool,
    pub last_fetch_ms: AtomicU64,
    pub fetch_note: Mutex<String>,
    pub sweep_note: Mutex<String>,
    pub health_note: Mutex<String>,
    pub paused: AtomicBool,
}

impl App {
    pub fn new(cfg: Config) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            pool: RwLock::new(Pool::default()),
            snapshot: ArcSwap::from_pointee(Vec::new()),
            alive: ArcSwap::from_pointee(Vec::new()),
            alive_connect: ArcSwap::from_pointee(Vec::new()),
            cursor: AtomicU64::new(0),
            stats: Stats::default(),
            logs: Mutex::new(VecDeque::with_capacity(LOG_CAP)),
            dirty: AtomicBool::new(true),
            last_fetch_ms: AtomicU64::new(0),
            fetch_note: Mutex::new("not fetched yet".into()),
            sweep_note: Mutex::new("waiting for proxies".into()),
            health_note: Mutex::new("health pending".into()),
            paused: AtomicBool::new(false),
        })
    }

    pub fn log(&self, level: Level, msg: impl Into<String>) {
        let msg = msg.into();
        if self.cfg.headless {
            let ts = now_ms();
            let tag = match level {
                Level::Info => "INFO",
                Level::Good => " OK ",
                Level::Warn => "WARN",
                Level::Err => "ERR ",
            };
            let secs = ts / 1000 % 86_400;
            println!(
                "[{:02}:{:02}:{:02}] {tag} {msg}",
                secs / 3600,
                secs / 60 % 60,
                secs % 60
            );
        }
        let mut logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        if logs.len() >= LOG_CAP {
            logs.pop_front();
        }
        logs.push_back(LogLine {
            ts_ms: now_ms(),
            level,
            msg,
        });
    }

    pub fn logs(&self) -> Vec<LogLine> {
        self.logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    pub fn snapshot(&self) -> Arc<Vec<Arc<ProxyEntry>>> {
        self.snapshot.load_full()
    }

    pub fn alive_count(&self) -> usize {
        self.alive.load().len()
    }

    pub fn alive_connect_count(&self) -> usize {
        self.alive_connect.load().len()
    }

    pub fn total_count(&self) -> usize {
        self.snapshot.load().len()
    }

    /// Merges freshly downloaded candidates into the pool. Returns the number
    /// of newly discovered proxies.
    pub fn merge(&self, candidates: Vec<crate::sources::Candidate>) -> usize {
        let mut pool = self.pool.write().unwrap_or_else(|e| e.into_inner());
        let mut added = 0;
        for c in candidates {
            if let Some(&idx) = pool.index.get(&c.addr) {
                // Keep credentials if a source finally revealed them.
                let existing = &pool.entries[idx];
                if existing.auth.is_none() && c.auth.is_some() {
                    // Rebuild the entry to attach the credentials; cheap and rare.
                    let fresh = ProxyEntry::new(c.addr, c.auth, existing.source);
                    fresh.status.store(existing.status.load(Relaxed), Relaxed);
                    fresh.latency_ms.store(existing.latency_ms.load(Relaxed), Relaxed);
                    fresh.connects.store(existing.connects.load(Relaxed), Relaxed);
                    fresh.last_check_ms.store(existing.last_check_ms.load(Relaxed), Relaxed);
                    pool.entries[idx] = Arc::new(fresh);
                }
                continue;
            }
            if pool.entries.len() >= self.cfg.max_proxies {
                break;
            }
            let idx = pool.entries.len();
            pool.entries.push(Arc::new(ProxyEntry::new(c.addr, c.auth, c.source)));
            pool.index.insert(c.addr, idx);
            added += 1;
        }
        self.dirty.store(true, Release);
        added
    }

    /// Round-robin pick of a live proxy, skipping `avoid`. With `need_connect`
    /// only proxies proven to tunnel are considered (that is what https needs).
    pub fn pick(&self, avoid: &[SocketAddr], need_connect: bool) -> Option<Arc<ProxyEntry>> {
        let mut list = if need_connect {
            self.alive_connect.load_full()
        } else {
            self.alive.load_full()
        };
        // No proxy has proven it can tunnel yet: a plain-HTTP proxy may still
        // manage it, and a CONNECT rejection only costs one attempt.
        if need_connect && list.is_empty() {
            list = self.alive.load_full();
        }
        let n = list.len();
        if n == 0 {
            return None;
        }
        let start = self.cursor.fetch_add(1, Relaxed) as usize % n;
        for i in 0..n.min(64) {
            let e = &list[(start + i) % n];
            if e.is_alive() && !avoid.contains(&e.addr) {
                return Some(e.clone());
            }
        }
        None
    }

    /// Rebuilds the lock-free snapshots used by the UI and the serving path.
    pub fn rebuild(&self) {
        let pool = self.pool.read().unwrap_or_else(|e| e.into_inner());
        let mut all: Vec<Arc<ProxyEntry>> = pool.entries.clone();
        drop(pool);
        let mut alive: Vec<Arc<ProxyEntry>> = all.iter().filter(|e| e.is_alive()).cloned().collect();
        let mut alive_connect: Vec<Arc<ProxyEntry>> =
            alive.iter().filter(|e| e.connect_capable()).cloned().collect();
        // Cheapest/fastest first: round-robin still spreads load, but a warm
        // pool means the first requests already go through fast proxies.
        alive.sort_unstable_by_key(|e| e.latency());
        alive_connect.sort_unstable_by_key(|e| e.latency());
        all.sort_unstable_by_key(|e| (e.status().rank(), e.latency()));
        // Set the serving snapshots before `snapshot` so the UI never shows
        // counts that disagree wildly with what the proxy actually uses.
        self.alive_connect.store(Arc::new(alive_connect));
        self.alive.store(Arc::new(alive));
        self.snapshot.store(Arc::new(all));
        self.dirty.store(false, Release);
    }

    pub fn mark_dirty(&self) {
        self.dirty.store(true, Release);
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Acquire)
    }

    /// Alive proxies whose verification went stale: the freshness loop.
    pub fn health_candidates(&self, limit: usize) -> Vec<Arc<ProxyEntry>> {
        let cut = now_ms().saturating_sub(self.cfg.alive_check_secs.saturating_mul(1000));
        let snap = self.snapshot.load_full();
        let mut out: Vec<Arc<ProxyEntry>> = snap
            .iter()
            .filter(|e| e.is_alive() && e.last_check_ms.load(Relaxed) <= cut)
            .cloned()
            .collect();
        out.sort_unstable_by_key(|e| e.last_check_ms.load(Relaxed));
        out.truncate(limit);
        out
    }

    /// Never-tested proxies plus long-dead ones worth another attempt.
    pub fn inventory_candidates(&self, limit: usize) -> Vec<Arc<ProxyEntry>> {
        let now = now_ms();
        let dead_cut = now.saturating_sub(self.cfg.dead_retry_secs.saturating_mul(1000));
        let snap = self.snapshot.load_full();
        let (mut fresh, mut dead) = (Vec::new(), Vec::new());
        for e in snap.iter() {
            match e.status() {
                Status::Untested if e.last_check_ms.load(Relaxed) == 0 => fresh.push(e.clone()),
                Status::Dead if e.last_check_ms.load(Relaxed) <= dead_cut => dead.push(e.clone()),
                _ => {}
            }
        }
        // Spread the sweep across all sources instead of walking them in
        // order: a usable pool shows up within seconds, not minutes.
        crate::util::shuffle(&mut fresh);
        dead.sort_unstable_by_key(|e| e.last_check_ms.load(Relaxed));
        let mut out = fresh;
        out.extend(dead);
        out.truncate(limit);
        out
    }

    pub fn set_fetch_note(&self, s: impl Into<String>) {
        *self.fetch_note.lock().unwrap_or_else(|e| e.into_inner()) = s.into();
    }

    pub fn fetch_note(&self) -> String {
        self.fetch_note
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_sweep_note(&self, s: impl Into<String>) {
        *self.sweep_note.lock().unwrap_or_else(|e| e.into_inner()) = s.into();
    }

    pub fn sweep_note(&self) -> String {
        self.sweep_note
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_health_note(&self, s: impl Into<String>) {
        *self.health_note.lock().unwrap_or_else(|e| e.into_inner()) = s.into();
    }

    pub fn health_note(&self) -> String {
        self.health_note
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Foreground proxy: the one used most recently.
    pub fn current_proxy(&self) -> Option<Arc<ProxyEntry>> {
        let snap = self.snapshot.load_full();
        snap.iter()
            .filter(|e| e.last_used_ms.load(Relaxed) > 0)
            .max_by_key(|e| e.last_used_ms.load(Relaxed))
            .cloned()
    }
}
