//! The terminal UI.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table};
use ratatui::{DefaultTerminal, Frame};

use crate::state::{App, Level, Status};
use crate::util::{ago, human_bytes, now_ms};
use crate::{checker, fetch};

struct UiState {
    offset: usize,
    alive_only: bool,
    quit: bool,
    last_rps_at: Instant,
    last_requests: u64,
    rps: f64,
    started: Instant,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            offset: 0,
            alive_only: false,
            quit: false,
            last_rps_at: Instant::now(),
            last_requests: 0,
            rps: 0.0,
            started: Instant::now(),
        }
    }
}

pub fn run(app: Arc<App>, handle: tokio::runtime::Handle) -> anyhow::Result<()> {
    // A panic or an outside `kill` must never leave the user's terminal in the
    // alternate screen with the cursor hidden.
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        ratatui::restore();
        previous_hook(info);
    }));
    install_signal_exit(&handle);

    let mut terminal = ratatui::init();
    let res = event_loop(&mut terminal, app, handle);
    ratatui::restore();
    res
}

#[cfg(unix)]
fn install_signal_exit(handle: &tokio::runtime::Handle) {
    // Signal registration needs a runtime context, so everything happens inside
    // the spawned task rather than on the UI thread.
    handle.spawn(async move {
        use tokio::signal::unix::{SignalKind, signal};

        async fn wait(sig: Option<tokio::signal::unix::Signal>) {
            match sig {
                Some(mut s) => {
                    s.recv().await;
                }
                None => std::future::pending::<()>().await,
            }
        }

        let term = signal(SignalKind::terminate()).ok();
        let interrupt = signal(SignalKind::interrupt()).ok();
        tokio::select! {
            _ = wait(term) => {}
            _ = wait(interrupt) => {}
        }
        ratatui::restore();
        std::process::exit(0);
    });
}

#[cfg(not(unix))]
fn install_signal_exit(_handle: &tokio::runtime::Handle) {}

fn event_loop(
    terminal: &mut DefaultTerminal,
    app: Arc<App>,
    handle: tokio::runtime::Handle,
) -> anyhow::Result<()> {
    let mut ui = UiState::default();
    loop {
        if ui.last_rps_at.elapsed() >= Duration::from_secs(1) {
            let now = app.stats.requests.load(Ordering::Relaxed);
            let dt = ui.last_rps_at.elapsed().as_secs_f64();
            ui.rps = (now.saturating_sub(ui.last_requests)) as f64 / dt;
            ui.last_requests = now;
            ui.last_rps_at = Instant::now();
        }
        terminal.draw(|f| draw(f, &app, &mut ui))?;
        if event::poll(Duration::from_millis(150))?
            && let Event::Key(key) = event::read()?
        {
            handle_key(key, &app, &mut ui, &handle);
        }
        if ui.quit {
            return Ok(());
        }
    }
}

fn handle_key(key: KeyEvent, app: &Arc<App>, ui: &mut UiState, handle: &tokio::runtime::Handle) {
    let page = 10;
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => ui.quit = true,
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => ui.quit = true,
        KeyCode::Char('r') => {
            app.log(Level::Info, "manual refresh requested");
            let app2 = app.clone();
            handle.spawn(async move { fetch::refresh_once(app2).await });
        }
        KeyCode::Char('t') => {
            let app2 = app.clone();
            handle.spawn(async move { checker::retest_all(app2).await });
        }
        KeyCode::Char(' ') => {
            let paused = !app.paused.load(Ordering::Relaxed);
            app.paused.store(paused, Ordering::Relaxed);
            app.log(
                Level::Info,
                if paused {
                    "probing paused"
                } else {
                    "probing resumed"
                },
            );
        }
        KeyCode::Char('f') => {
            ui.alive_only = !ui.alive_only;
            ui.offset = 0;
            app.log(
                Level::Info,
                if ui.alive_only {
                    "filter: alive only"
                } else {
                    "filter: all proxies"
                },
            );
        }
        KeyCode::Down | KeyCode::Char('j') => ui.offset = ui.offset.saturating_add(1),
        KeyCode::Up | KeyCode::Char('k') => ui.offset = ui.offset.saturating_sub(1),
        KeyCode::PageDown => ui.offset = ui.offset.saturating_add(page),
        KeyCode::PageUp => ui.offset = ui.offset.saturating_sub(page),
        KeyCode::Home | KeyCode::Char('g') => ui.offset = 0,
        KeyCode::End | KeyCode::Char('G') => ui.offset = usize::MAX,
        _ => {}
    }
}

fn level_style(level: Level) -> Style {
    match level {
        Level::Info => Style::default().fg(Color::Gray),
        Level::Good => Style::default().fg(Color::Green),
        Level::Warn => Style::default().fg(Color::Yellow),
        Level::Err => Style::default().fg(Color::Red),
    }
}

fn clamp(s: &str, w: usize) -> String {
    if s.chars().count() <= w {
        s.to_string()
    } else if w == 0 {
        String::new()
    } else {
        let mut out: String = s.chars().take(w.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn draw(f: &mut Frame, app: &Arc<App>, ui: &mut UiState) {
    let area = f.area();
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(6),
        Constraint::Length(9),
    ])
    .areas(area);

    // ---------- header ----------
    let alive = app.alive_count();
    let total = app.total_count();
    let n_https = app.alive_connect_count();
    let stats = &app.stats;
    let reqs = stats.requests.load(Ordering::Relaxed);
    let ok = stats.relayed_ok.load(Ordering::Relaxed);
    let fail = stats.relayed_fail.load(Ordering::Relaxed);
    let conns = stats.active.load(Ordering::Relaxed);
    let up = human_bytes(stats.bytes_up.load(Ordering::Relaxed));
    let down = human_bytes(stats.bytes_down.load(Ordering::Relaxed));
    let now = now_ms();
    let procs = stats.probes_ok.load(Ordering::Relaxed) + stats.probes_fail.load(Ordering::Relaxed);

    let mut line1 = vec![
        Span::styled(
            " ▶ ",
            Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{}", app.cfg.listen),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("   "),
        Span::styled(
            format!("alive {alive}"),
            Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("/{total}"), Style::default().fg(Color::DarkGray)),
        Span::raw("   "),
        Span::styled(format!("{reqs} req"), Style::default().fg(Color::White)),
        Span::styled(format!("  ok {ok}"), Style::default().fg(Color::Green)),
        Span::styled(
            format!("  err {fail}"),
            Style::default().fg(if fail > 0 { Color::Red } else { Color::DarkGray }),
        ),
        Span::styled(
            format!("  {:.1} req/s", ui.rps),
            Style::default().fg(Color::Cyan),
        ),
        Span::styled(format!("  conns {conns}"), Style::default().fg(Color::White)),
        Span::styled(
            format!("  ↑{up} ↓{down}"),
            Style::default().fg(Color::DarkGray),
        ),
    ];
    let paused = app.paused.load(Ordering::Relaxed);
    if paused {
        line1.push(Span::styled(
            "  PAUSED",
            Style::default().fg(Color::Black).bg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
    }

    let current = app
        .current_proxy()
        .map(|e| format!("{} · {} ms", e.addr, e.latency()))
        .unwrap_or_else(|| "—".into());
    let fetched_ago = ago(app.last_fetch_ms.load(Ordering::Relaxed), now);
    let next_fetch = app
        .cfg
        .refresh_secs
        .saturating_sub(now.saturating_sub(app.last_fetch_ms.load(Ordering::Relaxed)) / 1000);
    let uptime = ui.started.elapsed().as_secs();
    let line2 = vec![
        Span::styled(" in use ", Style::default().fg(Color::DarkGray)),
        Span::styled(current, Style::default().fg(Color::LightGreen)),
        Span::styled("   fetched ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!(
                "{fetched_ago} ago (next in {next_fetch}s, {} fetches)",
                stats.fetches.load(Ordering::Relaxed)
            ),
            Style::default().fg(Color::Gray),
        ),
        Span::styled("   probes ", Style::default().fg(Color::DarkGray)),
        Span::styled(format!("{procs}"), Style::default().fg(Color::Gray)),
        Span::styled(
            format!("   up {}m{:02}s", uptime / 60, uptime % 60),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            format!("   {}", app.health_note()),
            Style::default().fg(Color::DarkGray),
        ),
    ];

    let header_block = Block::bordered()
        .title(Line::from(vec![
            Span::styled(
                " PROXY ROTATOR ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {} ", app.fetch_note()),
                Style::default().fg(Color::DarkGray),
            ),
        ]))
        .border_style(Style::default().fg(Color::Cyan));
    f.render_widget(
        Paragraph::new(vec![Line::from(line1), Line::from(line2)]).block(header_block),
        header,
    );

    // ---------- table ----------
    let snap = app.snapshot();
    let rows_all: Vec<_> = if ui.alive_only {
        snap.iter().filter(|e| e.status() == Status::Alive).collect()
    } else {
        snap.iter().collect()
    };
    let inner_h = body.height.saturating_sub(3) as usize;
    let max_offset = rows_all.len().saturating_sub(inner_h);
    if ui.offset == usize::MAX || ui.offset > max_offset {
        ui.offset = max_offset;
    }
    let visible = rows_all
        .iter()
        .skip(ui.offset)
        .take(inner_h)
        .enumerate()
        .map(|(i, e)| {
            let st = e.status();
            let (state_style, tag) = match st {
                Status::Alive if e.connect_capable() => (Style::default().fg(Color::Green), "alive"),
                Status::Alive => (Style::default().fg(Color::LightCyan), "http"),
                Status::Untested => (Style::default().fg(Color::Yellow), "new"),
                Status::Dead => (Style::default().fg(Color::Red), "dead"),
            };
            let lat = match st {
                Status::Alive => format!("{:>5}", e.latency()),
                _ => "    -".into(),
            };
            let lat_style = if st == Status::Alive {
                let ms = e.latency();
                if ms < 300 {
                    Style::default().fg(Color::Green)
                } else if ms < 1000 {
                    Style::default().fg(Color::Yellow)
                } else {
                    Style::default().fg(Color::Red)
                }
            } else {
                Style::default().fg(Color::DarkGray)
            };
            Row::new(vec![
                Cell::from(Span::styled(
                    format!("{:>6}", ui.offset + i + 1),
                    Style::default().fg(Color::DarkGray),
                )),
                Cell::from(Span::styled(
                    format!("{:<21}", e.addr),
                    Style::default().fg(Color::White),
                )),
                Cell::from(Span::styled(format!("{tag:<5}"), state_style)),
                Cell::from(Span::styled(lat, lat_style)),
                Cell::from(Span::styled(
                    format!("{:>5}", e.ok.load(Ordering::Relaxed)),
                    Style::default().fg(Color::DarkGray),
                )),
                Cell::from(Span::styled(
                    format!("{:>5}", e.fail.load(Ordering::Relaxed)),
                    Style::default().fg(Color::DarkGray),
                )),
                Cell::from(Span::styled(
                    format!(
                        "{:>6}",
                        ago(e.last_check_ms.load(Ordering::Relaxed), now)
                    ),
                    Style::default().fg(Color::DarkGray),
                )),
                Cell::from(Span::styled(
                    format!("{:<12}", clamp(e.source, 12)),
                    Style::default().fg(Color::Blue),
                )),
            ])
        });

    let (n_new, n_dead) = {
        let mut new = 0;
        let mut dead = 0;
        for e in snap.iter() {
            match e.status() {
                Status::Alive => {}
                Status::Dead => dead += 1,
                Status::Untested => new += 1,
            }
        }
        (new, dead)
    };
    let table = Table::new(
        visible,
        [
            Constraint::Length(6),
            Constraint::Length(21),
            Constraint::Length(5),
            Constraint::Length(6),
            Constraint::Length(5),
            Constraint::Length(5),
            Constraint::Length(6),
            Constraint::Length(12),
        ],
    )
    .header(
        Row::new(vec![
            Cell::from("     #"),
            Cell::from("UPSTREAM"),
            Cell::from("STATE"),
            Cell::from("  LAT"),
            Cell::from("   OK"),
            Cell::from("  ERR"),
            Cell::from("  CHK"),
            Cell::from("SOURCE"),
        ])
        .style(
            Style::default()
                .fg(Color::Black)
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        ),
    )
    .block(
        Block::bordered()
            .title(Span::styled(
                format!(
                    " proxies · {} shown / {alive} alive ({n_https} https) / {n_dead} dead / {n_new} new {} ",
                    rows_all.len(),
                    if ui.alive_only { "[alive only]" } else { "" }
                ),
                Style::default().fg(Color::Cyan),
            ))
            .border_style(Style::default().fg(Color::DarkGray)),
    )
    .row_highlight_style(
        Style::default()
            .bg(Color::Rgb(24, 40, 48))
            .add_modifier(Modifier::BOLD),
    );

    let mut tstate = ratatui::widgets::TableState::default().with_selected(Some(0));
    f.render_stateful_widget(table, body, &mut tstate);

    // ---------- footer ----------
    let [log_area, help_area] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(footer);
    let logs = app.logs();
    let log_h = log_area.height.saturating_sub(2) as usize;
    let lines: Vec<Line> = logs
        .iter()
        .rev()
        .take(log_h)
        .rev()
        .map(|l| {
            let secs = l.ts_ms / 1000 % 86_400;
            Line::from(vec![
                Span::styled(
                    format!("{:02}:{:02}:{:02} ", secs / 3600, secs / 60 % 60, secs % 60),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    clamp(&l.msg, area.width.saturating_sub(14) as usize),
                    level_style(l.level),
                ),
            ])
        })
        .collect();
    f.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .title(Span::styled(
                    format!(" events · {} ", app.sweep_note()),
                    Style::default().fg(Color::Cyan),
                ))
                .border_style(Style::default().fg(Color::DarkGray)),
        ),
        log_area,
    );

    let help = Line::from(vec![
        Span::styled(" q", Style::default().fg(Color::Black).bg(Color::Gray)),
        Span::styled(" quit ", Style::default().fg(Color::DarkGray)),
        Span::styled(" r", Style::default().fg(Color::Black).bg(Color::Gray)),
        Span::styled(" refresh lists ", Style::default().fg(Color::DarkGray)),
        Span::styled(" t", Style::default().fg(Color::Black).bg(Color::Gray)),
        Span::styled(" re-probe all ", Style::default().fg(Color::DarkGray)),
        Span::styled(" space", Style::default().fg(Color::Black).bg(Color::Gray)),
        Span::styled(" pause ", Style::default().fg(Color::DarkGray)),
        Span::styled(" f", Style::default().fg(Color::Black).bg(Color::Gray)),
        Span::styled(" alive-only ", Style::default().fg(Color::DarkGray)),
        Span::styled(" ↑↓ PgUp PgDn", Style::default().fg(Color::Black).bg(Color::Gray)),
        Span::styled(" scroll ", Style::default().fg(Color::DarkGray)),
    ]);
    f.render_widget(Paragraph::new(help), help_area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::sources::parse_line;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn test_app() -> Arc<App> {
        let app = App::new(Config {
            headless: true,
            ..Config::default()
        });
        let cands: Vec<_> = ["45.33.32.156:3128", "8.8.8.8:8080", "1.1.1.1:8888"]
            .iter()
            .filter_map(|l| parse_line(l, "unit"))
            .collect();
        app.merge(cands);
        app.rebuild();
        let snap = app.snapshot();
        // Two alive (one https-capable), one left untested.
        snap[0].mark_ok(142, true);
        snap[1].mark_ok(880, false);
        app.stats.requests.store(42, Ordering::Relaxed);
        app.stats.relayed_ok.store(40, Ordering::Relaxed);
        app.stats.relayed_fail.store(2, Ordering::Relaxed);
        app.set_fetch_note("3 new / 3 listed / 3 tracked (0.4s)");
        app.set_sweep_note("inventory 2 alive / 1 dead of 3 in 1.1s");
        app.set_health_note("health 2/2 ok in 0.2s");
        app.rebuild();
        app
    }

    fn screen(app: &Arc<App>, w: u16, h: u16) -> String {
        let backend = TestBackend::new(w, h);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = UiState::default();
        term.draw(|f| draw(f, app, &mut ui)).unwrap();
        term.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn renders_pool_and_stats() {
        let app = test_app();
        let out = screen(&app, 120, 40);
        assert!(out.contains("PROXY ROTATOR"), "title missing:\n{out}");
        assert!(out.contains("127.0.0.1:5059".trim_start_matches("127")), "{out}");
        assert!(out.contains("UPSTREAM"));
        assert!(out.contains("45.33.32.156:3128"));
        assert!(out.contains("alive"));
        assert!(out.contains("http"), "http-only marker missing");
        assert!(out.contains("142"), "latency missing");
        assert!(out.contains("quit"), "key help missing");
        assert!(out.contains("events"), "log pane missing");
    }

    #[test]
    fn renders_on_small_terminal() {
        let app = test_app();
        // Must not panic when there is no room for the table or the footer.
        let _ = screen(&app, 20, 8);
        let _ = screen(&app, 1, 1);
        let _ = screen(&app, 200, 60);
    }
}
