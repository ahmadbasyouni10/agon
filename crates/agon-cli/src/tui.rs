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
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use agon_core::evolve::{self, EvolveConfig};
use agon_core::race::{self, RaceConfig, RaceEvent, RaceOutcome};
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use tokio::sync::mpsc;

/// The World-Cup-broadcast palette. Color always means something here — one
/// accent (pitch green) for "alive", green/red for results, gold/silver/bronze
/// only on the podium; everything else is neutral ink/muted/rail. Truecolor
/// when the terminal supports it, else 256-color fallbacks.
mod theme {
    use super::OnceLock;
    use ratatui::style::Color;

    fn truecolor() -> bool {
        static TC: OnceLock<bool> = OnceLock::new();
        *TC.get_or_init(|| {
            std::env::var("COLORTERM")
                .map(|v| v.contains("truecolor") || v.contains("24bit"))
                .unwrap_or(false)
        })
    }
    fn pick(rgb: (u8, u8, u8), idx: u8) -> Color {
        if truecolor() {
            Color::Rgb(rgb.0, rgb.1, rgb.2)
        } else {
            Color::Indexed(idx)
        }
    }
    pub fn gold() -> Color {
        pick((255, 199, 0), 220)
    }
    pub fn silver() -> Color {
        pick((192, 197, 206), 250)
    }
    pub fn bronze() -> Color {
        pick((205, 127, 50), 173)
    }
    pub fn pitch() -> Color {
        pick((45, 200, 110), 41)
    }
    pub fn pass() -> Color {
        pick((64, 220, 130), 42)
    }
    pub fn fail() -> Color {
        pick((240, 90, 90), 203)
    }
    pub fn amber() -> Color {
        pick((240, 180, 60), 214)
    }
    pub fn ink() -> Color {
        pick((230, 233, 238), 255)
    }
    pub fn muted() -> Color {
        pick((140, 146, 158), 245)
    }
    pub fn rail() -> Color {
        pick((70, 76, 88), 240)
    }
    /// Braille spinner — the single animation in the whole UI.
    pub const SPINNER: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    /// Podium color for rank 0/1/2, else neutral ink.
    pub fn podium(rank: usize) -> Color {
        match rank {
            0 => gold(),
            1 => silver(),
            2 => bronze(),
            _ => ink(),
        }
    }
}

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

/// A live agent's lane: what phase it's in + its latest one-liner.
struct AgentRow {
    kind: RowKind,
    summary: String,
}

/// Lane phase, which drives glyph, color, and whether a timer ticks.
enum RowKind {
    /// A non-agent note (baseline, round result).
    Note,
    /// Agent working — carries when it started, for a live elapsed timer.
    Running(Instant),
    /// Agent finished editing; the judge is running its tests.
    Judging,
    /// Judged: Some(true) green, Some(false) red, None = didn't attempt.
    Done(Option<bool>),
}

/// Everything the UI knows. Only ever mutated in the main loop — no locks.
struct App {
    task: String,
    round_banner: String,
    /// agent name → lane. BTreeMap keeps rows in a stable order.
    live_rows: BTreeMap<String, AgentRow>,
    started: Instant,
    /// Frame counter, advanced each draw — drives the spinner.
    tick: u64,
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
        tick: 0,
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

        // 3) Render the current screen. Advance the spinner each frame.
        app.tick = app.tick.wrapping_add(1);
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
                        // Quitting mid-race: abort the engine task and reap its
                        // agent process groups + worktrees, or a `claude` agent
                        // keeps billing after the TUI is gone (same footgun the
                        // Ctrl-C handler guards). Safe: this is the only race in
                        // the process.
                        if let Some(handle) = engine.take() {
                            handle.abort();
                            agon_core::cleanup::reap_all();
                        }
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
    let set = |app: &mut App, key: String, kind: RowKind, summary: String| {
        app.live_rows.insert(key, AgentRow { kind, summary });
    };
    match ev {
        RaceEvent::BaselineChecked { summary } => {
            set(app, "· baseline".into(), RowKind::Note, summary);
        }
        RaceEvent::Started { agent } => {
            set(
                app,
                agent,
                RowKind::Running(Instant::now()),
                "working".into(),
            );
        }
        RaceEvent::AgentFinished { agent, summary } => {
            set(app, agent, RowKind::Judging, format!("{summary} — judging"));
        }
        RaceEvent::Judged { agent, summary } => {
            // Infer the result from the judge's own wording for lane color.
            let green = if summary.contains("GREEN") {
                Some(true)
            } else if summary.contains("RED") {
                Some(false)
            } else {
                None
            };
            set(app, agent, RowKind::Done(green), summary);
        }
        RaceEvent::RoundStarted { round, of } => {
            app.round_banner = format!("round {round}/{of}");
            // Fresh round: clear agent lanes, keep only notes.
            app.live_rows.retain(|_, r| matches!(r.kind, RowKind::Note));
        }
        RaceEvent::RoundEnded { round, best } => {
            set(app, format!("· round {round} result"), RowKind::Note, best);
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

/// Apply the selected contender's in-memory patch via `git apply -` (stdin) —
/// no shared temp file, so nothing else can swap the bytes underneath us.
fn apply_patch(repo: &Path, patch: &str) -> Result<()> {
    anyhow::ensure!(!patch.is_empty(), "this contender changed no files");
    crate::git_apply_stdin(repo, patch)
}

// ---------------------------------------------------------------- rendering

/// The branded top rule: wordmark + task + round + elapsed clock.
fn header_line(app: &App) -> Line<'static> {
    let mut spans = vec![
        Span::styled(
            " agon ",
            Style::new()
                .fg(Color::Black)
                .bg(theme::pitch())
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("  {}", app.task), Style::new().fg(theme::ink())),
    ];
    if !app.round_banner.is_empty() {
        spans.push(Span::styled(
            format!("  ·  {}", app.round_banner),
            Style::new().fg(theme::muted()),
        ));
    }
    spans.push(Span::styled(
        format!("  ·  {:>4.0}s", app.started.elapsed().as_secs_f32()),
        Style::new().fg(theme::muted()),
    ));
    Line::from(spans)
}

fn draw_live(frame: &mut ratatui::Frame, app: &App) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(frame.area());

    let title = Paragraph::new(header_line(app)).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::new().fg(theme::rail())),
    );
    frame.render_widget(title, rows[0]);

    let spin = theme::SPINNER[(app.tick as usize) % theme::SPINNER.len()];
    let items: Vec<ListItem> = app
        .live_rows
        .iter()
        .map(|(agent, row)| {
            // glyph + color per phase; a live elapsed timer while running.
            let (glyph, color, tail) = match &row.kind {
                RowKind::Note => ('·', theme::muted(), String::new()),
                RowKind::Running(since) => (
                    spin,
                    theme::pitch(),
                    format!("  {:>3.0}s", since.elapsed().as_secs_f32()),
                ),
                RowKind::Judging => ('▪', theme::amber(), String::new()),
                RowKind::Done(Some(true)) => ('✓', theme::pass(), String::new()),
                RowKind::Done(Some(false)) => ('✗', theme::fail(), String::new()),
                RowKind::Done(None) => ('✗', theme::muted(), String::new()),
            };
            ListItem::new(Line::from(vec![
                Span::styled(format!(" {glyph} "), Style::new().fg(color)),
                Span::styled(
                    format!("{agent:<26}"),
                    Style::new().fg(theme::ink()).add_modifier(Modifier::BOLD),
                ),
                Span::styled(row.summary.clone(), Style::new().fg(color)),
                Span::styled(tail, Style::new().fg(theme::muted())),
            ]))
        })
        .collect();
    frame.render_widget(
        List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::new().fg(theme::rail()))
                .title(Span::styled(" the field ", Style::new().fg(theme::muted()))),
        ),
        rows[1],
    );
    frame.render_widget(
        Paragraph::new(Span::styled(" q quit", Style::new().fg(theme::muted()))),
        rows[2],
    );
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

    // Left: the podium, selectable. Rank color = gold/silver/bronze; a small
    // ✓/✗ badge carries the pass/fail so color isn't the only signal.
    let items: Vec<ListItem> = outcome
        .verdicts
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let rank = format!("{}.", i + 1);
            let badge = if v.score.green { "✓" } else { "✗" };
            let badge_color = if v.score.green {
                theme::pass()
            } else {
                theme::fail()
            };
            let mut spans = vec![
                Span::styled(
                    format!("{rank:<3}"),
                    Style::new()
                        .fg(theme::podium(i))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("{badge} "), Style::new().fg(badge_color)),
                Span::styled(
                    v.agent.clone(),
                    Style::new()
                        .fg(theme::podium(i))
                        .add_modifier(Modifier::BOLD),
                ),
            ];
            if applied.as_deref() == Some(v.agent.as_str()) {
                spans.push(Span::styled(
                    "  APPLIED",
                    Style::new().fg(theme::pitch()).add_modifier(Modifier::BOLD),
                ));
            }
            ListItem::new(vec![
                Line::from(spans),
                Line::from(Span::styled(
                    format!("     {}", v.explanation),
                    Style::new().fg(theme::muted()),
                )),
            ])
        })
        .collect();
    let mut state = ListState::default();
    state.select(Some(*selected));
    frame.render_stateful_widget(
        List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::new().fg(theme::rail()))
                    .title(Span::styled(
                        format!(
                            " full time — base {} · {} round(s) ",
                            &outcome.base[..12.min(outcome.base.len())],
                            app.rounds_run
                        ),
                        Style::new().fg(theme::muted()),
                    )),
            )
            .highlight_style(Style::new().bg(theme::rail())),
        cols[0],
        &mut state,
    );

    // Right: the selected contender's diff (or its test evidence if no diff).
    let v = &outcome.verdicts[*selected];
    let (title, body) = if v.patch.is_empty() {
        (" no diff — test/agent output ", v.test_tail.as_str())
    } else {
        (" diff (↑/↓ select · d/u scroll) ", v.patch.as_str())
    };
    let body_widget = Paragraph::new(
        body.lines()
            .map(|l| {
                let style = match l.as_bytes().first() {
                    Some(b'+') => Style::new().fg(theme::pass()),
                    Some(b'-') => Style::new().fg(theme::fail()),
                    Some(b'@') => Style::new().fg(theme::pitch()),
                    _ => Style::new().fg(theme::ink()),
                };
                Line::styled(l.to_string(), style)
            })
            .collect::<Vec<_>>(),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::new().fg(theme::pitch()))
            .title(Span::styled(title, Style::new().fg(theme::muted()))),
    )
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
        Paragraph::new(warn).style(
            Style::new()
                .fg(Color::Black)
                .bg(if v.score.green {
                    theme::pitch()
                } else {
                    theme::fail()
                })
                .add_modifier(Modifier::BOLD),
        )
    } else if let Some(err) = error {
        Paragraph::new(format!(" apply failed: {err} ")).style(Style::new().fg(theme::fail()))
    } else {
        Paragraph::new(Span::styled(
            " ↑/↓ select · d/u scroll diff · a apply selected · q quit",
            Style::new().fg(theme::muted()),
        ))
    };
    frame.render_widget(footer, rows[1]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use agon_core::judge::Score;
    use agon_core::race::{Baseline, Verdict};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn sample_app() -> App {
        let mut live_rows = BTreeMap::new();
        live_rows.insert(
            "· baseline".into(),
            AgentRow {
                kind: RowKind::Note,
                summary: "baseline is RED (34 passed, 2 failed)".into(),
            },
        );
        live_rows.insert(
            "claude".into(),
            AgentRow {
                kind: RowKind::Running(Instant::now()),
                summary: "working".into(),
            },
        );
        live_rows.insert(
            "ollama:qwen3.5:9b".into(),
            AgentRow {
                kind: RowKind::Done(Some(false)),
                summary: "tests RED (33 passed, 1 failed)".into(),
            },
        );
        App {
            task: "fix the failing date parser test".into(),
            round_banner: "round 2/3".into(),
            live_rows,
            started: Instant::now(),
            tick: 3,
            screen: Screen::Live,
            outcome: None,
            rounds_run: 2,
        }
    }

    fn sample_outcome() -> RaceOutcome {
        let verdict = |agent: &str, green: bool| Verdict {
            agent: agent.into(),
            score: Score {
                attempted: true,
                green,
                empty_suite: false,
                modified_tests: false,
                passed: if green { 36 } else { 34 },
                failed: if green { 0 } else { 2 },
                lint_warnings: 0,
                diff_lines: 9,
                duration_ms: 71_000,
            },
            explanation: if green {
                "tests GREEN (36 passed) · 9 changed lines · 71.3s".into()
            } else {
                "tests RED (34 passed, 2 failed) · 12 changed lines".into()
            },
            patch: "--- a/src/parse.rs\n+++ b/src/parse.rs\n@@\n-old\n+new\n".into(),
            test_tail: "test parse::iso ... FAILED".into(),
            cost_usd: None,
        };
        RaceOutcome {
            base: "a1b2c3d4e5f6abcd".into(),
            baseline: Some(Baseline {
                green: false,
                passed: 34,
                failed: 2,
            }),
            verdicts: vec![verdict("claude", true), verdict("ollama:qwen3.5:9b", false)],
        }
    }

    #[test]
    fn both_screens_render_without_panicking() {
        let mut app = sample_app();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        // Live screen (a running agent, a done agent, a note).
        term.draw(|f| draw_live(f, &app)).unwrap();

        // Review screen (podium + diff pane + footer), incl. the confirm state.
        app.outcome = Some(sample_outcome());
        app.screen = Screen::Review {
            selected: 0,
            diff_scroll: 0,
            confirming: true,
            applied: Some("claude".into()),
            error: None,
        };
        term.draw(|f| draw_review(f, &app)).unwrap();

        // Narrow terminal must not panic either (reflow safety).
        let mut small = Terminal::new(TestBackend::new(40, 12)).unwrap();
        small.draw(|f| draw_live(f, &app)).unwrap();
    }
}
