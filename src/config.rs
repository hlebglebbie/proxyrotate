//! Runtime configuration and a dependency-free CLI parser.

use std::net::SocketAddr;
use std::time::Duration;

use crate::sources::SOURCES;

#[derive(Clone, Debug)]
pub struct Config {
    /// Where the local rotating proxy listens.
    pub listen: SocketAddr,
    /// Re-download proxy lists every N seconds.
    pub refresh_secs: u64,
    /// Re-probe an *alive* proxy if it has not been checked for N seconds.
    pub alive_check_secs: u64,
    /// How long a dead proxy is left alone before it is probed again.
    pub dead_retry_secs: u64,
    /// Per-probe timeout.
    pub probe_timeout_ms: u64,
    /// Parallel probes in flight.
    pub probe_concurrency: usize,
    /// Timeout for connecting to an upstream proxy while serving traffic.
    pub connect_timeout_ms: u64,
    /// How many upstream proxies to try per client request before giving up.
    pub retries: usize,
    /// Hard ceiling on how long one client request may spend trying upstreams.
    pub request_deadline_secs: u64,
    /// Consecutive real-traffic failures that evict a proxy from rotation.
    pub dead_after_fails: u32,
    /// Upper bound on tracked proxies.
    pub max_proxies: usize,
    /// Per-source line cap (the biggest lists are ~100k lines of duplicates).
    pub per_source_cap: usize,
    /// Probe batch size per round.
    pub probe_batch: usize,
    /// Run without the TUI (plain stdout logs).
    pub headless: bool,
    /// Skip downloading lists (use only the built-in probe cache).
    pub no_fetch: bool,
    pub sources: Vec<(&'static str, &'static str)>,
    /// Extra proxies from local files (`ip:port` per line), loopback allowed.
    pub proxy_files: Vec<std::path::PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:5059".parse().unwrap(),
            refresh_secs: 120,
            alive_check_secs: 10,
            dead_retry_secs: 300,
            probe_timeout_ms: 4500,
            probe_concurrency: 400,
            connect_timeout_ms: 2500,
            retries: 4,
            request_deadline_secs: 20,
            dead_after_fails: 2,
            max_proxies: 20_000,
            per_source_cap: 8_000,
            probe_batch: 3_000,
            headless: false,
            no_fetch: false,
            sources: SOURCES.to_vec(),
            proxy_files: Vec::new(),
        }
    }
}

impl Config {
    pub fn probe_timeout(&self) -> Duration {
        Duration::from_millis(self.probe_timeout_ms)
    }
    pub fn connect_timeout(&self) -> Duration {
        Duration::from_millis(self.connect_timeout_ms)
    }

    pub fn parse_args(args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut cfg = Config::default();
        let mut it = args.peekable();
        while let Some(arg) = it.next() {
            let mut val = |name: &str| -> Result<String, String> {
                it.next()
                    .ok_or_else(|| format!("{name} requires a value"))
            };
            match arg.as_str() {
                "-h" | "--help" => {
                    print_help();
                    std::process::exit(0);
                }
                "--headless" | "--no-tui" => cfg.headless = true,
                "--no-fetch" => cfg.no_fetch = true,
                "--proxy-file" => cfg
                    .proxy_files
                    .push(val("--proxy-file")?.into()),
                "--listen" | "-l" => {
                    let v = val("--listen")?;
                    cfg.listen = v.parse().map_err(|_| format!("bad --listen {v:?}"))?;
                }
                "--port" | "-p" => {
                    let v = val("--port")?;
                    let port: u16 = v.parse().map_err(|_| format!("bad --port {v:?}"))?;
                    cfg.listen.set_port(port);
                }
                "--refresh" => cfg.refresh_secs = num(&val("--refresh")?, "--refresh")?,
                "--check-interval" => {
                    cfg.alive_check_secs = num(&val("--check-interval")?, "--check-interval")?
                }
                "--dead-retry" => {
                    cfg.dead_retry_secs = num(&val("--dead-retry")?, "--dead-retry")?
                }
                "--timeout" => cfg.probe_timeout_ms = num(&val("--timeout")?, "--timeout")?,
                "--connect-timeout" => {
                    cfg.connect_timeout_ms = num(&val("--connect-timeout")?, "--connect-timeout")?
                }
                "--concurrency" => {
                    cfg.probe_concurrency = num(&val("--concurrency")?, "--concurrency")?
                }
                "--retries" => cfg.retries = num(&val("--retries")?, "--retries")?,
                "--request-timeout" => {
                    cfg.request_deadline_secs =
                        num(&val("--request-timeout")?, "--request-timeout")?
                }
                "--max-proxies" => cfg.max_proxies = num(&val("--max-proxies")?, "--max-proxies")?,
                _ => return Err(format!("unknown argument {arg:?} (try --help)")),
            }
        }
        if cfg.retries == 0 {
            cfg.retries = 1;
        }
        if cfg.probe_concurrency == 0 {
            cfg.probe_concurrency = 1;
        }
        if cfg.alive_check_secs == 0 {
            cfg.alive_check_secs = 1;
        }
        Ok(cfg)
    }
}

fn num<T: std::str::FromStr>(v: &str, name: &str) -> Result<T, String> {
    v.parse()
        .map_err(|_| format!("{name} expects a number, got {v:?}"))
}

fn print_help() {
    // Rendered from the live defaults so the text can never go stale.
    let d = Config::default();
    println!(
        "\
proxyrotator — rotating HTTP proxy on localhost, fed by the public proxy
lists hosted on GitHub. Dead upstreams leave the rotation in seconds.

USAGE:
    proxyrotator [OPTIONS]

OPTIONS:
    -l, --listen <ADDR>         listen address            (default {})
    -p, --port <PORT>           shorthand for the listen port
        --refresh <SECS>        re-download the lists      (default {})
        --check-interval <SECS> re-verify alive proxies    (default {})
        --dead-retry <SECS>     re-verify dead proxies     (default {})
        --timeout <MS>          per-proxy probe budget     (default {})
        --connect-timeout <MS>  upstream connect timeout   (default {})
        --concurrency <N>       probes in flight           (default {})
        --retries <N>           upstreams tried per request (default {})
        --request-timeout <SECS> cap per client request    (default {})
        --max-proxies <N>       pool size cap              (default {})
        --proxy-file <PATH>     extra proxies from a file, `ip:port` per line;
                                loopback allowed, handy for testing (repeatable)
        --no-fetch              do not download the lists
        --headless, --no-tui    no TUI, log to stdout
    -h, --help                  show this help

TUI KEYS:
    q / Esc  quit            r  refresh lists now      t  re-probe everything
    space    pause probing   f  alive-only filter      ↑↓/PgUp/PgDn  scroll

SOURCES ({} GitHub lists):
{}",
        d.listen,
        d.refresh_secs,
        d.alive_check_secs,
        d.dead_retry_secs,
        d.probe_timeout_ms,
        d.connect_timeout_ms,
        d.probe_concurrency,
        d.retries,
        d.request_deadline_secs,
        d.max_proxies,
        d.sources.len(),
        d.sources
            .iter()
            .map(|(name, url)| format!("    {name:<14} {url}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}
