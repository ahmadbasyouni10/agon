//! The cockpit — a full-screen terminal UI (`agon race --tui`).
//!
//! "TUI" = Terminal User Interface: it runs INSIDE your terminal window (like
//! htop or lazygit), not in a browser and not as a desktop app. Two screens:
//!
//! 1. LIVE: agents racing in real time — status per agent, round banner,
//!    elapsed clock. Fed by the same `RaceEvent` channel the plain CLI prints;
//!    the engine cannot tell the difference (that seam again).
//! 2. REVIEW: the podium. Scroll through contenders (↑/↓), read each one's
//!    actual diff and test evidence in the right pane (j/k to scroll), and
//!    apply ANY contender's patch — not just the winner's — with `a` then `y`.
//!    Applying a RED contender asks for confirmation twice as loudly.
//!
//! Design note: input uses `crossterm::event::poll` with a 50ms budget inside
//! the render loop. Blocking for ≤50ms in an async fn is a deliberate,
//! documented sin — an EventStream would be pure-async, but this is simpler
//! and the race itself runs on other tasks, so nothing important stalls.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agon_core::evolve::{self, EvolveConfig};
use agon_core::race::{self, RaceConfig, RaceEvent, RaceOutcome};
use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use tokio::sync::mpsc;

/// What the user did in the review screen — main() records it in history.
pub struct TuiResult {
    pub outcome: RaceOutcome,
    pub rounds_run: usize,
    pub applied_agent: Option<String>,
}

/// Which screen we're on plus its state. One enum, so the render/input code
/// can't ever be on both screens at once — invalid states unrepresentable.
enum Screen {
    Live,
    Review {
        selected: usize,
        diff_scroll: u16,
        confirming: bool,
        applied: Option<String>,
        error: Option<String>,
    },
}

/// Everything the UI knows. Only ever mutated in the main loop — no locks.
struct App {
    task: String,
    round_banner: String,
    /// agent name → latest status line. BTreeMap keeps rows in stable order.
    live_rows: BTreeMap<String, String>,
    started: Instant,
    screen: Screen,
    outcome: Option<RaceOutcome>,
    rounds_run: usize,
}

/// Run the full TUI session. Returns None if the user quit mid-race.
pub async fn run(repo: &Path, cfg: RaceConfig, max_rounds: u32) -> Result<Option<TuiResult>> {
    let mut terminal = ratatui::init();
    // Whatever happens (success, error, ?-return), restore the terminal —
    // a TUI that exits without restoring leaves the shell unusable. This is
    // the same RAII idea as WorktreeGuard, done manually because we need the
    // result out.
    let result = run_inner(&mut terminal, repo, cfg, max_rounds).await;
    ratatui::restore();
    result
}

async fn run_inner(
    terminal: &mut ratatui::DefaultTerminal,
    repo: &Path,
    cfg: RaceConfig,
    max_rounds: u32,
) -> Result<Option<TuiResult>> {
    let (tx, mut rx) = mpsc::channel::<RaceEvent>(256);
    let task_text = cfg.task.clone();

    // The engine runs as its own tokio task; the TUI only ever sees events
    // and, at the end, the outcome. Spawn whichever shape was asked for.
    let repo_owned = repo.to_path_buf();
    let engine: tokio::task::JoinHandle<Result<(RaceOutcome, usize)>> = if max_rounds <= 1 {
        tokio::spawn(async move { race::run_race(&repo_owned, cfg, tx).await.map(|o| (o, 1)) })
    } else {
        tokio::spawn(async move {
            let ecfg = EvolveConfig {
                race: cfg,
                max_rounds,
                stop_on_plateau: true,
            };
            let mut out = evolve::run_generations(&repo_owned, ecfg, tx).await?;
            let n = out.rounds.len();
            Ok((out.rounds.swap_remove(out.best_round), n))
        })
    };

    // Wrapped in Option so the finished handle can be MOVED out (awaited)
    // exactly once from inside the loop — `take()` makes "already consumed"
    // a state the type system tracks instead of a bug.
    let mut engine = Some(engine);

    let mut app = App {
        task: task_text,
        round_banner: if max_rounds > 1 {
            format!("round 1/{max_rounds}")
        } else {
            String::new()
        },
        live_rows: BTreeMap::new(),
        started: Instant::now(),
        screen: Screen::Live,
        outcome: None,
        rounds_run: 1,
    };

    loop {
        // 1) Drain engine events without blocking (try_recv, not recv —
        //    the loop must keep rendering even when nothing is happening).
        while let Ok(ev) = rx.try_recv() {
            apply_event(&mut app, ev);
        }

        // 2) Engine finished? Collect the outcome and switch screens.
        if engine.as_ref().map(|e| e.is_finished()).unwrap_or(false) {
            // Drain any last events that raced with completion.
            while let Ok(ev) = rx.try_recv() {
                apply_event(&mut app, ev);
            }
            // A finished JoinHandle awaits instantly; ?? unwraps panic + error.
            let (outcome, rounds_run) = engine.take().expect("checked above").await??;
            app.outcome = Some(outcome);
            app.rounds_run = rounds_run;
            app.screen = Screen::Review {
                selected: 0,
                diff_scroll: 0,
                confirming: false,
                applied: None,
                error: None,
            };
        }

        // 3) Render the current screen.
        terminal.draw(|frame| match &app.screen {
            Screen::Live => draw_live(frame, &app),
            Screen::Review { .. } => draw_review(frame, &app),
        })?;

        // 4) Handle one key (≤50ms wait). Quit works on both screens.
        if event::poll(Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match handle_key(&mut app, key.code, repo)? {
                    Flow::Continue => {}
                    Flow::Quit => {
                        let applied = match app.screen {
                            Screen::Review { ref applied, .. } => applied.clone(),
                            Screen::Live => None,
                        };
                        return Ok(app.outcome.map(|outcome| TuiResult {
                            outcome,
                            rounds_run: app.rounds_run,
                            applied_agent: applied,
                        }));
                    }
                }
            }
        }
    }
}

/// Fold one engine event into UI state.
fn apply_event(app: &mut App, ev: RaceEvent) {
    match ev {
        RaceEvent::BaselineChecked { summary } => {
            app.live_rows.insert("· baseline".into(), summary);
        }
        RaceEvent::Started { agent } => {
            app.live_rows.insert(agent, "🏃 working…".into());
        }
        RaceEvent::AgentFinished { agent, summary } => {
            app.live_rows
                .insert(agent, format!("⏸ {summary} — judging…"));
        }
        RaceEvent::Judged { agent, summary } => {
            app.live_rows.insert(agent, format!("⚖ {summary}"));
        }
        RaceEvent::RoundStarted { round, of } => {
            app.round_banner = format!("round {round}/{of}");
            // Fresh round, fresh statuses — keep the banner honest.
            app.live_rows.retain(|k, _| k == "· baseline");
        }
        RaceEvent::RoundEnded { round, best } => {
            app.live_rows
                .insert(format!("· round {round} result"), best);
        }
    }
}

enum Flow {
    Continue,
    Quit,
}

fn handle_key(app: &mut App, code: KeyCode, repo: &Path) -> Result<Flow> {
    // Destructure once; Live only understands quit.
    let Screen::Review {
        selected,
        diff_scroll,
        confirming,
        applied,
        error,
    } = &mut app.screen
    else {
        return Ok(match code {
            KeyCode::Char('q') | KeyCode::Esc => Flow::Quit,
            _ => Flow::Continue,
        });
    };
    let n = app.outcome.as_ref().map(|o| o.verdicts.len()).unwrap_or(0);

    match code {
        KeyCode::Char('q') | KeyCode::Esc if !*confirming => return Ok(Flow::Quit),
        KeyCode::Up | KeyCode::Char('k') if !*confirming => {
            *selected = selected.saturating_sub(1);
            *diff_scroll = 0;
        }
        KeyCode::Down | KeyCode::Char('j') if !*confirming => {
            if n > 0 && *selected < n - 1 {
                *selected += 1;
                *diff_scroll = 0;
            }
        }
        KeyCode::PageDown | KeyCode::Char('d') => *diff_scroll = diff_scroll.saturating_add(10),
        KeyCode::PageUp | KeyCode::Char('u') => *diff_scroll = diff_scroll.saturating_sub(10),
        KeyCode::Char('a') if !*confirming => *confirming = true,
        KeyCode::Char('y') if *confirming => {
            *confirming = false;
            let outcome = app.outcome.as_ref().expect("review implies outcome");
            let verdict = &outcome.verdicts[*selected];
            match apply_patch(repo, &verdict.patch) {
                Ok(()) => {
                    *applied = Some(verdict.agent.clone());
                    *error = None;
                }
                Err(e) => *error = Some(format!("{e:#}")),
            }
        }
        KeyCode::Char('n') | KeyCode::Esc if *confirming => *confirming = false,
        _ => {}
    }
    Ok(Flow::Continue)
}

/// Write the patch to a temp file and `git apply` it in the user's repo.
fn apply_patch(repo: &Path, patch: &str) -> Result<()> {
    anyhow::ensure!(!patch.is_empty(), "this contender changed no files");
    let path = patch_tmp_path()?;
    std::fs::write(&path, patch).context("could not write patch file")?;
    let out = std::process::Command::new("git")
        .current_dir(repo)
        .arg("apply")
        .arg(&path)
        .output()
        .context("could not run git apply")?;
    anyhow::ensure!(
        out.status.success(),
        "git apply failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

fn patch_tmp_path() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME is not set")?;
    let dir = PathBuf::from(home).join(".agon");
    std::fs::create_dir_all(&dir).ok();
    Ok(dir.join("tui-selected.patch"))
}

// ---------------------------------------------------------------- rendering

fn draw_live(frame: &mut ratatui::Frame, app: &App) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(frame.area());

    let title = Paragraph::new(vec![Line::from(vec![
        Span::styled(" AGON ", Style::new().fg(Color::Black).bg(Color::Yellow)),
        Span::raw(format!(
            "  {}  {}  {:.0}s",
            app.task,
            app.round_banner,
            app.started.elapsed().as_secs_f32()
        )),
    ])])
    .block(Block::default().borders(Borders::ALL));
    frame.render_widget(title, rows[0]);

    let items: Vec<ListItem> = app
        .live_rows
        .iter()
        .map(|(agent, status)| {
            ListItem::new(Line::from(vec![
                Span::styled(
                    format!("{agent:<28}"),
                    Style::new().add_modifier(Modifier::BOLD),
                ),
                Span::raw(status.clone()),
            ]))
        })
        .collect();
    frame.render_widget(
        List::new(items).block(Block::default().borders(Borders::ALL).title(" the field ")),
        rows[1],
    );
    frame.render_widget(Paragraph::new(" q quit"), rows[2]);
}

fn draw_review(frame: &mut ratatui::Frame, app: &App) {
    let Screen::Review {
        selected,
        diff_scroll,
        confirming,
        applied,
        error,
    } = &app.screen
    else {
        return;
    };
    let outcome = app.outcome.as_ref().expect("review implies outcome");

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(frame.area());
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(38), Constraint::Percentage(62)])
        .split(rows[0]);

    // Left: the podium, selectable.
    let items: Vec<ListItem> = outcome
        .verdicts
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let medal = match i {
                0 => "🥇",
                1 => "🥈",
                2 => "🥉",
                _ => "  ",
            };
            let color = if v.score.green {
                Color::Green
            } else {
                Color::Red
            };
            let mut spans = vec![
                Span::raw(format!("{medal} ")),
                Span::styled(
                    v.agent.clone(),
                    Style::new().fg(color).add_modifier(Modifier::BOLD),
                ),
            ];
            if applied.as_deref() == Some(v.agent.as_str()) {
                spans.push(Span::styled(
                    "  [APPLIED]",
                    Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                ));
            }
            ListItem::new(vec![
                Line::from(spans),
                Line::from(format!("   {}", v.explanation)),
            ])
        })
        .collect();
    let mut state = ListState::default();
    state.select(Some(*selected));
    frame.render_stateful_widget(
        List::new(items)
            .block(Block::default().borders(Borders::ALL).title(format!(
                " verdict — base {} · {} round(s) ",
                &outcome.base[..12.min(outcome.base.len())],
                app.rounds_run
            )))
            .highlight_style(Style::new().bg(Color::DarkGray)),
        cols[0],
        &mut state,
    );

    // Right: the selected contender's diff (or its test evidence if no diff).
    let v = &outcome.verdicts[*selected];
    let (title, body) = if v.patch.is_empty() {
        (" no diff — test/agent output ", v.test_tail.as_str())
    } else {
        (" diff (j/k select · d/u scroll) ", v.patch.as_str())
    };
    let body_widget = Paragraph::new(
        body.lines()
            .map(|l| {
                let style = match l.as_bytes().first() {
                    Some(b'+') => Style::new().fg(Color::Green),
                    Some(b'-') => Style::new().fg(Color::Red),
                    Some(b'@') => Style::new().fg(Color::Cyan),
                    _ => Style::new(),
                };
                Line::styled(l.to_string(), style)
            })
            .collect::<Vec<_>>(),
    )
    .block(Block::default().borders(Borders::ALL).title(title))
    .wrap(Wrap { trim: false })
    .scroll((*diff_scroll, 0));
    frame.render_widget(body_widget, cols[1]);

    // Footer: keys, confirmation prompt, errors.
    let footer = if *confirming {
        let warn = if v.score.green {
            format!(" apply {}'s patch to the repo? y/n ", v.agent)
        } else {
            format!(" ⚠ {} is RED (tests failing) — apply anyway? y/n ", v.agent)
        };
        Paragraph::new(warn).style(Style::new().fg(Color::Black).bg(Color::Yellow))
    } else if let Some(err) = error {
        Paragraph::new(format!(" apply failed: {err} ")).style(Style::new().fg(Color::Red))
    } else {
        Paragraph::new(" ↑/↓ or j/k select · d/u scroll diff · a apply selected · q quit")
    };
    frame.render_widget(footer, rows[1]);
}
