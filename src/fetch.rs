//! Downloads the public proxy lists and folds them into the pool.
//!
//! Sources are downloaded in parallel and merged as soon as each one arrives, so
//! the prober starts working on the first list while the big ones are still in
//! flight.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::sources::{self, Candidate};
use crate::state::{App, Level};

const MAX_BODY: u64 = 32 * 1024 * 1024;

/// One source: download, parse, report. Runs on a blocking thread (`ureq` is
/// synchronous).
fn download_and_parse(
    name: &'static str,
    url: &'static str,
    cap: usize,
) -> Result<(Vec<Candidate>, usize), String> {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(25)))
            .http_status_as_error(true)
            .user_agent(format!("proxyrotator/{}", env!("CARGO_PKG_VERSION")))
            .build(),
    );
    let mut resp = agent.get(url).call().map_err(|e| e.to_string())?;
    let body = resp
        .body_mut()
        .with_config()
        .limit(MAX_BODY)
        .read_to_string()
        .map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(cap.min(8192));
    let mut lines = 0usize;
    for line in body.lines() {
        lines += 1;
        if out.len() >= cap {
            break;
        }
        if let Some(c) = sources::parse_line(line, name) {
            out.push(c);
        }
    }
    Ok((out, lines))
}

/// Proxies from `--proxy-file` arguments. Loopback addresses are allowed here.
fn load_local_files(app: &App) -> Vec<Candidate> {
    let mut out = Vec::new();
    for path in &app.cfg.proxy_files {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let mut kept = 0;
                for line in text.lines() {
                    if let Some(c) = sources::parse_line_ex(line, "file", true) {
                        kept += 1;
                        out.push(c);
                    }
                }
                app.log(
                    Level::Info,
                    format!("proxy file {}: {kept} proxies", path.display()),
                );
            }
            Err(e) => app.log(
                Level::Warn,
                format!("proxy file {} unreadable: {e}", path.display()),
            ),
        }
    }
    out
}

/// One refresh cycle: files, then every remote source, merged as it arrives.
pub async fn refresh_once(app: Arc<App>) {
    let t0 = Instant::now();
    app.set_fetch_note("downloading lists…");

    let local = load_local_files(&app);
    let mut listed = local.len();
    let mut added = app.merge(local);

    if !app.cfg.no_fetch {
        let (tx, mut rx) = mpsc::unbounded_channel::<(String, Vec<Candidate>, usize, String)>();
        let mut started = 0usize;
        for &(name, url) in app.cfg.sources.iter() {
            started += 1;
            let tx = tx.clone();
            let cap = app.cfg.per_source_cap;
            tokio::spawn(async move {
                let res = tokio::task::spawn_blocking(move || {
                    download_and_parse(name, url, cap)
                })
                .await;
                let (cands, lines, err) = match res {
                    Ok(Ok((c, l))) => (c, l, String::new()),
                    Ok(Err(e)) => (Vec::new(), 0, e),
                    Err(e) => (Vec::new(), 0, format!("task failed: {e}")),
                };
                let _ = tx.send((name.to_string(), cands, lines, err));
            });
        }
        drop(tx);

        let mut ok = 0usize;
        let mut failed = 0usize;
        while let Some((name, cands, lines, err)) = rx.recv().await {
            if cands.is_empty() {
                failed += 1;
                if !err.is_empty() {
                    app.log(Level::Warn, format!("source {name} {err}"));
                } else {
                    app.log(
                        Level::Warn,
                        format!("source {name}: no usable proxies ({lines} lines)"),
                    );
                }
                continue;
            }
            ok += 1;
            let n = cands.len();
            listed += n;
            let new = app.merge(cands);
            added += new;
            // Publish immediately: the prober can verify this batch right away.
            app.rebuild();
            app.mark_dirty();
            app.log(
                Level::Info,
                format!("source {name}: {n} proxies (+{new} new, {lines} lines)"),
            );
        }
        app.log(
            Level::Info,
            format!(
                "lists fetched: {ok}/{started} sources ok, {failed} empty or failed, {listed} candidates"
            ),
        );
    }

    app.rebuild();
    let total = app.total_count();
    app.last_fetch_ms
        .store(crate::util::now_ms(), std::sync::atomic::Ordering::Relaxed);
    app.stats
        .fetches
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let secs = t0.elapsed().as_secs_f32();
    app.set_fetch_note(format!("+{added} new / {total} tracked ({secs:.1}s)"));
    app.log(
        if added > 0 { Level::Good } else { Level::Info },
        format!("pool updated: +{added} new, {total} tracked, download took {secs:.1}s"),
    );
    app.mark_dirty();
}

/// Background loop: refresh on a timer, forever.
pub async fn run(app: Arc<App>) {
    if app.cfg.no_fetch && app.cfg.proxy_files.is_empty() {
        app.log(Level::Warn, "list download disabled (--no-fetch)");
        return;
    }
    loop {
        refresh_once(app.clone()).await;
        tokio::time::sleep(Duration::from_secs(app.cfg.refresh_secs.max(15))).await;
    }
}
