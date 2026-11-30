use crate::crawler::CrawlerEngine;
use crate::file_viewer::{FileViewerState, ViewerFocus};
use crate::stats::StatsSnapshot;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Gauge, List, ListItem, Paragraph, Row, Sparkline, Table};
use ratatui::{Frame, Terminal};
use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SPARKLINE_POINTS: usize = 60;
const TICK_RATE: Duration = Duration::from_millis(80);
const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveTab {
    Crawler,
    Files,
}

pub struct TuiLaunchConfig {
    pub initial_tab: ActiveTab,
    pub browse_dir: PathBuf,
}

struct TuiState {
    active_tab: ActiveTab,
    file_viewer: FileViewerState,
    pages_history: VecDeque<u64>,
    links_history: VecDeque<u64>,
    last_sample: Instant,
    last_crawled: usize,
    last_discovered: usize,
    last_bytes: u64,
    inst_pages_per_sec: f64,
    inst_links_per_sec: f64,
    inst_mb_per_sec: f64,
    errors_only: bool,
    log_scroll: usize,
    follow_tail: bool,
}

impl TuiState {
    fn new(launch: TuiLaunchConfig) -> Self {
        Self {
            active_tab: launch.initial_tab,
            file_viewer: FileViewerState::new(launch.browse_dir),
            pages_history: VecDeque::from(vec![0; SPARKLINE_POINTS]),
            links_history: VecDeque::from(vec![0; SPARKLINE_POINTS]),
            last_sample: Instant::now(),
            last_crawled: 0,
            last_discovered: 0,
            last_bytes: 0,
            inst_pages_per_sec: 0.0,
            inst_links_per_sec: 0.0,
            inst_mb_per_sec: 0.0,
            errors_only: false,
            log_scroll: 0,
            follow_tail: true,
        }
    }

    fn maybe_sample(&mut self, crawled: usize, discovered: usize, bytes: u64) {
        let dt = self.last_sample.elapsed();
        if dt >= SAMPLE_INTERVAL {
            let secs = dt.as_secs_f64().max(0.001);
            let dc = crawled.saturating_sub(self.last_crawled);
            let dl = discovered.saturating_sub(self.last_discovered);
            let db = bytes.saturating_sub(self.last_bytes);

            self.inst_pages_per_sec = dc as f64 / secs;
            self.inst_links_per_sec = dl as f64 / secs;
            self.inst_mb_per_sec = (db as f64 / (1024.0 * 1024.0)) / secs;

            self.last_crawled = crawled;
            self.last_discovered = discovered;
            self.last_bytes = bytes;
            self.last_sample = Instant::now();

            if self.pages_history.len() >= SPARKLINE_POINTS {
                self.pages_history.pop_front();
            }
            self.pages_history
                .push_back(self.inst_pages_per_sec.round() as u64);

            if self.links_history.len() >= SPARKLINE_POINTS {
                self.links_history.pop_front();
            }
            self.links_history
                .push_back(self.inst_links_per_sec.round() as u64);
        }
    }
}

/// Runs the interactive Ratatui TUI on the current blocking thread until the user quits.
/// When `engine` is `None`, runs in standalone Folder/File Viewer (`--browse`) mode.
pub fn run_tui(engine: Option<Arc<CrawlerEngine>>, launch: TuiLaunchConfig) -> io::Result<()> {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = restore_terminal();
        prev_hook(info);
    }));

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let res = tui_loop(&mut terminal, engine.as_ref(), launch);

    let _ = restore_terminal();
    let _ = terminal.show_cursor();
    res
}

fn restore_terminal() -> io::Result<()> {
    disable_raw_mode()?;
    execute!(io::stdout(), LeaveAlternateScreen)?;
    Ok(())
}

fn tui_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    engine: Option<&Arc<CrawlerEngine>>,
    launch: TuiLaunchConfig,
) -> io::Result<()> {
    let mut ui = TuiState::new(launch);
    if engine.is_none() {
        ui.active_tab = ActiveTab::Files;
    }

    loop {
        let snap = engine.map(|eng| {
            let s = eng.stats.snapshot(
                eng.frontier.in_flight(),
                eng.frontier.queued(),
                eng.frontier.active_hosts(),
            );
            ui.maybe_sample(s.total_crawled, s.total_discovered, s.bytes_downloaded);
            s
        });

        terminal.draw(|f| render_ui(f, engine, snap.as_ref(), &mut ui))?;

        if event::poll(TICK_RATE)? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }

                // Always allow Ctrl-C to quit immediately
                if key.code == KeyCode::Char('c')
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                {
                    if let Some(eng) = engine {
                        eng.stop();
                    }
                    break;
                }

                // Handle live filter typing in Files tab before global shortcuts
                if ui.active_tab == ActiveTab::Files && ui.file_viewer.filter_editing {
                    match key.code {
                        KeyCode::Esc => {
                            ui.file_viewer.filter_text.clear();
                            ui.file_viewer.filter_editing = false;
                            ui.file_viewer.apply_filter();
                            ui.file_viewer.sync_preview();
                        }
                        KeyCode::Enter => {
                            ui.file_viewer.filter_editing = false;
                        }
                        KeyCode::Backspace => {
                            ui.file_viewer.filter_text.pop();
                            ui.file_viewer.apply_filter();
                            ui.file_viewer.sync_preview();
                        }
                        KeyCode::Char(ch) => {
                            ui.file_viewer.filter_text.push(ch);
                            ui.file_viewer.apply_filter();
                            ui.file_viewer.sync_preview();
                        }
                        _ => {}
                    }
                    continue;
                }

                // Tab switching (when crawler engine is present)
                match key.code {
                    KeyCode::Tab => {
                        if engine.is_some() {
                            ui.active_tab = match ui.active_tab {
                                ActiveTab::Crawler => {
                                    ui.file_viewer.reload_dir();
                                    ActiveTab::Files
                                }
                                ActiveTab::Files => ActiveTab::Crawler,
                            };
                            continue;
                        }
                    }
                    KeyCode::Char('1') if engine.is_some() => {
                        ui.active_tab = ActiveTab::Crawler;
                        continue;
                    }
                    KeyCode::Char('2') => {
                        if ui.active_tab != ActiveTab::Files {
                            ui.file_viewer.reload_dir();
                        }
                        ui.active_tab = ActiveTab::Files;
                        continue;
                    }
                    _ => {}
                }

                // Tab-specific & shared keybindings
                match ui.active_tab {
                    ActiveTab::Crawler => {
                        if let Some(eng) = engine {
                            match key.code {
                                KeyCode::Char('q') | KeyCode::Esc => {
                                    eng.stop();
                                    break;
                                }
                                KeyCode::Char('f') => {
                                    ui.file_viewer.reload_dir();
                                    ui.active_tab = ActiveTab::Files;
                                }
                                KeyCode::Char('p') | KeyCode::Char(' ') => {
                                    eng.frontier.toggle_pause();
                                }
                                KeyCode::Char('+') | KeyCode::Char('=') => {
                                    let cur = eng.frontier.target_concurrency();
                                    let step = if cur >= 64 {
                                        16
                                    } else if cur >= 16 {
                                        8
                                    } else {
                                        2
                                    };
                                    eng.adjust_concurrency(step);
                                }
                                KeyCode::Char('-') | KeyCode::Char('_') => {
                                    let cur = eng.frontier.target_concurrency();
                                    let step = if cur > 64 {
                                        16
                                    } else if cur > 16 {
                                        8
                                    } else {
                                        2
                                    };
                                    eng.adjust_concurrency(-step);
                                }
                                KeyCode::Char('e') => {
                                    ui.errors_only = !ui.errors_only;
                                    ui.follow_tail = true;
                                }
                                KeyCode::Up | KeyCode::Char('k') => {
                                    ui.follow_tail = false;
                                    ui.log_scroll = ui.log_scroll.saturating_sub(1);
                                }
                                KeyCode::Down | KeyCode::Char('j') => {
                                    ui.log_scroll = ui.log_scroll.saturating_add(1);
                                }
                                KeyCode::Char('g') => {
                                    ui.follow_tail = false;
                                    ui.log_scroll = 0;
                                }
                                KeyCode::Char('G') => {
                                    ui.follow_tail = true;
                                }
                                _ => {}
                            }
                        }
                    }
                    ActiveTab::Files => match key.code {
                        KeyCode::Char('q') => {
                            if let Some(eng) = engine {
                                eng.stop();
                            }
                            break;
                        }
                        KeyCode::Esc => {
                            if !ui.file_viewer.filter_text.is_empty() {
                                ui.file_viewer.filter_text.clear();
                                ui.file_viewer.apply_filter();
                                ui.file_viewer.sync_preview();
                            } else if ui.file_viewer.focus == ViewerFocus::Preview {
                                ui.file_viewer.focus = ViewerFocus::FileList;
                            } else {
                                if let Some(eng) = engine {
                                    eng.stop();
                                }
                                break;
                            }
                        }
                        KeyCode::Char('p') | KeyCode::Char(' ') => {
                            if let Some(eng) = engine {
                                eng.frontier.toggle_pause();
                            }
                        }
                        KeyCode::Char('/') => {
                            ui.file_viewer.filter_editing = true;
                        }
                        KeyCode::Char('s') => {
                            ui.file_viewer.cycle_sort();
                        }
                        KeyCode::Char('r') => {
                            ui.file_viewer.reload_dir();
                        }
                        KeyCode::Char('o') => {
                            ui.file_viewer.jump_to_output_dir();
                        }
                        KeyCode::Up | KeyCode::Char('k') => match ui.file_viewer.focus {
                            ViewerFocus::FileList => ui.file_viewer.move_selection(-1),
                            ViewerFocus::Preview => ui.file_viewer.scroll_preview(-1),
                        },
                        KeyCode::Down | KeyCode::Char('j') => match ui.file_viewer.focus {
                            ViewerFocus::FileList => ui.file_viewer.move_selection(1),
                            ViewerFocus::Preview => ui.file_viewer.scroll_preview(1),
                        },
                        KeyCode::PageUp => ui.file_viewer.scroll_preview(-15),
                        KeyCode::PageDown => ui.file_viewer.scroll_preview(15),
                        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            ui.file_viewer.scroll_preview(-15);
                        }
                        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            ui.file_viewer.scroll_preview(15);
                        }
                        KeyCode::Char('g') => match ui.file_viewer.focus {
                            ViewerFocus::FileList => ui.file_viewer.select_first(),
                            ViewerFocus::Preview => ui.file_viewer.preview_scroll = 0,
                        },
                        KeyCode::Char('G') => match ui.file_viewer.focus {
                            ViewerFocus::FileList => ui.file_viewer.select_last(),
                            ViewerFocus::Preview => ui.file_viewer.scroll_preview(10_000),
                        },
                        KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                            if ui.file_viewer.focus == ViewerFocus::FileList {
                                ui.file_viewer.enter_selected();
                            }
                        }
                        KeyCode::Left | KeyCode::Char('h') => {
                            if ui.file_viewer.focus == ViewerFocus::Preview {
                                ui.file_viewer.focus = ViewerFocus::FileList;
                            } else {
                                ui.file_viewer.go_parent();
                            }
                        }
                        KeyCode::Backspace => {
                            ui.file_viewer.focus = ViewerFocus::FileList;
                            ui.file_viewer.go_parent();
                        }
                        _ => {}
                    },
                }
            }
        }
    }

    Ok(())
}

fn render_ui(
    f: &mut Frame,
    engine: Option<&Arc<CrawlerEngine>>,
    snap: Option<&StatsSnapshot>,
    ui: &mut TuiState,
) {
    let area = f.area();

    match ui.active_tab {
        ActiveTab::Crawler => {
            if let (Some(eng), Some(s)) = (engine, snap) {
                let chunks = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length(3), // Header + Tabs
                        Constraint::Length(5), // KPI cards
                        Constraint::Length(9), // Sparklines + Top hosts
                        Constraint::Min(6),    // Live log feed
                        Constraint::Length(1), // Footer keybindings
                    ])
                    .split(area);

                render_header(f, chunks[0], Some(eng), Some(s), ui.active_tab);
                render_kpis(f, chunks[1], eng, s, ui);
                render_middle(f, chunks[2], eng, ui);
                render_feed(f, chunks[3], eng, ui);
                render_footer(f, chunks[4], ui, true);
            }
        }
        ActiveTab::Files => {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3), // Header + Tabs
                    Constraint::Min(6),    // Folder/File Viewer split pane
                    Constraint::Length(1), // Footer keybindings
                ])
                .split(area);

            render_header(f, chunks[0], engine, snap, ui.active_tab);
            ui.file_viewer.render(f, chunks[1]);
            render_footer(f, chunks[2], ui, engine.is_some());
        }
    }
}

fn render_header(
    f: &mut Frame,
    area: Rect,
    engine: Option<&Arc<CrawlerEngine>>,
    snap: Option<&StatsSnapshot>,
    active_tab: ActiveTab,
) {
    let mut spans = vec![
        Span::styled(
            " GHAZGHKULL ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];

    // Tabs
    if engine.is_some() {
        let crawler_style = if active_tab == ActiveTab::Crawler {
            Style::default()
                .fg(Color::Black)
                .bg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let files_style = if active_tab == ActiveTab::Files {
            Style::default()
                .fg(Color::Black)
                .bg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        spans.push(Span::styled(" [1] Crawler ", crawler_style));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(" [2] Files ", files_style));
        spans.push(Span::raw("  "));
    } else {
        spans.push(Span::styled(
            " FILE VIEWER ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::raw("  "));
    }

    if let (Some(eng), Some(s)) = (engine, snap) {
        let (badge_text, badge_color) = if eng.frontier.is_completed() {
            (" ✓ COMPLETE ", Color::Green)
        } else if !eng.frontier.is_running() {
            (" ⏹ STOPPING ", Color::Red)
        } else if eng.frontier.is_paused() {
            (" ⏸ PAUSED ", Color::Yellow)
        } else {
            (" ● RUNNING ", Color::LightGreen)
        };

        let secs = s.elapsed_secs as u64;
        let elapsed_fmt = format!("{:02}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60);

        spans.extend([
            Span::styled(
                badge_text,
                Style::default()
                    .fg(Color::Black)
                    .bg(badge_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled("Target: ", Style::default().fg(Color::DarkGray)),
            Span::styled(&eng.cfg.start_url, Style::default().fg(Color::White)),
            Span::raw("  "),
            Span::styled("Time: ", Style::default().fg(Color::DarkGray)),
            Span::styled(elapsed_fmt, Style::default().fg(Color::Cyan)),
            Span::raw("  "),
            Span::styled("Conc: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{}/{}", eng.frontier.target_concurrency(), eng.cfg.per_host),
                Style::default().fg(Color::Yellow),
            ),
        ]);
        if active_tab == ActiveTab::Files {
            spans.extend([
                Span::raw("  "),
                Span::styled(
                    format!("({} crawled)", format_num(s.total_crawled)),
                    Style::default().fg(Color::LightGreen),
                ),
            ]);
        }
    } else {
        spans.push(Span::styled(
            "Browse & preview crawl outputs without starting a crawl",
            Style::default().fg(Color::Gray),
        ));
    }

    let header = Paragraph::new(Line::from(spans)).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(header, area);
}

fn render_kpis(
    f: &mut Frame,
    area: Rect,
    engine: &Arc<CrawlerEngine>,
    snap: &StatsSnapshot,
    ui: &TuiState,
) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(25),
            Constraint::Percentage(25),
            Constraint::Percentage(25),
            Constraint::Percentage(25),
        ])
        .split(area);

    // Card 1: Throughput
    let crawl_lines = vec![
        Line::from(vec![
            Span::styled("Crawled: ", Style::default().fg(Color::Gray)),
            Span::styled(
                format_num(snap.total_crawled),
                Style::default()
                    .fg(Color::LightCyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" ({} HTML)", format_num(snap.html_pages)),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        Line::from(vec![
            Span::styled("Rate:    ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!("{:.1}/s", ui.inst_pages_per_sec),
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" (avg {:.1}/s)", snap.avg_pages_per_sec),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        Line::from(vec![
            Span::styled("Latency: ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!("{:.0} ms avg", snap.avg_latency_ms),
                Style::default().fg(Color::White),
            ),
        ]),
    ];
    f.render_widget(
        Paragraph::new(crawl_lines).block(
            Block::default()
                .title(" Throughput ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        cols[0],
    );

    // Card 2: Discovery & Frontier
    let dropped = engine.frontier.dropped_overflow();
    let seen_line = if dropped > 0 {
        Line::from(vec![
            Span::styled("Hosts:   ", Style::default().fg(Color::Gray)),
            Span::styled(
                format_num(engine.frontier.total_unique_hosts()),
                Style::default().fg(Color::Gray),
            ),
            Span::styled(
                format!(" (drop {})", format_num(dropped)),
                Style::default().fg(Color::LightRed),
            ),
        ])
    } else {
        Line::from(vec![
            Span::styled("Seen:    ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!(
                    "{} unique hosts",
                    format_num(engine.frontier.total_unique_hosts())
                ),
                Style::default().fg(Color::Gray),
            ),
        ])
    };
    let disc_lines = vec![
        Line::from(vec![
            Span::styled("Links:   ", Style::default().fg(Color::Gray)),
            Span::styled(
                format_num(snap.total_discovered),
                Style::default()
                    .fg(Color::LightYellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" ({:.0}/s)", ui.inst_links_per_sec),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        Line::from(vec![
            Span::styled("Queue:   ", Style::default().fg(Color::Gray)),
            Span::styled(
                format_num(snap.queued),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" ({} hosts)", snap.active_hosts),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        seen_line,
    ];
    f.render_widget(
        Paragraph::new(disc_lines).block(
            Block::default()
                .title(" Frontier & Discovery ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow)),
        ),
        cols[1],
    );

    // Card 3: Workers Gauge & Bandwidth
    let w_block = Block::default()
        .title(" Workers & Bandwidth ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Green));
    let w_inner = w_block.inner(cols[2]);
    f.render_widget(w_block, cols[2]);

    let w_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(2)])
        .split(w_inner);

    let target = engine.frontier.target_concurrency().max(1);
    let ratio = (snap.in_flight as f64 / target as f64).clamp(0.0, 1.0);
    let gauge = Gauge::default()
        .gauge_style(Style::default().fg(Color::LightGreen).bg(Color::DarkGray))
        .ratio(ratio)
        .label(format!("In-flight: {}/{}", snap.in_flight, target));
    f.render_widget(gauge, w_rows[0]);

    let mb_total = snap.bytes_downloaded as f64 / (1024.0 * 1024.0);
    let bw_lines = vec![
        Line::from(vec![
            Span::styled("Data: ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!("{:.2} MB", mb_total),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" ({:.2} MB/s)", ui.inst_mb_per_sec),
                Style::default().fg(Color::LightGreen),
            ),
        ]),
        Line::from(vec![
            Span::styled("Avg:  ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!("{:.2} MB/s", snap.avg_mb_per_sec),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
    ];
    f.render_widget(Paragraph::new(bw_lines), w_rows[1]);

    // Card 4: HTTP Status
    let status_lines = vec![
        Line::from(vec![
            Span::styled("2xx: ", Style::default().fg(Color::Green)),
            Span::styled(
                format!("{:<7} ", format_num(snap.http_2xx)),
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("3xx: ", Style::default().fg(Color::Cyan)),
            Span::styled(format_num(snap.http_3xx), Style::default().fg(Color::Cyan)),
        ]),
        Line::from(vec![
            Span::styled("4xx: ", Style::default().fg(Color::Yellow)),
            Span::styled(
                format!("{:<7} ", format_num(snap.http_4xx)),
                Style::default().fg(Color::LightYellow),
            ),
            Span::styled("5xx: ", Style::default().fg(Color::Red)),
            Span::styled(
                format_num(snap.http_5xx),
                Style::default().fg(Color::LightRed),
            ),
        ]),
        Line::from(vec![
            Span::styled("Err: ", Style::default().fg(Color::Magenta)),
            Span::styled(
                format!("{:<7} ", format_num(snap.errors)),
                Style::default().fg(Color::LightMagenta),
            ),
            Span::styled("Ret: ", Style::default().fg(Color::DarkGray)),
            Span::styled(format_num(snap.retried), Style::default().fg(Color::Gray)),
        ]),
    ];
    f.render_widget(
        Paragraph::new(status_lines).block(
            Block::default()
                .title(" HTTP Status ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Magenta)),
        ),
        cols[3],
    );
}

fn render_middle(f: &mut Frame, area: Rect, engine: &Arc<CrawlerEngine>, ui: &TuiState) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
        .split(area);

    let spark_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(cols[0]);

    let pages_data: Vec<u64> = ui.pages_history.iter().copied().collect();
    let max_p = pages_data.iter().copied().max().unwrap_or(1).max(1);
    let pages_spark = Sparkline::default()
        .block(
            Block::default()
                .title(format!(
                    " Pages/sec (now {:.1} | peak {}) ",
                    ui.inst_pages_per_sec, max_p
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
        )
        .data(&pages_data)
        .style(Style::default().fg(Color::LightCyan));
    f.render_widget(pages_spark, spark_rows[0]);

    let links_data: Vec<u64> = ui.links_history.iter().copied().collect();
    let max_l = links_data.iter().copied().max().unwrap_or(1).max(1);
    let links_spark = Sparkline::default()
        .block(
            Block::default()
                .title(format!(
                    " Links/sec (now {:.0} | peak {}) ",
                    ui.inst_links_per_sec, max_l
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
        )
        .data(&links_data)
        .style(Style::default().fg(Color::LightYellow));
    f.render_widget(links_spark, spark_rows[1]);

    let top_hosts = engine.stats.top_hosts(7);
    let header = Row::new(vec!["Host", "Crawled", "Act", "Links", "Err", "MB"]).style(
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row> = top_hosts
        .into_iter()
        .map(|h| {
            let err_style = if h.errors > 0 {
                Style::default().fg(Color::LightRed)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let act_style = if h.in_flight > 0 {
                Style::default().fg(Color::LightGreen)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            Row::new(vec![
                Cell::from(h.host),
                Cell::from(format_num(h.crawled)),
                Cell::from(format!("{}/{}", h.in_flight, engine.cfg.per_host)).style(act_style),
                Cell::from(format_num(h.links_found)),
                Cell::from(format_num(h.errors)).style(err_style),
                Cell::from(format!("{:.1}", h.bytes as f64 / (1024.0 * 1024.0))),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Min(18),
            Constraint::Length(8),
            Constraint::Length(6),
            Constraint::Length(8),
            Constraint::Length(5),
            Constraint::Length(6),
        ],
    )
    .header(header)
    .block(
        Block::default()
            .title(" Top Hosts ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(table, cols[1]);
}

fn render_feed(f: &mut Frame, area: Rect, engine: &Arc<CrawlerEngine>, ui: &mut TuiState) {
    let mut events = engine.stats.recent_events();
    if ui.errors_only {
        events.retain(|e| e.error.is_some() || e.status.map(|s| s >= 400).unwrap_or(false));
    }

    let inner_height = area.height.saturating_sub(2) as usize;
    let total = events.len();
    let max_scroll = total.saturating_sub(inner_height);

    if ui.follow_tail {
        ui.log_scroll = max_scroll;
    } else if ui.log_scroll > max_scroll {
        ui.log_scroll = max_scroll;
        ui.follow_tail = true;
    }

    let items: Vec<ListItem> = events
        .iter()
        .skip(ui.log_scroll)
        .take(inner_height.max(1))
        .map(|e| {
            let (code_str, code_color) = match (e.status, &e.error) {
                (Some(s), None) if (200..300).contains(&s) => (format!(" {s} "), Color::LightGreen),
                (Some(s), None) if (300..400).contains(&s) => (format!(" {s} "), Color::Cyan),
                (Some(s), None) if (400..500).contains(&s) => (format!(" {s} "), Color::Yellow),
                (Some(s), _) => (format!(" {s} "), Color::LightRed),
                (None, _) => (" ERR ".to_string(), Color::LightMagenta),
            };

            let mut spans = vec![
                Span::styled(
                    format!("{:>6.1}s ", e.elapsed_secs),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    code_str,
                    Style::default()
                        .fg(Color::Black)
                        .bg(code_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" {:>4}ms ", e.latency_ms),
                    Style::default().fg(Color::Gray),
                ),
            ];

            if let Some(ref err) = e.error {
                spans.push(Span::styled(&e.url, Style::default().fg(Color::White)));
                spans.push(Span::styled(
                    format!("  -> {}", err),
                    Style::default().fg(Color::LightRed),
                ));
            } else {
                spans.push(Span::styled(
                    format!("{:>4}L {:>5.1}K  ", e.links_found, e.bytes as f64 / 1024.0),
                    Style::default().fg(Color::DarkGray),
                ));
                spans.push(Span::styled(&e.url, Style::default().fg(Color::White)));
            }

            ListItem::new(Line::from(spans))
        })
        .collect();

    let mode_label = if ui.errors_only {
        " Live Feed [ERRORS ONLY] "
    } else {
        " Live Activity Feed "
    };
    let list = List::new(items).block(
        Block::default()
            .title(mode_label)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(list, area);
}

fn render_footer(f: &mut Frame, area: Rect, ui: &TuiState, has_crawler: bool) {
    let key_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let line = match ui.active_tab {
        ActiveTab::Crawler => {
            let filter_txt = if ui.errors_only { "All" } else { "Errors" };
            Line::from(vec![
                Span::styled(" [q]", key_style),
                Span::raw(" Quit  "),
                Span::styled("[Tab/2/f]", key_style),
                Span::raw(" Files  "),
                Span::styled("[Space/p]", key_style),
                Span::raw(" Pause  "),
                Span::styled("[+/-]", key_style),
                Span::raw(" Conc  "),
                Span::styled("[e]", key_style),
                Span::raw(format!(" {filter_txt}  ")),
                Span::styled("[↑/↓/g/G]", key_style),
                Span::raw(" Scroll"),
            ])
        }
        ActiveTab::Files => {
            let mut spans = vec![
                Span::styled(" [q]", key_style),
                Span::raw(" Quit  "),
            ];
            if has_crawler {
                spans.extend([
                    Span::styled("[Tab/1]", key_style),
                    Span::raw(" Crawler  "),
                ]);
            }
            spans.extend([
                Span::styled("[↑/↓]", key_style),
                Span::raw(" Nav  "),
                Span::styled("[Enter/→]", key_style),
                Span::raw(" Open/Preview  "),
                Span::styled("[←/Bksp]", key_style),
                Span::raw(" Back/Up  "),
                Span::styled("[PgUp/Dn]", key_style),
                Span::raw(" Scroll  "),
                Span::styled("[/]", key_style),
                Span::raw(" Filter  "),
                Span::styled("[s]", key_style),
                Span::raw(" Sort  "),
                Span::styled("[r]", key_style),
                Span::raw(" Reload  "),
                Span::styled("[o]", key_style),
                Span::raw(" Outputs"),
            ]);
            Line::from(spans)
        }
    };
    f.render_widget(Paragraph::new(line), area);
}

#[cfg(test)]
pub fn render_snapshot_for_test(
    f: &mut Frame,
    engine: Option<&Arc<CrawlerEngine>>,
    tab: ActiveTab,
    browse_dir: PathBuf,
) {
    let snap = engine.map(|eng| {
        eng.stats.snapshot(
            eng.frontier.in_flight(),
            eng.frontier.queued(),
            eng.frontier.active_hosts(),
        )
    });
    let mut ui = TuiState::new(TuiLaunchConfig {
        initial_tab: tab,
        browse_dir,
    });
    render_ui(f, engine, snap.as_ref(), &mut ui);
}

fn format_num(n: usize) -> String {
    if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}
