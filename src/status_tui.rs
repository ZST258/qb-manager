//! Interactive `qb status` dashboard.
//!
//! The renderer consumes a presentation-only [`StatusViewModel`]. It has no
//! dependency on qBittorrent, SQLite, or archive telemetry types, which keeps
//! collection/retry policy in the command layer and makes the dashboard easy
//! to exercise with `ratatui::backend::TestBackend`.

use std::future::Future;
use std::io::{self, IsTerminal, Stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use crossterm::cursor::{Hide, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, Wrap};
use ratatui::{Frame, Terminal};
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

use crate::cli_ui::truncate_width;

const WIDE_WIDTH: u16 = 105;
const MEDIUM_WIDTH: u16 = 70;

/// A source-independent view model for the status dashboard.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct StatusViewModel {
    pub instance: String,
    pub mode: String,
    /// Preformatted local timestamp (or relative time) for the last snapshot.
    pub generated_at: String,
    pub qbittorrent: ConnectionView,
    pub torrents: TorrentSummaryView,
    pub jobs: JobSummaryView,
    pub archive: ArchivePipelineView,
    pub libraries: Vec<LibraryView>,
    pub issues: Vec<IssueView>,
    /// Total before the collector truncates `issues`.
    pub issue_total: usize,
    pub telegram: TransportView,
    pub database_ready: bool,
    pub quiescent: bool,
    /// Marks the aggregate snapshot stale. Individual sources may also report
    /// stale state in their own detail fields.
    pub stale: bool,
    pub stale_detail: Option<String>,
}

impl StatusViewModel {
    /// Preserve the last successful snapshot and mark it stale after a refresh
    /// failure. Pass only an already-redacted operator-facing error.
    pub fn record_refresh_error(&mut self, detail: impl AsRef<str>) {
        self.stale = true;
        self.stale_detail = Some(clean_single_line(detail.as_ref(), 180));
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ConnectionView {
    pub connected: bool,
    pub version: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TorrentSummaryView {
    pub total: usize,
    pub managed: usize,
    pub downloading: usize,
    pub seeding: usize,
    pub archive_ready: usize,
    pub errors: usize,
    pub download_speed_bytes_sec: u64,
    pub upload_speed_bytes_sec: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct JobSummaryView {
    pub hooks: usize,
    pub archives: usize,
    pub notifications: usize,
    pub executing_actions: usize,
    pub legacy_needs_attention: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ArchivePipelineView {
    pub queued: usize,
    pub running: usize,
    pub waiting: usize,
    pub retrying: usize,
    pub failed: usize,
    pub completed_recently: usize,
    pub items: Vec<ArchiveActivityView>,
    /// Total before the collector truncates `items`.
    pub total_items: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ArchiveActivityView {
    pub job_id: String,
    pub name: String,
    pub library: String,
    /// Durable safety phase, for example `detached` or `optimized`.
    pub phase: String,
    /// Fine-grained operation, for example `faststart_remux`.
    pub operation: String,
    pub state: ActivityState,
    pub progress: ProgressView,
    pub current_file: Option<String>,
    pub detail: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ActivityState {
    Queued,
    #[default]
    Running,
    Waiting,
    Retrying,
    Failed,
    Completed,
}

impl ActivityState {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Queued => "QUEUED",
            Self::Running => "ACTIVE",
            Self::Waiting => "WAITING",
            Self::Retrying => "RETRY",
            Self::Failed => "FAILED",
            Self::Completed => "DONE",
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProgressView {
    pub files_done: u64,
    pub files_total: Option<u64>,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
}

impl ProgressView {
    pub fn ratio(&self) -> Option<f64> {
        if let Some(total) = self.bytes_total.filter(|total| *total > 0) {
            return Some((self.bytes_done as f64 / total as f64).clamp(0.0, 1.0));
        }
        self.files_total
            .filter(|total| *total > 0)
            .map(|total| (self.files_done as f64 / total as f64).clamp(0.0, 1.0))
    }

    pub fn label(&self) -> String {
        if let Some(total) = self.bytes_total.filter(|total| *total > 0) {
            let percent = self.bytes_done.min(total) as f64 * 100.0 / total as f64;
            return format!(
                "{percent:>3.0}% {} / {}",
                human_bytes(self.bytes_done),
                human_bytes(total)
            );
        }
        if let Some(total) = self.files_total.filter(|total| *total > 0) {
            let percent = self.files_done.min(total) as f64 * 100.0 / total as f64;
            return format!("{percent:>3.0}% {} / {} files", self.files_done, total);
        }
        if self.bytes_done > 0 {
            return human_bytes(self.bytes_done);
        }
        if self.files_done > 0 {
            return format!("{} files", self.files_done);
        }
        "—".to_owned()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LibraryView {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub active: bool,
    pub enabled: bool,
    pub archive_enabled: bool,
    pub health: HealthState,
    pub health_detail: Option<String>,
    pub index_state: String,
    pub entries: u64,
    pub used_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub stale: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum HealthState {
    Healthy,
    Degraded,
    Offline,
    #[default]
    Unknown,
}

impl HealthState {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Healthy => "HEALTHY",
            Self::Degraded => "DEGRADED",
            Self::Offline => "OFFLINE",
            Self::Unknown => "UNKNOWN",
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IssueView {
    pub source: String,
    pub summary: String,
    pub level: IssueLevel,
    pub state: String,
    pub retry_at: Option<String>,
    pub occurred_at: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum IssueLevel {
    #[default]
    Info,
    Warning,
    Error,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TransportView {
    /// `disabled`, `polling`, or `webhook`.
    pub mode: String,
    /// `healthy`, `degraded`, `offline`, or an implementation-specific state.
    pub state: String,
    /// Registration health such as `registered`, `mismatch`, or `retrying`.
    pub registration_state: String,
    pub queued_updates: usize,
    pub remote_pending: usize,
    pub detail: Option<String>,
}

/// Interactive dashboard settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusTuiConfig {
    pub refresh_interval: Duration,
    pub event_poll_interval: Duration,
    /// Whether semantic colors are rendered. Alternate-screen control still
    /// requires terminal escape sequences even when this is false.
    pub color: bool,
}

impl Default for StatusTuiConfig {
    fn default() -> Self {
        Self {
            refresh_interval: Duration::from_secs(1),
            event_poll_interval: Duration::from_millis(100),
            color: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiExit {
    QuitKey,
    CtrlC,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusControl {
    Quit(TuiExit),
    Redraw,
}

/// True when stdin/stdout can support the interactive status dashboard.
pub fn interactive_status_available() -> bool {
    io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && !std::env::var("TERM").is_ok_and(|term| term.eq_ignore_ascii_case("dumb"))
}

/// Convert one crossterm event into a dashboard control.
pub fn control_from_event(event: Event) -> Option<StatusControl> {
    match event {
        Event::Resize(_, _) => Some(StatusControl::Redraw),
        Event::Key(key) if is_key_press(&key) => match key.code {
            KeyCode::Char('q' | 'Q')
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                Some(StatusControl::Quit(TuiExit::QuitKey))
            }
            KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                Some(StatusControl::Quit(TuiExit::CtrlC))
            }
            _ => None,
        },
        _ => None,
    }
}

fn is_key_press(key: &KeyEvent) -> bool {
    matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
}

/// Run the interactive status dashboard until `q`, `Q`, or Ctrl+C.
///
/// `refresh` may perform asynchronous qB/SQLite/catalog collection. If it
/// fails, the last good snapshot remains visible and is marked `STALE`. The
/// error passed to this function must already be safe to display; collectors
/// should redact URLs, tokens, and absolute paths before returning it.
pub async fn run_status_tui<F, Fut>(
    initial: StatusViewModel,
    config: StatusTuiConfig,
    mut refresh: F,
) -> Result<TuiExit>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<StatusViewModel>>,
{
    if !interactive_status_available() {
        bail!("interactive status requires terminal stdin/stdout and TERM != dumb");
    }
    if config.refresh_interval.is_zero() {
        bail!("status refresh interval must be greater than zero");
    }

    let mut terminal = TerminalSession::enter()?;
    let mut events = EventPump::start(config.event_poll_interval);
    let mut view = initial;
    terminal.draw(&view, config.color)?;

    let mut ticker = tokio::time::interval(config.refresh_interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // `interval` ticks immediately; the caller already supplied the initial
    // snapshot, so wait one complete interval before collecting again.
    ticker.tick().await;

    loop {
        tokio::select! {
            maybe_event = events.recv() => {
                match decode_pump_event(maybe_event)? {
                    Some(StatusControl::Quit(exit)) => return Ok(exit),
                    Some(StatusControl::Redraw) => terminal.draw(&view, config.color)?,
                    None => bail!("terminal event reader stopped unexpectedly"),
                }
            }
            _ = ticker.tick() => {
                let next = refresh();
                tokio::pin!(next);
                loop {
                    tokio::select! {
                        result = &mut next => {
                            match result {
                                Ok(refreshed) => view = refreshed,
                                Err(error) => view.record_refresh_error(format!("{error:#}")),
                            }
                            terminal.draw(&view, config.color)?;
                            break;
                        }
                        maybe_event = events.recv() => {
                            match decode_pump_event(maybe_event)? {
                                Some(StatusControl::Quit(exit)) => return Ok(exit),
                                Some(StatusControl::Redraw) => terminal.draw(&view, config.color)?,
                                None => bail!("terminal event reader stopped unexpectedly"),
                            }
                        }
                    }
                }
            }
        }
    }
}

fn decode_pump_event(
    event: Option<std::result::Result<StatusControl, String>>,
) -> Result<Option<StatusControl>> {
    match event {
        Some(Ok(control)) => Ok(Some(control)),
        Some(Err(error)) => Err(anyhow!("read terminal event: {error}")),
        None => Ok(None),
    }
}

/// Render the dashboard using its full semantic palette.
pub fn render_status(frame: &mut Frame<'_>, view: &StatusViewModel) {
    render_status_with_color(frame, view, true);
}

/// Render the dashboard, optionally suppressing all semantic colors.
pub fn render_status_with_color(frame: &mut Frame<'_>, view: &StatusViewModel, color: bool) {
    let palette = Palette::new(color);
    let area = frame.area();
    frame.render_widget(
        Block::default().style(Style::default().bg(palette.background)),
        area,
    );

    if area.width < 44 || area.height < 16 {
        render_tiny(frame, area, view, palette);
    } else if area.width >= WIDE_WIDTH {
        render_wide(frame, area, view, palette);
    } else if area.width >= MEDIUM_WIDTH {
        render_medium(frame, area, view, palette);
    } else {
        render_narrow(frame, area, view, palette);
    }
}

fn render_wide(frame: &mut Frame<'_>, area: Rect, view: &StatusViewModel, palette: Palette) {
    let regions = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(5),
        Constraint::Min(10),
        Constraint::Length(1),
    ])
    .split(area);
    render_header(frame, regions[0], view, palette, false);
    render_metric_grid(frame, regions[1], view, 4, palette);

    let columns = Layout::horizontal([Constraint::Percentage(66), Constraint::Percentage(34)])
        .spacing(1)
        .split(regions[2]);
    render_archive_pipeline(frame, columns[0], &view.archive, palette);
    let side = Layout::vertical([Constraint::Percentage(52), Constraint::Percentage(48)])
        .split(columns[1]);
    render_libraries(frame, side[0], &view.libraries, palette);
    render_issues(frame, side[1], &view.issues, view.issue_total, palette);
    render_footer(frame, regions[3], palette);
}

fn render_medium(frame: &mut Frame<'_>, area: Rect, view: &StatusViewModel, palette: Palette) {
    let regions = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(10),
        Constraint::Percentage(48),
        Constraint::Min(7),
        Constraint::Length(1),
    ])
    .split(area);
    render_header(frame, regions[0], view, palette, false);
    render_metric_grid(frame, regions[1], view, 2, palette);
    render_archive_pipeline(frame, regions[2], &view.archive, palette);
    let lower = Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
        .spacing(1)
        .split(regions[3]);
    render_libraries(frame, lower[0], &view.libraries, palette);
    render_issues(frame, lower[1], &view.issues, view.issue_total, palette);
    render_footer(frame, regions[4], palette);
}

fn render_narrow(frame: &mut Frame<'_>, area: Rect, view: &StatusViewModel, palette: Palette) {
    let regions = Layout::vertical([
        Constraint::Length(4),
        Constraint::Length(7),
        Constraint::Percentage(48),
        Constraint::Percentage(24),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .split(area);
    render_header(frame, regions[0], view, palette, true);
    render_compact_summary(frame, regions[1], view, palette);
    render_archive_pipeline(frame, regions[2], &view.archive, palette);
    render_libraries(frame, regions[3], &view.libraries, palette);
    render_issues(frame, regions[4], &view.issues, view.issue_total, palette);
    render_footer(frame, regions[5], palette);
}

fn render_tiny(frame: &mut Frame<'_>, area: Rect, view: &StatusViewModel, palette: Palette) {
    let regions = Layout::vertical([
        Constraint::Length(4),
        Constraint::Length(5),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .split(area);
    render_header(frame, regions[0], view, palette, true);
    render_compact_summary(frame, regions[1], view, palette);
    render_archive_pipeline(frame, regions[2], &view.archive, palette);
    render_footer(frame, regions[3], palette);
}

fn render_header(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &StatusViewModel,
    palette: Palette,
    compact: bool,
) {
    let mode = if view.mode.is_empty() {
        "UNKNOWN"
    } else {
        view.mode.as_str()
    };
    let mode_style = if mode.eq_ignore_ascii_case("active") {
        palette.success_style()
    } else {
        palette.warning_style()
    };
    let mut top = vec![
        Span::styled("QB", palette.title_style()),
        Span::styled(" / ", palette.muted_style()),
        Span::styled(
            "ARCHIVE CONTROL",
            palette.archive_style().add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(format!("● {}", mode.to_ascii_uppercase()), mode_style),
    ];
    if view.stale {
        top.extend([
            Span::raw("  "),
            Span::styled(
                "! STALE",
                palette.warning_style().add_modifier(Modifier::BOLD),
            ),
        ]);
    }

    let instance = if view.instance.is_empty() {
        "unnamed"
    } else {
        view.instance.as_str()
    };
    let mut detail = vec![
        Span::styled(clean_single_line(instance, 48), palette.primary_style()),
        Span::styled("  ·  ", palette.muted_style()),
        Span::styled(
            if view.generated_at.is_empty() {
                "waiting for first snapshot".to_owned()
            } else {
                format!("updated {}", view.generated_at)
            },
            palette.muted_style(),
        ),
    ];
    if !compact {
        if let Some(stale) = view.stale_detail.as_deref() {
            detail.extend([
                Span::styled("  ·  ", palette.muted_style()),
                Span::styled(clean_single_line(stale, 80), palette.warning_style()),
            ]);
        }
    }

    let widget = Paragraph::new(vec![Line::from(top), Line::from(detail)]).block(
        Block::default()
            .borders(Borders::BOTTOM)
            .border_style(palette.border_style()),
    );
    frame.render_widget(widget, area);
}

fn render_metric_grid(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &StatusViewModel,
    columns: usize,
    palette: Palette,
) {
    let cards = metric_cards(view, palette);
    if columns == 4 {
        let regions = Layout::horizontal([Constraint::Ratio(1, 4); 4])
            .spacing(1)
            .split(area);
        for (index, card) in cards.into_iter().enumerate() {
            render_metric_card(frame, regions[index], card, palette);
        }
        return;
    }

    let rows = Layout::vertical([Constraint::Ratio(1, 2); 2])
        .spacing(1)
        .split(area);
    for (row_index, row) in rows.iter().enumerate() {
        let regions = Layout::horizontal([Constraint::Ratio(1, 2); 2])
            .spacing(1)
            .split(*row);
        for (column_index, region) in regions.iter().enumerate() {
            let index = row_index * 2 + column_index;
            render_metric_card(frame, *region, cards[index].clone(), palette);
        }
    }
}

#[derive(Clone)]
struct MetricCard<'a> {
    title: &'a str,
    main: Line<'static>,
    detail: Line<'static>,
    extra: Option<Line<'static>>,
}

fn metric_cards(view: &StatusViewModel, palette: Palette) -> [MetricCard<'static>; 4] {
    let connection_style = if view.qbittorrent.connected {
        palette.success_style()
    } else {
        palette.error_style()
    };
    let connection = if view.qbittorrent.connected {
        "● CONNECTED"
    } else {
        "× OFFLINE"
    };
    let qb_detail = view
        .qbittorrent
        .version
        .as_deref()
        .map(|version| format!("qB {version}"))
        .or_else(|| view.qbittorrent.detail.clone())
        .unwrap_or_else(|| "version unavailable".to_owned());
    let t = &view.torrents;
    let j = &view.jobs;
    let telegram_state = if view.telegram.mode.is_empty() {
        "disabled".to_owned()
    } else if view.telegram.state.is_empty() {
        view.telegram.mode.clone()
    } else {
        let registration = if view.telegram.registration_state.is_empty()
            || view.telegram.registration_state == "disabled"
        {
            String::new()
        } else {
            format!("/{}", view.telegram.registration_state)
        };
        format!(
            "{} {}{}",
            view.telegram.mode, view.telegram.state, registration
        )
    };
    [
        MetricCard {
            title: "CONNECTION",
            main: Line::from(Span::styled(connection, connection_style)),
            detail: Line::from(Span::styled(qb_detail, palette.muted_style())),
            extra: None,
        },
        MetricCard {
            title: "TORRENTS",
            main: Line::from(vec![
                Span::styled(t.managed.to_string(), palette.primary_style()),
                Span::styled(
                    format!(" managed / {} total", t.total),
                    palette.muted_style(),
                ),
            ]),
            detail: Line::from(vec![
                Span::styled(format!("↓{}", t.downloading), palette.transfer_style()),
                Span::styled(format!("  ↑{}", t.seeding), palette.success_style()),
                Span::styled(format!("  ▶{}", t.archive_ready), palette.archive_style()),
                Span::styled(format!("  ×{}", t.errors), palette.error_style()),
            ]),
            extra: None,
        },
        MetricCard {
            title: "TRANSFER",
            main: Line::from(vec![
                Span::styled(
                    format!("↓ {}/s", human_bytes(t.download_speed_bytes_sec)),
                    palette.transfer_style(),
                ),
                Span::styled("  ", Style::default()),
                Span::styled(
                    format!("↑ {}/s", human_bytes(t.upload_speed_bytes_sec)),
                    palette.success_style(),
                ),
            ]),
            detail: Line::from(Span::styled(
                format!("{} downloading · {} seeding", t.downloading, t.seeding),
                palette.muted_style(),
            )),
            extra: None,
        },
        MetricCard {
            title: "WORK QUEUE",
            main: Line::from(vec![
                Span::styled(
                    format!("◆ {} queued", view.archive.queued),
                    palette.queue_style(),
                ),
                Span::styled(
                    format!("  ▶ {} active", view.archive.running),
                    palette.archive_style(),
                ),
            ]),
            detail: if let Some(detail) = view.telegram.detail.as_deref() {
                Line::from(Span::styled(
                    format!("TG! {}", clean_single_line(detail, 48)),
                    palette.warning_style(),
                ))
            } else {
                Line::from(vec![
                    Span::styled(
                        format!("{} hooks · {} actions", j.hooks, j.executing_actions),
                        palette.muted_style(),
                    ),
                    Span::styled(
                        if view.database_ready {
                            " · DB ●"
                        } else {
                            " · DB ×"
                        },
                        if view.database_ready {
                            palette.success_style()
                        } else {
                            palette.error_style()
                        },
                    ),
                    Span::styled(
                        if view.quiescent {
                            " · QUIESCENT"
                        } else {
                            " · BUSY"
                        },
                        if view.quiescent {
                            palette.success_style()
                        } else {
                            palette.warning_style()
                        },
                    ),
                ])
            },
            extra: Some(Line::from(Span::styled(
                format!(
                    "TG {}/{} queued · {telegram_state}",
                    view.telegram.queued_updates, view.telegram.remote_pending
                ),
                if view.telegram.state.eq_ignore_ascii_case("healthy")
                    || view.telegram.mode.eq_ignore_ascii_case("disabled")
                {
                    palette.success_style()
                } else {
                    palette.warning_style()
                },
            ))),
        },
    ]
}

fn render_metric_card(frame: &mut Frame<'_>, area: Rect, card: MetricCard<'_>, palette: Palette) {
    let mut lines = vec![card.main, card.detail];
    if let Some(extra) = card.extra {
        lines.push(extra);
    }
    let widget = Paragraph::new(lines)
        .block(panel(card.title, palette))
        .wrap(Wrap { trim: true });
    frame.render_widget(widget, area);
}

fn render_compact_summary(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &StatusViewModel,
    palette: Palette,
) {
    let t = &view.torrents;
    let connected = if view.qbittorrent.connected {
        Span::styled("● qB connected", palette.success_style())
    } else {
        Span::styled("× qB offline", palette.error_style())
    };
    let lines = vec![
        Line::from(vec![
            connected,
            Span::styled(
                format!("  ·  {} managed", t.managed),
                palette.primary_style(),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                format!("↓ {}/s", human_bytes(t.download_speed_bytes_sec)),
                palette.transfer_style(),
            ),
            Span::styled(
                format!("  ↑ {}/s", human_bytes(t.upload_speed_bytes_sec)),
                palette.success_style(),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                format!("◆ {} queued", view.archive.queued),
                palette.queue_style(),
            ),
            Span::styled(
                format!("  ▶ {} active", view.archive.running),
                palette.archive_style(),
            ),
            Span::styled(
                format!("  × {} failed", view.archive.failed),
                palette.error_style(),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                if view.database_ready {
                    "● DB"
                } else {
                    "× DB"
                },
                if view.database_ready {
                    palette.success_style()
                } else {
                    palette.error_style()
                },
            ),
            Span::styled(
                format!(
                    "  ·  TG {}/{} queued · {} {}{}{}",
                    view.telegram.queued_updates,
                    view.telegram.remote_pending,
                    if view.telegram.mode.is_empty() {
                        "disabled"
                    } else {
                        view.telegram.mode.as_str()
                    },
                    view.telegram.state,
                    if view.telegram.registration_state.is_empty()
                        || view.telegram.registration_state == "disabled"
                    {
                        String::new()
                    } else {
                        format!("/{}", view.telegram.registration_state)
                    },
                    view.telegram
                        .detail
                        .as_deref()
                        .map(|detail| format!(" · {}", clean_single_line(detail, 40)))
                        .unwrap_or_default(),
                ),
                palette.muted_style(),
            ),
        ]),
    ];
    frame.render_widget(Paragraph::new(lines).block(panel("LIVE", palette)), area);
}

fn render_archive_pipeline(
    frame: &mut Frame<'_>,
    area: Rect,
    archive: &ArchivePipelineView,
    palette: Palette,
) {
    let pipeline_total = archive.total_items.max(archive.items.len());
    let block = panel_owned(
        format!(
            "ARCHIVE PIPELINE {pipeline_total} · {} DONE / 24H",
            archive.completed_recently
        ),
        palette,
    )
    .border_style(palette.archive_style());
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let rail = Line::from(vec![
        Span::styled(
            format!("▶ {} ACTIVE", archive.running),
            palette.archive_style(),
        ),
        Span::styled(" ━ ", palette.border_style()),
        Span::styled(
            format!("◆ {} QUEUED", archive.queued),
            palette.queue_style(),
        ),
        Span::styled(" ━ ", palette.border_style()),
        Span::styled(
            format!("! {} WAIT", archive.waiting + archive.retrying),
            palette.warning_style(),
        ),
        Span::styled(" ━ ", palette.border_style()),
        Span::styled(
            format!("× {} FAILED", archive.failed),
            palette.error_style(),
        ),
    ]);
    let regions = Layout::vertical([Constraint::Length(2), Constraint::Min(1)]).split(inner);
    frame.render_widget(Paragraph::new(rail).wrap(Wrap { trim: true }), regions[0]);

    if archive.items.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("● ", palette.success_style()),
                Span::styled("No archive work is active", palette.muted_style()),
            ]))
            .alignment(Alignment::Center),
            regions[1],
        );
        return;
    }

    if regions[1].width < 62 {
        render_compact_activities(frame, regions[1], archive, palette);
    } else {
        render_activity_table(frame, regions[1], archive, palette);
    }
}

fn render_activity_table(
    frame: &mut Frame<'_>,
    area: Rect,
    archive: &ArchivePipelineView,
    palette: Palette,
) {
    let available_rows = area.height.saturating_sub(1) as usize;
    let rows = archive.items.iter().take(available_rows).map(|activity| {
        let identity = if activity.name.is_empty() {
            short_job_id(&activity.job_id)
        } else {
            clean_single_line(&activity.name, 24)
        };
        let operation = activity_operation(activity);
        let progress = activity_progress(activity, 7);
        Row::new(vec![
            Cell::from(identity).style(palette.primary_style()),
            Cell::from(clean_single_line(&activity.library, 14)).style(palette.muted_style()),
            Cell::from(operation).style(palette.archive_style()),
            Cell::from(progress).style(progress_style(activity.state, palette)),
            Cell::from(activity.state.label()).style(activity_style(activity.state, palette)),
        ])
    });
    let header = Row::new(["ITEM", "LIBRARY", "OPERATION", "PROGRESS", "STATE"])
        .style(palette.muted_style().add_modifier(Modifier::BOLD));
    let table = Table::new(
        rows,
        [
            Constraint::Percentage(25),
            Constraint::Percentage(14),
            Constraint::Percentage(27),
            Constraint::Percentage(22),
            Constraint::Percentage(12),
        ],
    )
    .header(header)
    .column_spacing(1);
    frame.render_widget(table, area);
}

fn render_compact_activities(
    frame: &mut Frame<'_>,
    area: Rect,
    archive: &ArchivePipelineView,
    palette: Palette,
) {
    let available_rows = area.height as usize;
    let lines = archive
        .items
        .iter()
        .take(available_rows)
        .map(|activity| {
            let symbol = activity_symbol(activity.state);
            let name = if activity.name.is_empty() {
                short_job_id(&activity.job_id)
            } else {
                clean_single_line(&activity.name, (area.width as usize / 3).max(8))
            };
            Line::from(vec![
                Span::styled(
                    format!("{symbol} {}", activity.state.label()),
                    activity_style(activity.state, palette),
                ),
                Span::styled(format!("  {name}"), palette.primary_style()),
                Span::styled(
                    format!("  @{}", clean_single_line(&activity.library, 12)),
                    palette.muted_style(),
                ),
                Span::styled(
                    format!("  {}", activity_operation(activity)),
                    palette.archive_style(),
                ),
                Span::styled(
                    format!("  {}", activity_progress(activity, 4)),
                    progress_style(activity.state, palette),
                ),
            ])
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), area);
}

fn render_libraries(
    frame: &mut Frame<'_>,
    area: Rect,
    libraries: &[LibraryView],
    palette: Palette,
) {
    let block = panel("LIBRARIES", palette);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    if libraries.is_empty() {
        frame.render_widget(
            Paragraph::new("No libraries configured").style(palette.muted_style()),
            inner,
        );
        return;
    }

    let available_rows = inner.height.saturating_sub(1) as usize;
    let rows = libraries.iter().take(available_rows).map(|library| {
        let mut id = library.id.clone();
        if library.active {
            id.push_str(" *");
        }
        let capacity = library
            .used_bytes
            .zip(library.total_bytes)
            .filter(|(_, total)| *total > 0)
            .map(|(used, total)| format!("{:>3.0}%", used.min(total) as f64 * 100.0 / total as f64))
            .unwrap_or_else(|| "—".to_owned());
        Row::new(vec![
            Cell::from(truncate_width(&id, 18)).style(palette.primary_style()),
            Cell::from(if library.stale {
                "STALE"
            } else {
                library.health.label()
            })
            .style(if library.stale {
                palette.warning_style()
            } else {
                health_style(library.health, palette)
            }),
            Cell::from(truncate_width(&library.index_state, 12)).style(palette.muted_style()),
            Cell::from(capacity).style(palette.transfer_style()),
        ])
    });
    let header = Row::new(["LIBRARY", "HEALTH", "INDEX", "USED"])
        .style(palette.muted_style().add_modifier(Modifier::BOLD));
    let table = Table::new(
        rows,
        [
            Constraint::Percentage(35),
            Constraint::Percentage(25),
            Constraint::Percentage(25),
            Constraint::Percentage(15),
        ],
    )
    .header(header)
    .column_spacing(1);
    frame.render_widget(table, inner);
}

fn render_issues(
    frame: &mut Frame<'_>,
    area: Rect,
    issues: &[IssueView],
    total: usize,
    palette: Palette,
) {
    let title = if total > issues.len() {
        format!("ISSUES {} · SHOWING {}", total, issues.len())
    } else {
        format!("ISSUES {total}")
    };
    let block = panel_owned(title, palette).border_style(
        if issues.iter().any(|issue| issue.level == IssueLevel::Error) {
            palette.error_style()
        } else {
            palette.border_style()
        },
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    if issues.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("● ", palette.success_style()),
                Span::styled("No issues need attention", palette.muted_style()),
            ])),
            inner,
        );
        return;
    }

    let lines = issues
        .iter()
        .take(inner.height as usize)
        .map(|issue| {
            let (symbol, style) = match issue.level {
                IssueLevel::Info => ("•", palette.queue_style()),
                IssueLevel::Warning => ("!", palette.warning_style()),
                IssueLevel::Error => ("×", palette.error_style()),
            };
            let retry = issue
                .retry_at
                .as_deref()
                .map(|time| format!(" · retry {time}"))
                .unwrap_or_default();
            Line::from(vec![
                Span::styled(format!("{symbol} {} ", issue.source), style),
                Span::styled(
                    clean_single_line(&format!("{}{}", issue.summary, retry), 120),
                    palette.muted_style(),
                ),
            ])
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, palette: Palette) {
    let help = Line::from(vec![
        Span::styled(" q ", palette.footer_key_style()),
        Span::styled("quit", palette.muted_style()),
        Span::styled("   ", Style::default()),
        Span::styled(" Ctrl+C ", palette.footer_key_style()),
        Span::styled("quit", palette.muted_style()),
        Span::styled("   ·   live refresh", palette.muted_style()),
    ]);
    frame.render_widget(Paragraph::new(help).alignment(Alignment::Right), area);
}

fn panel<'a>(title: &'a str, palette: Palette) -> Block<'a> {
    Block::default()
        .title(Span::styled(format!(" {title} "), palette.title_style()))
        .borders(Borders::ALL)
        .border_style(palette.border_style())
}

fn panel_owned(title: String, palette: Palette) -> Block<'static> {
    Block::default()
        .title(Span::styled(format!(" {title} "), palette.title_style()))
        .borders(Borders::ALL)
        .border_style(palette.border_style())
}

fn activity_symbol(state: ActivityState) -> &'static str {
    match state {
        ActivityState::Queued => "◆",
        ActivityState::Running => "▶",
        ActivityState::Waiting | ActivityState::Retrying => "!",
        ActivityState::Failed => "×",
        ActivityState::Completed => "●",
    }
}

fn activity_style(state: ActivityState, palette: Palette) -> Style {
    match state {
        ActivityState::Queued => palette.queue_style(),
        ActivityState::Running => palette.archive_style(),
        ActivityState::Waiting | ActivityState::Retrying => palette.warning_style(),
        ActivityState::Failed => palette.error_style(),
        ActivityState::Completed => palette.success_style(),
    }
}

fn progress_style(state: ActivityState, palette: Palette) -> Style {
    if state == ActivityState::Failed {
        palette.error_style()
    } else if matches!(state, ActivityState::Waiting | ActivityState::Retrying) {
        palette.warning_style()
    } else {
        palette.transfer_style()
    }
}

fn health_style(state: HealthState, palette: Palette) -> Style {
    match state {
        HealthState::Healthy => palette.success_style(),
        HealthState::Degraded => palette.warning_style(),
        HealthState::Offline => palette.error_style(),
        HealthState::Unknown => palette.muted_style(),
    }
}

fn operation_label(operation: &str) -> String {
    if operation.is_empty() {
        return "waiting".to_owned();
    }
    operation.replace('_', " ")
}

fn activity_operation(activity: &ArchiveActivityView) -> String {
    let operation = operation_label(&activity.operation);
    let operation = if activity.phase.is_empty()
        || activity
            .phase
            .eq_ignore_ascii_case(activity.operation.as_str())
    {
        operation
    } else {
        format!("{operation} · {}", operation_label(&activity.phase))
    };
    if let Some(file) = activity.current_file.as_deref() {
        format!("{operation} · {}", clean_single_line(file, 32))
    } else {
        operation
    }
}

fn activity_progress(activity: &ArchiveActivityView, cells: usize) -> String {
    if activity.progress.ratio().is_some()
        || activity.progress.bytes_done > 0
        || activity.progress.files_done > 0
    {
        progress_bar_label(&activity.progress, cells)
    } else if let Some(detail) = activity.detail.as_deref() {
        clean_single_line(detail, 28)
    } else {
        "—".to_owned()
    }
}

fn progress_bar_label(progress: &ProgressView, cells: usize) -> String {
    let Some(ratio) = progress.ratio() else {
        return progress.label();
    };
    let filled = (ratio * cells as f64).round() as usize;
    format!(
        "{}{} {:>3.0}%",
        "━".repeat(filled.min(cells)),
        "·".repeat(cells.saturating_sub(filled)),
        ratio * 100.0
    )
}

fn short_job_id(value: &str) -> String {
    if value.is_empty() {
        return "unknown job".to_owned();
    }
    value.chars().take(10).collect()
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn clean_single_line(value: &str, max_width: usize) -> String {
    let cleaned = value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    truncate_width(cleaned.trim(), max_width)
}

#[derive(Debug, Clone, Copy)]
struct Palette {
    background: Color,
    foreground: Color,
    primary: Color,
    muted: Color,
    border: Color,
    transfer: Color,
    queue: Color,
    archive: Color,
    success: Color,
    warning: Color,
    error: Color,
    key_background: Color,
}

impl Palette {
    const fn new(color: bool) -> Self {
        if color {
            Self {
                background: Color::Reset,
                foreground: Color::Rgb(218, 226, 235),
                primary: Color::Rgb(242, 246, 250),
                muted: Color::Rgb(119, 135, 151),
                border: Color::Rgb(58, 72, 87),
                transfer: Color::Rgb(53, 202, 237),
                queue: Color::Rgb(80, 140, 255),
                archive: Color::Rgb(220, 92, 183),
                success: Color::Rgb(76, 195, 138),
                warning: Color::Rgb(241, 196, 83),
                error: Color::Rgb(244, 91, 105),
                key_background: Color::Rgb(44, 58, 72),
            }
        } else {
            Self {
                background: Color::Reset,
                foreground: Color::Reset,
                primary: Color::Reset,
                muted: Color::Reset,
                border: Color::Reset,
                transfer: Color::Reset,
                queue: Color::Reset,
                archive: Color::Reset,
                success: Color::Reset,
                warning: Color::Reset,
                error: Color::Reset,
                key_background: Color::Reset,
            }
        }
    }

    const fn title_style(self) -> Style {
        Style::new().fg(self.primary).add_modifier(Modifier::BOLD)
    }

    const fn primary_style(self) -> Style {
        Style::new().fg(self.foreground)
    }

    const fn muted_style(self) -> Style {
        Style::new().fg(self.muted)
    }

    const fn border_style(self) -> Style {
        Style::new().fg(self.border)
    }

    const fn transfer_style(self) -> Style {
        Style::new().fg(self.transfer)
    }

    const fn queue_style(self) -> Style {
        Style::new().fg(self.queue)
    }

    const fn archive_style(self) -> Style {
        Style::new().fg(self.archive)
    }

    const fn success_style(self) -> Style {
        Style::new().fg(self.success)
    }

    const fn warning_style(self) -> Style {
        Style::new().fg(self.warning)
    }

    const fn error_style(self) -> Style {
        Style::new().fg(self.error)
    }

    const fn footer_key_style(self) -> Style {
        Style::new()
            .fg(self.primary)
            .bg(self.key_background)
            .add_modifier(Modifier::BOLD)
    }
}

/// Owns alternate-screen/raw-mode state and restores it on every normal error
/// or unwind path.
struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    active: bool,
    // Release builds use panic=abort, so Drop alone cannot restore the screen
    // on panic. This hook performs the same best-effort restoration before
    // the process aborts, then delegates to the previously installed hook.
    _panic_restore: PanicRestoreGuard,
}

impl TerminalSession {
    fn enter() -> Result<Self> {
        let panic_restore = PanicRestoreGuard::install();
        enable_raw_mode().context("enable terminal raw mode")?;
        let mut stdout = io::stdout();
        if let Err(error) = execute!(stdout, EnterAlternateScreen, Hide) {
            let _ = disable_raw_mode();
            return Err(error).context("enter alternate terminal screen");
        }

        match Terminal::new(CrosstermBackend::new(stdout)) {
            Ok(mut terminal) => {
                if let Err(error) = terminal.clear() {
                    let _ = disable_raw_mode();
                    let _ = execute!(terminal.backend_mut(), Show, LeaveAlternateScreen);
                    return Err(error).context("clear status terminal");
                }
                Ok(Self {
                    terminal,
                    active: true,
                    _panic_restore: panic_restore,
                })
            }
            Err(error) => {
                let _ = disable_raw_mode();
                let mut stdout = io::stdout();
                let _ = execute!(stdout, Show, LeaveAlternateScreen);
                Err(error).context("create status terminal")
            }
        }
    }

    fn draw(&mut self, view: &StatusViewModel, color: bool) -> Result<()> {
        self.terminal
            .draw(|frame| render_status_with_color(frame, view, color))
            .context("draw status dashboard")?;
        Ok(())
    }

    fn restore(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), Show, LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

struct PanicRestoreGuard {
    previous: Option<Arc<PanicHook>>,
}

impl PanicRestoreGuard {
    fn install() -> Self {
        let previous = Arc::new(std::panic::take_hook());
        let chained = Arc::clone(&previous);
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal_best_effort();
            chained(info);
        }));
        Self {
            previous: Some(previous),
        }
    }
}

impl Drop for PanicRestoreGuard {
    fn drop(&mut self) {
        // set_hook/take_hook intentionally panic when called from a panicking
        // thread. In that case our installed hook has already restored the
        // terminal and the process is unwinding or aborting.
        if thread::panicking() {
            return;
        }
        if let Some(previous) = self.previous.take() {
            let _installed_dashboard_hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| previous(info)));
        }
    }
}

fn restore_terminal_best_effort() {
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    let _ = execute!(stdout, Show, LeaveAlternateScreen);
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.restore();
    }
}

struct EventPump {
    receiver: mpsc::Receiver<std::result::Result<StatusControl, String>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl EventPump {
    fn start(poll_interval: Duration) -> Self {
        let (sender, receiver) = mpsc::channel(16);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let poll_interval = poll_interval.clamp(Duration::from_millis(20), Duration::from_secs(1));
        let thread = thread::Builder::new()
            .name("qb-status-input".to_owned())
            .spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    match event::poll(poll_interval) {
                        Ok(true) => match event::read() {
                            Ok(event) => {
                                if let Some(control) = control_from_event(event) {
                                    if sender.try_send(Ok(control)).is_err() && sender.is_closed() {
                                        break;
                                    }
                                }
                            }
                            Err(error) => {
                                let _ = sender.try_send(Err(error.to_string()));
                                break;
                            }
                        },
                        Ok(false) => {}
                        Err(error) => {
                            let _ = sender.try_send(Err(error.to_string()));
                            break;
                        }
                    }
                }
            })
            .ok();
        Self {
            receiver,
            stop,
            thread,
        }
    }

    async fn recv(&mut self) -> Option<std::result::Result<StatusControl, String>> {
        self.receiver.recv().await
    }
}

impl Drop for EventPump {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;
    use ratatui::backend::TestBackend;

    fn fixture() -> StatusViewModel {
        StatusViewModel {
            instance: "bigdisk".to_owned(),
            mode: "active".to_owned(),
            generated_at: "12:34:56".to_owned(),
            qbittorrent: ConnectionView {
                connected: true,
                version: Some("5.1.0".to_owned()),
                detail: None,
            },
            torrents: TorrentSummaryView {
                total: 24,
                managed: 20,
                downloading: 3,
                seeding: 12,
                archive_ready: 5,
                errors: 1,
                download_speed_bytes_sec: 20 * 1024 * 1024,
                upload_speed_bytes_sec: 3 * 1024 * 1024,
            },
            jobs: JobSummaryView {
                hooks: 2,
                archives: 3,
                notifications: 1,
                executing_actions: 1,
                legacy_needs_attention: 0,
            },
            archive: ArchivePipelineView {
                queued: 2,
                running: 1,
                waiting: 1,
                retrying: 0,
                failed: 1,
                completed_recently: 4,
                total_items: 2,
                items: vec![
                    ArchiveActivityView {
                        job_id: "f60810f012345678".to_owned(),
                        name: "电影示例 2026".to_owned(),
                        library: "cloud-main".to_owned(),
                        phase: "detached".to_owned(),
                        operation: "faststart_remux".to_owned(),
                        state: ActivityState::Running,
                        progress: ProgressView {
                            bytes_done: 700,
                            bytes_total: Some(1_000),
                            ..ProgressView::default()
                        },
                        current_file: Some("feature.mp4".to_owned()),
                        detail: None,
                        updated_at: Some("12:34:55".to_owned()),
                    },
                    ArchiveActivityView {
                        job_id: "retry-job".to_owned(),
                        name: "Waiting title".to_owned(),
                        library: "local-main".to_owned(),
                        phase: "planned".to_owned(),
                        operation: "waiting_library".to_owned(),
                        state: ActivityState::Waiting,
                        progress: ProgressView::default(),
                        current_file: None,
                        detail: Some("library is offline".to_owned()),
                        updated_at: Some("12:33:00".to_owned()),
                    },
                ],
            },
            libraries: vec![LibraryView {
                id: "cloud-main".to_owned(),
                name: "Cloud".to_owned(),
                kind: "rclone_mount".to_owned(),
                active: true,
                enabled: true,
                archive_enabled: true,
                health: HealthState::Healthy,
                health_detail: None,
                index_state: "fresh".to_owned(),
                entries: 1_234,
                used_bytes: Some(70),
                total_bytes: Some(100),
                available_bytes: Some(30),
                stale: false,
            }],
            issues: vec![IssueView {
                source: "archive".to_owned(),
                summary: "workspace capacity is low".to_owned(),
                level: IssueLevel::Warning,
                state: "retry_wait".to_owned(),
                retry_at: Some("12:36".to_owned()),
                occurred_at: Some("12:34".to_owned()),
            }],
            issue_total: 1,
            telegram: TransportView {
                mode: "webhook".to_owned(),
                state: "healthy".to_owned(),
                registration_state: "registered".to_owned(),
                queued_updates: 3,
                remote_pending: 2,
                detail: Some("webhook verified".to_owned()),
            },
            database_ready: true,
            quiescent: false,
            stale: false,
            stale_detail: None,
        }
    }

    fn render_to_string(width: u16, height: u16, view: &StatusViewModel) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| render_status(frame, view))
            .expect("render status");
        let buffer = terminal.backend().buffer();
        let mut rendered = String::new();
        for y in 0..height {
            for x in 0..width {
                rendered.push_str(buffer[(x, y)].symbol());
            }
            rendered.push('\n');
        }
        rendered
    }

    #[test]
    fn wide_dashboard_contains_all_primary_panels() {
        let rendered = render_to_string(120, 40, &fixture());
        assert!(rendered.contains("ARCHIVE CONTROL"));
        assert!(rendered.contains("ARCHIVE PIPELINE"));
        assert!(rendered.contains("4 DONE / 24H"));
        assert!(rendered.contains("3/2 queued"));
        assert!(rendered.contains("webhook verified"));
        assert!(rendered.contains("LIBRARIES"));
        assert!(rendered.contains("ISSUES 1"));
        assert!(rendered.contains("faststart remux"), "{rendered}");
        assert!(rendered.contains("cloud-main"));
    }

    #[test]
    fn narrow_dashboard_keeps_pipeline_and_controls() {
        let rendered = render_to_string(52, 28, &fixture());
        assert!(rendered.contains("ARCHIVE CONTROL"));
        assert!(rendered.contains("ARCHIVE PIPELINE"));
        assert!(rendered.contains("LIVE"));
        assert!(rendered.contains("Ctrl+C"));
        // TestBackend represents the continuation cell of each double-width
        // glyph as a blank symbol, so inspect the meaningful glyphs directly.
        assert!(
            rendered.contains('电') && rendered.contains('例'),
            "{rendered}"
        );
    }

    #[test]
    fn tiny_dashboard_remains_operable() {
        let rendered = render_to_string(38, 14, &fixture());
        assert!(rendered.contains("ARCHIVE CONTROL"));
        assert!(rendered.contains("ARCHIVE PIPELINE"));
        assert!(rendered.contains("Ctrl+C"));
    }

    #[test]
    fn no_color_render_has_reset_cell_colors() {
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| render_status_with_color(frame, &fixture(), false))
            .expect("render status");
        assert!(terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset));
    }

    #[test]
    fn keyboard_controls_accept_q_and_ctrl_c_only() {
        let q = Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        let upper_q = Event::Key(KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::NONE));
        let ctrl_c = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let c = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert_eq!(
            control_from_event(q),
            Some(StatusControl::Quit(TuiExit::QuitKey))
        );
        assert_eq!(
            control_from_event(upper_q),
            Some(StatusControl::Quit(TuiExit::QuitKey))
        );
        assert_eq!(
            control_from_event(ctrl_c),
            Some(StatusControl::Quit(TuiExit::CtrlC))
        );
        assert_eq!(control_from_event(c), None);
        assert_eq!(
            control_from_event(Event::Resize(100, 40)),
            Some(StatusControl::Redraw)
        );
    }

    #[test]
    fn progress_prefers_bytes_then_files() {
        let bytes = ProgressView {
            bytes_done: 512,
            bytes_total: Some(1024),
            files_done: 1,
            files_total: Some(10),
        };
        assert_eq!(bytes.ratio(), Some(0.5));
        assert!(bytes.label().starts_with(" 50%"));

        let files = ProgressView {
            files_done: 3,
            files_total: Some(4),
            ..ProgressView::default()
        };
        assert_eq!(files.ratio(), Some(0.75));
        assert_eq!(files.label(), " 75% 3 / 4 files");
    }

    #[test]
    fn failed_refresh_preserves_data_and_marks_snapshot_stale() {
        let mut view = fixture();
        view.record_refresh_error("qB timeout\nBearer should-not-be-passed-here");
        assert_eq!(view.torrents.managed, 20);
        assert!(view.stale);
        assert_eq!(
            view.stale_detail.as_deref(),
            Some("qB timeout Bearer should-not-be-passed-here")
        );
    }
}
