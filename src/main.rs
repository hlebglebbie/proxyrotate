//! proxyrotator — a fast rotating HTTP proxy on localhost, fed by the public
//! proxy lists on GitHub.

mod checker;
mod config;
mod fetch;
mod net;
mod server;
mod sources;
mod state;
mod ui;
mod util;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context;

use crate::config::Config;
use crate::state::{App, Level};

fn main() -> anyhow::Result<()> {
    // ureq is built against rustls without a bundled provider; install ring
    // (aws-lc would need cmake, and its post-quantum suites are irrelevant for
    // downloading plain-text proxy lists).
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();

    let cfg = Config::parse_args(std::env::args().skip(1)).map_err(anyhow::Error::msg)?;
    let headless = cfg.headless;
    let listen = cfg.listen;
    let app = App::new(cfg);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(std::thread::available_parallelism().map_or(4, |p| p.get()))
        .enable_all()
        .thread_name("proxyrotator")
        .build()
        .context("building the async runtime")?;

    spawn_services(&app, rt.handle());

    if headless {
        rt.block_on(async move {
            app.log(
                Level::Info,
                format!("headless mode, proxy on http://{listen}  (Ctrl-C to stop)"),
            );
            let _ = tokio::signal::ctrl_c().await;
            app.log(Level::Info, "shutting down");
        });
        rt.shutdown_timeout(Duration::from_millis(300));
    } else {
        let handle = rt.handle().clone();
        let res = ui::run(app.clone(), handle);
        rt.shutdown_timeout(Duration::from_millis(500));
        res?;
    }
    Ok(())
}

fn spawn_services(app: &Arc<App>, handle: &tokio::runtime::Handle) {
    // The serving path first: it answers 503 until the pool warms up.
    let a = app.clone();
    handle.spawn(async move {
        if let Err(e) = server::run(a.clone()).await {
            a.log(Level::Err, format!("server stopped: {e}"));
        }
    });

    // Pool maintenance: keeps the lock-free snapshots the server reads.
    let a = app.clone();
    handle.spawn(async move {
        loop {
            if a.is_dirty() {
                a.rebuild();
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    });

    // Freshness loop: re-verifies alive proxies, so a dying proxy leaves the
    // rotation within seconds.
    let a = app.clone();
    handle.spawn(async move {
        loop {
            if a.paused.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            checker::fast_sweep(a.clone()).await;
        }
    });

    // Inventory loop: tests never-seen and long-dead proxies to grow the pool.
    let a = app.clone();
    handle.spawn(async move {
        loop {
            if a.paused.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            checker::inventory_sweep(a.clone()).await;
        }
    });

    // List downloads.
    let a = app.clone();
    handle.spawn(async move { fetch::run(a).await });
}
