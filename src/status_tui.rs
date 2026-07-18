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
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, Wrap};
use ratatui::{Frame, Terminal};
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

use crate::cli_ui::{truncate_width, ColorDepth};

const WIDE_WIDTH: u16 = 105;
const MEDIUM_WIDTH: u16 = 70;
const MAX_DASHBOARD_WIDTH: u16 = 180;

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
    /// Terminal color fidelity selected by the shared CLI capability detector.
    pub color_depth: ColorDepth,
}

impl Default for StatusTuiConfig {
    fn default() -> Self {
        Self {
            refresh_interval: Duration::from_secs(1),
            event_poll_interval: Duration::from_millis(100),
            color: true,
            color_depth: ColorDepth::Ansi16,
        }
    }
}

/// Read-only dashboard pages. They all consume the same collected snapshot;
/// switching pages never performs network, SQLite, or filesystem work.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DashboardTab {
    #[default]
    Overview,
    Archive,
    Libraries,
    Issues,
}

impl DashboardTab {
    const ALL: [Self; 4] = [Self::Overview, Self::Archive, Self::Libraries, Self::Issues];

    const fn index(self) -> usize {
        match self {
            Self::Overview => 0,
            Self::Archive => 1,
            Self::Libraries => 2,
            Self::Issues => 3,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Overview => "OVERVIEW",
            Self::Archive => "ARCHIVE",
            Self::Libraries => "LIBRARIES",
            Self::Issues => "ISSUES",
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct DashboardState {
    tab: DashboardTab,
    selected: usize,
}

impl DashboardState {
    fn select_tab(&mut self, tab: DashboardTab) {
        self.tab = tab;
        self.selected = 0;
    }

    fn item_count(self, view: &StatusViewModel) -> usize {
        match self.tab {
            DashboardTab::Overview => 0,
            DashboardTab::Archive => view.archive.items.len(),
            DashboardTab::Libraries => view.libraries.len(),
            DashboardTab::Issues => view.issues.len(),
        }
    }

    fn rendered_item_count(self, view: &StatusViewModel) -> usize {
        match self.tab {
            DashboardTab::Overview => view
                .archive
                .items
                .len()
                .saturating_add(view.libraries.len())
                .saturating_add(view.issues.len()),
            _ => self.item_count(view),
        }
    }

    fn apply(&mut self, control: StatusControl, view: &StatusViewModel) {
        match control {
            StatusControl::NextTab => {
                self.select_tab(
                    DashboardTab::ALL[(self.tab.index() + 1) % DashboardTab::ALL.len()],
                );
            }
            StatusControl::PreviousTab => {
                self.select_tab(
                    DashboardTab::ALL[(self.tab.index() + DashboardTab::ALL.len() - 1)
                        % DashboardTab::ALL.len()],
                );
            }
            StatusControl::SelectTab(tab) => self.select_tab(tab),
            StatusControl::Move(delta) => {
                let count = self.item_count(view);
                if count > 0 {
                    self.selected = self.selected.saturating_add_signed(delta).min(count - 1);
                }
            }
            StatusControl::Page(delta) => {
                let count = self.item_count(view);
                if count > 0 {
                    self.selected = self
                        .selected
                        .saturating_add_signed(delta * 8)
                        .min(count - 1);
                }
            }
            StatusControl::Home => {
                self.selected = 0;
            }
            StatusControl::End => {
                let count = self.item_count(view);
                self.selected = count.saturating_sub(1);
            }
            StatusControl::Quit(_) | StatusControl::Redraw => {}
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
    NextTab,
    PreviousTab,
    SelectTab(DashboardTab),
    Move(isize),
    Page(isize),
    Home,
    End,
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
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                Some(StatusControl::PreviousTab)
            }
            KeyCode::BackTab => Some(StatusControl::PreviousTab),
            KeyCode::Tab => Some(StatusControl::NextTab),
            KeyCode::Char('1') => Some(StatusControl::SelectTab(DashboardTab::Overview)),
            KeyCode::Char('2') => Some(StatusControl::SelectTab(DashboardTab::Archive)),
            KeyCode::Char('3') => Some(StatusControl::SelectTab(DashboardTab::Libraries)),
            KeyCode::Char('4') => Some(StatusControl::SelectTab(DashboardTab::Issues)),
            KeyCode::Up | KeyCode::Char('k') => Some(StatusControl::Move(-1)),
            KeyCode::Down | KeyCode::Char('j') => Some(StatusControl::Move(1)),
            KeyCode::Left | KeyCode::Char('h') => Some(StatusControl::PreviousTab),
            KeyCode::Right | KeyCode::Char('l') => Some(StatusControl::NextTab),
            KeyCode::PageUp => Some(StatusControl::Page(-1)),
            KeyCode::PageDown => Some(StatusControl::Page(1)),
            KeyCode::Home => Some(StatusControl::Home),
            KeyCode::End => Some(StatusControl::End),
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
    let mut dashboard = DashboardState::default();
    let depth = if config.color {
        config.color_depth
    } else {
        ColorDepth::Monochrome
    };
    terminal.draw(&view, dashboard, depth)?;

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
                    Some(control) => {
                        dashboard.apply(control, &view);
                        terminal.draw(&view, dashboard, depth)?;
                    }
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
                            dashboard.selected = dashboard.selected.min(dashboard.item_count(&view).saturating_sub(1));
                            terminal.draw(&view, dashboard, depth)?;
                            break;
                        }
                        maybe_event = events.recv() => {
                            match decode_pump_event(maybe_event)? {
                                Some(StatusControl::Quit(exit)) => return Ok(exit),
                                Some(control) => {
                                    dashboard.apply(control, &view);
                                    terminal.draw(&view, dashboard, depth)?;
                                }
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
    render_status_with_depth(
        frame,
        view,
        DashboardState::default(),
        ColorDepth::TrueColor,
    );
}

/// Render the dashboard, optionally suppressing all semantic colors.
pub fn render_status_with_color(frame: &mut Frame<'_>, view: &StatusViewModel, color: bool) {
    render_status_with_depth(
        frame,
        view,
        DashboardState::default(),
        if color {
            ColorDepth::Ansi16
        } else {
            ColorDepth::Monochrome
        },
    );
}

fn render_status_with_depth(
    frame: &mut Frame<'_>,
    view: &StatusViewModel,
    dashboard: DashboardState,
    depth: ColorDepth,
) {
    let palette = Palette::new(depth);
    let area = frame.area();
    // Ratatui reuses a pair of buffers between draws. Styling a borderless Block updates cell
    // colors but does not reset old symbols, which leaves overview/archive glyphs behind when a
    // sparse tab such as Libraries is drawn next. Reset the frame buffer first; the backend still
    // emits only the cells that differ, so this fixes Xshell residuals without a physical
    // terminal clear or a full-screen I/O burst on every refresh.
    frame.render_widget(Clear, area);
    frame.render_widget(
        Block::default().style(Style::default().bg(palette.background)),
        area,
    );

    let content = centered_dashboard_area(area);
    if content.width < 44 || content.height < 16 {
        render_tiny(frame, content, view, dashboard, palette);
    } else if content.width >= WIDE_WIDTH {
        render_wide(frame, content, view, dashboard, palette);
    } else if content.width >= MEDIUM_WIDTH {
        render_medium(frame, content, view, dashboard, palette);
    } else {
        render_narrow(frame, content, view, dashboard, palette);
    }
}

fn centered_dashboard_area(area: Rect) -> Rect {
    if area.width <= MAX_DASHBOARD_WIDTH {
        return area;
    }
    Rect {
        x: area.x + (area.width - MAX_DASHBOARD_WIDTH) / 2,
        width: MAX_DASHBOARD_WIDTH,
        ..area
    }
}

fn render_wide(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &StatusViewModel,
    dashboard: DashboardState,
    palette: Palette,
) {
    let regions = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(12),
        Constraint::Length(1),
    ])
    .split(area);
    render_header(frame, regions[0], view, dashboard, palette, false);
    render_tab_body(
        frame,
        regions[1],
        view,
        dashboard,
        palette,
        LayoutMode::Wide,
    );
    render_footer(frame, regions[2], dashboard, palette);
}

fn render_medium(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &StatusViewModel,
    dashboard: DashboardState,
    palette: Palette,
) {
    let regions = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(12),
        Constraint::Length(1),
    ])
    .split(area);
    render_header(frame, regions[0], view, dashboard, palette, false);
    render_tab_body(
        frame,
        regions[1],
        view,
        dashboard,
        palette,
        LayoutMode::Medium,
    );
    render_footer(frame, regions[2], dashboard, palette);
}

fn render_narrow(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &StatusViewModel,
    dashboard: DashboardState,
    palette: Palette,
) {
    let regions = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(10),
        Constraint::Length(1),
    ])
    .split(area);
    render_header(frame, regions[0], view, dashboard, palette, true);
    render_tab_body(
        frame,
        regions[1],
        view,
        dashboard,
        palette,
        LayoutMode::Narrow,
    );
    render_footer(frame, regions[2], dashboard, palette);
}

fn render_tiny(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &StatusViewModel,
    dashboard: DashboardState,
    palette: Palette,
) {
    let regions = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .split(area);
    render_header(frame, regions[0], view, dashboard, palette, true);
    match dashboard.tab {
        DashboardTab::Overview => {
            let body =
                Layout::vertical([Constraint::Length(5), Constraint::Min(4)]).split(regions[1]);
            render_compact_summary(frame, body[0], view, palette);
            render_archive_pipeline(frame, body[1], &view.archive, palette);
        }
        DashboardTab::Archive => render_archive_pipeline(frame, regions[1], &view.archive, palette),
        DashboardTab::Libraries => render_libraries(frame, regions[1], &view.libraries, palette),
        DashboardTab::Issues => {
            render_issues(frame, regions[1], &view.issues, view.issue_total, palette)
        }
    }
    render_footer(frame, regions[2], dashboard, palette);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayoutMode {
    Wide,
    Medium,
    Narrow,
}

fn render_tab_body(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &StatusViewModel,
    dashboard: DashboardState,
    palette: Palette,
    mode: LayoutMode,
) {
    match dashboard.tab {
        DashboardTab::Overview => render_overview(frame, area, view, palette, mode),
        DashboardTab::Archive => render_archive_view(frame, area, view, dashboard, palette, mode),
        DashboardTab::Libraries => render_libraries_view(frame, area, view, dashboard, palette),
        DashboardTab::Issues => render_issues_view(frame, area, view, dashboard, palette),
    }
}

fn render_overview(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &StatusViewModel,
    palette: Palette,
    mode: LayoutMode,
) {
    match mode {
        LayoutMode::Wide => {
            let rows = Layout::vertical([Constraint::Length(5), Constraint::Min(7)]).split(area);
            render_metric_grid(frame, rows[0], view, 4, palette);
            let columns =
                Layout::horizontal([Constraint::Percentage(68), Constraint::Percentage(32)])
                    .spacing(1)
                    .split(rows[1]);
            render_archive_pipeline(frame, columns[0], &view.archive, palette);
            let side = Layout::vertical([Constraint::Percentage(52), Constraint::Percentage(48)])
                .split(columns[1]);
            render_libraries(frame, side[0], &view.libraries, palette);
            render_issues(frame, side[1], &view.issues, view.issue_total, palette);
        }
        LayoutMode::Medium => {
            let rows = Layout::vertical([
                Constraint::Length(10),
                Constraint::Percentage(52),
                Constraint::Min(6),
            ])
            .split(area);
            render_metric_grid(frame, rows[0], view, 2, palette);
            render_archive_pipeline(frame, rows[1], &view.archive, palette);
            let lower =
                Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                    .spacing(1)
                    .split(rows[2]);
            render_libraries(frame, lower[0], &view.libraries, palette);
            render_issues(frame, lower[1], &view.issues, view.issue_total, palette);
        }
        LayoutMode::Narrow => {
            let rows = Layout::vertical([
                Constraint::Length(7),
                Constraint::Percentage(55),
                Constraint::Min(5),
            ])
            .split(area);
            render_compact_summary(frame, rows[0], view, palette);
            render_archive_pipeline(frame, rows[1], &view.archive, palette);
            render_issues(frame, rows[2], &view.issues, view.issue_total, palette);
        }
    }
}

fn render_archive_view(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &StatusViewModel,
    dashboard: DashboardState,
    palette: Palette,
    mode: LayoutMode,
) {
    let rows = Layout::vertical([Constraint::Length(5), Constraint::Min(6)]).split(area);
    render_archive_rail(frame, rows[0], &view.archive, palette);
    if view.archive.items.is_empty() {
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled("No archive work is active", palette.primary_style())),
                Line::from(Span::styled(
                    "Completed work remains in durable history; this view wakes only for real activity.",
                    palette.muted_style(),
                )),
            ])
            .block(panel("ACTIVITY", palette))
            .alignment(Alignment::Center),
            rows[1],
        );
        return;
    }

    let visible = rows[1].height.saturating_sub(2) as usize;
    let start = visible_start(dashboard.selected, view.archive.items.len(), visible);
    let lines = view
        .archive
        .items
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .map(|(index, activity)| {
            let selected = index == dashboard.selected;
            let marker = if selected {
                "›"
            } else {
                activity_symbol(activity.state)
            };
            let title = format!(
                "{marker} {:<8} {:<14} {}",
                short_job_id(&activity.job_id),
                activity_operation(activity),
                clean_single_line(
                    &activity.name,
                    if mode == LayoutMode::Narrow { 24 } else { 70 }
                )
            );
            let style = if selected {
                palette.selection_style()
            } else {
                activity_style(activity.state, palette)
            };
            Line::from(Span::styled(title, style))
        })
        .collect::<Vec<_>>();
    frame.render_widget(
        Paragraph::new(lines)
            .block(panel_owned(
                format!(
                    "ACTIVITY  {} / {}",
                    dashboard.selected + 1,
                    view.archive.items.len()
                ),
                palette,
            ))
            .wrap(Wrap { trim: true }),
        rows[1],
    );
}

fn render_archive_rail(
    frame: &mut Frame<'_>,
    area: Rect,
    archive: &ArchivePipelineView,
    palette: Palette,
) {
    let stages = [
        ("QUEUED", archive.queued, palette.queue_style()),
        ("ACTIVE", archive.running, palette.archive_style()),
        ("WAIT", archive.waiting, palette.warning_style()),
        ("RETRY", archive.retrying, palette.warning_style()),
        ("FAILED", archive.failed, palette.error_style()),
        (
            "DONE 24H",
            archive.completed_recently,
            palette.success_style(),
        ),
    ];
    let mut rail = Vec::new();
    for (index, (label, count, style)) in stages.into_iter().enumerate() {
        if index > 0 {
            rail.push(Span::styled(" ─── ", palette.border_style()));
        }
        rail.push(Span::styled(format!("● {count} {label}"), style));
    }
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                "SOURCE  →  WORKSPACE  →  OPTIMIZE  →  PUBLISH  →  VERIFY",
                palette.muted_style(),
            )),
            Line::from(rail),
        ])
        .block(panel("ARCHIVE RAIL", palette))
        .wrap(Wrap { trim: true }),
        area,
    );
}

fn render_libraries_view(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &StatusViewModel,
    dashboard: DashboardState,
    palette: Palette,
) {
    let visible = area.height.saturating_sub(2) as usize;
    let start = visible_start(dashboard.selected, view.libraries.len(), visible);
    let lines = view
        .libraries
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .map(|(index, library)| {
            let used = match (library.used_bytes, library.total_bytes) {
                (Some(used), Some(total)) if total > 0 => {
                    format!("{:>5.1}%", used as f64 * 100.0 / total as f64)
                }
                _ => "    —".to_owned(),
            };
            let marker = if index == dashboard.selected {
                "›"
            } else if library.active {
                "◆"
            } else {
                "·"
            };
            let line = format!(
                "{marker} {:<20} {:<12} {:<9} {:>8} entries  {used}",
                clean_single_line(&library.id, 20),
                clean_single_line(&library.kind, 12),
                library.health.label(),
                library.entries,
            );
            Line::from(Span::styled(
                line,
                if index == dashboard.selected {
                    palette.selection_style()
                } else {
                    health_style(library.health, palette)
                },
            ))
        })
        .collect::<Vec<_>>();
    let title = if view.libraries.is_empty() {
        "LIBRARIES  NONE".to_owned()
    } else {
        format!(
            "LIBRARIES  {} / {}",
            dashboard.selected + 1,
            view.libraries.len()
        )
    };
    frame.render_widget(
        Paragraph::new(if lines.is_empty() {
            vec![Line::from(Span::styled(
                "No libraries are configured",
                palette.muted_style(),
            ))]
        } else {
            lines
        })
        .block(panel_owned(title, palette))
        .wrap(Wrap { trim: true }),
        area,
    );
}

fn render_issues_view(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &StatusViewModel,
    dashboard: DashboardState,
    palette: Palette,
) {
    let visible = area.height.saturating_sub(2) as usize;
    let start = visible_start(dashboard.selected, view.issues.len(), visible);
    let lines = view
        .issues
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .map(|(index, issue)| {
            let (symbol, base) = match issue.level {
                IssueLevel::Error => ("×", palette.error_style()),
                IssueLevel::Warning => ("!", palette.warning_style()),
                IssueLevel::Info => ("·", palette.transfer_style()),
            };
            let retry = issue
                .retry_at
                .as_deref()
                .map(|at| format!(" · retry {}", clean_single_line(at, 24)))
                .unwrap_or_default();
            let line = format!(
                "{} {:<18} {}{}",
                if index == dashboard.selected {
                    "›"
                } else {
                    symbol
                },
                clean_single_line(&issue.source, 18),
                clean_single_line(&issue.summary, 100),
                retry,
            );
            Line::from(Span::styled(
                line,
                if index == dashboard.selected {
                    palette.selection_style()
                } else {
                    base
                },
            ))
        })
        .collect::<Vec<_>>();
    let title = if view.issues.is_empty() {
        "ISSUES  CLEAR".to_owned()
    } else {
        format!(
            "ISSUES  {} / {}",
            dashboard.selected + 1,
            view.issue_total.max(view.issues.len())
        )
    };
    frame.render_widget(
        Paragraph::new(if lines.is_empty() {
            vec![
                Line::from(Span::styled(
                    "● No issues need attention",
                    palette.success_style(),
                )),
                Line::from(Span::styled(
                    "The dashboard will keep monitoring retries and transport health.",
                    palette.muted_style(),
                )),
            ]
        } else {
            lines
        })
        .block(panel_owned(title, palette))
        .wrap(Wrap { trim: true }),
        area,
    );
}

fn visible_start(selected: usize, total: usize, visible: usize) -> usize {
    if total == 0 || visible == 0 {
        return 0;
    }
    selected
        .min(total - 1)
        .saturating_sub(visible.saturating_sub(1))
}

fn render_header(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &StatusViewModel,
    dashboard: DashboardState,
    palette: Palette,
    compact: bool,
) {
    let mode = clean_single_line(
        if view.mode.is_empty() {
            "UNKNOWN"
        } else {
            view.mode.as_str()
        },
        32,
    );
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
                format!("updated {}", clean_single_line(&view.generated_at, 32))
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

    let mut tabs = Vec::new();
    for (index, tab) in DashboardTab::ALL.into_iter().enumerate() {
        if index > 0 {
            tabs.push(Span::styled("  ", palette.muted_style()));
        }
        let label = if compact {
            format!("{} {}", index + 1, &tab.label()[..1])
        } else {
            format!(" {} {} ", index + 1, tab.label())
        };
        tabs.push(Span::styled(
            label,
            if tab == dashboard.tab {
                palette.tab_selected_style()
            } else {
                palette.muted_style()
            },
        ));
    }

    let widget = Paragraph::new(vec![Line::from(top), Line::from(detail), Line::from(tabs)]).block(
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
    let qb_detail = clean_single_line(&qb_detail, 48);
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
    let telegram_state = clean_single_line(&telegram_state, 64);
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
                clean_single_line(
                    &format!(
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
                    120,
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
        let mut id = clean_single_line(&library.id, 18);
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
            Cell::from(clean_single_line(&library.index_state, 12)).style(palette.muted_style()),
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
                .map(|time| format!(" · retry {}", clean_single_line(time, 24)))
                .unwrap_or_default();
            Line::from(vec![
                Span::styled(
                    format!("{symbol} {} ", clean_single_line(&issue.source, 18)),
                    style,
                ),
                Span::styled(
                    clean_single_line(&format!("{}{}", issue.summary, retry), 120),
                    palette.muted_style(),
                ),
            ])
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, dashboard: DashboardState, palette: Palette) {
    let left = if area.width >= 52 {
        Line::from(vec![
            Span::styled(" ● LIVE ", palette.success_style()),
            Span::styled("·", palette.muted_style()),
            Span::styled(
                format!(" {} ", dashboard.tab.label()),
                palette.archive_style(),
            ),
        ])
    } else if area.width >= 32 {
        Line::from(Span::styled(" ● LIVE", palette.success_style()))
    } else {
        Line::default()
    };
    let right = if area.width >= 72 {
        Line::from(vec![
            Span::styled("Tab ", palette.footer_key_style()),
            Span::styled("switch", palette.muted_style()),
            Span::styled(" · ↑↓ ", palette.footer_key_style()),
            Span::styled("select", palette.muted_style()),
            Span::styled(" · q ", palette.footer_key_style()),
            Span::styled("quit ", palette.muted_style()),
        ])
    } else if area.width >= 32 {
        Line::from(vec![
            Span::styled("Tab", palette.footer_key_style()),
            Span::styled(" · ", palette.muted_style()),
            Span::styled("↑↓", palette.footer_key_style()),
            Span::styled(" · ", palette.muted_style()),
            Span::styled("q", palette.footer_key_style()),
            Span::raw(" "),
        ])
    } else {
        Line::from(vec![
            Span::styled("q ", palette.footer_key_style()),
            Span::styled("quit ", palette.muted_style()),
        ])
    };
    frame.render_widget(Paragraph::new(left).alignment(Alignment::Left), area);
    frame.render_widget(Paragraph::new(right).alignment(Alignment::Right), area);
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
    clean_single_line(&operation.replace('_', " "), 32)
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
    depth: ColorDepth,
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
    selection_background: Color,
}

impl Palette {
    const fn new(depth: ColorDepth) -> Self {
        match depth {
            ColorDepth::TrueColor => Self {
                depth,
                background: Color::Reset,
                foreground: Color::Rgb(216, 226, 236),
                primary: Color::Rgb(242, 246, 250),
                muted: Color::Rgb(113, 128, 150),
                border: Color::Rgb(54, 68, 84),
                transfer: Color::Rgb(68, 199, 232),
                queue: Color::Rgb(107, 148, 255),
                archive: Color::Rgb(139, 124, 246),
                success: Color::Rgb(82, 214, 160),
                warning: Color::Rgb(242, 198, 109),
                error: Color::Rgb(255, 107, 120),
                key_background: Color::Rgb(45, 55, 72),
                selection_background: Color::Rgb(45, 55, 86),
            },
            ColorDepth::Ansi256 => Self {
                depth,
                background: Color::Reset,
                foreground: Color::Indexed(253),
                primary: Color::Indexed(255),
                muted: Color::Indexed(245),
                border: Color::Indexed(239),
                transfer: Color::Indexed(80),
                queue: Color::Indexed(111),
                archive: Color::Indexed(141),
                success: Color::Indexed(79),
                warning: Color::Indexed(221),
                error: Color::Indexed(210),
                key_background: Color::Indexed(238),
                selection_background: Color::Indexed(60),
            },
            ColorDepth::Ansi16 => Self {
                depth,
                background: Color::Reset,
                foreground: Color::Gray,
                primary: Color::White,
                muted: Color::DarkGray,
                border: Color::DarkGray,
                transfer: Color::Cyan,
                queue: Color::Blue,
                archive: Color::Magenta,
                success: Color::Green,
                warning: Color::Yellow,
                error: Color::Red,
                key_background: Color::DarkGray,
                selection_background: Color::DarkGray,
            },
            ColorDepth::Monochrome => Self {
                depth,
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
                selection_background: Color::Reset,
            },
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
        if matches!(self.depth, ColorDepth::Monochrome) {
            Style::new()
                .add_modifier(Modifier::BOLD)
                .add_modifier(Modifier::REVERSED)
        } else {
            Style::new()
                .fg(self.primary)
                .bg(self.key_background)
                .add_modifier(Modifier::BOLD)
        }
    }

    const fn tab_selected_style(self) -> Style {
        self.footer_key_style()
    }

    const fn selection_style(self) -> Style {
        if matches!(self.depth, ColorDepth::Monochrome) {
            Style::new()
                .add_modifier(Modifier::BOLD)
                .add_modifier(Modifier::REVERSED)
        } else {
            Style::new()
                .fg(self.primary)
                .bg(self.selection_background)
                .add_modifier(Modifier::BOLD)
        }
    }
}

/// Owns alternate-screen/raw-mode state and restores it on every normal error
/// or unwind path.
struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    render_boundary: RenderBoundaryTracker,
    active: bool,
    // Release builds use panic=abort, so Drop alone cannot restore the screen
    // on panic. This hook performs the same best-effort restoration before
    // the process aborts, then delegates to the previously installed hook.
    _panic_restore: PanicRestoreGuard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RenderBoundary {
    tab: DashboardTab,
    width: u16,
    height: u16,
    stale: bool,
    rendered_items: usize,
}

#[derive(Debug, Default)]
struct RenderBoundaryTracker {
    previous: Option<RenderBoundary>,
}

impl RenderBoundaryTracker {
    /// Record the next frame and report whether it crosses a layout boundary.
    ///
    /// Ratatui's normal double-buffer diff remains the fast path. A physical
    /// clear is reserved for tab changes, terminal resizes, stale/healthy page
    /// transitions, and disappearing rows because some terminal emulators
    /// (notably Xshell) can otherwise retain wide glyphs from the prior layout.
    fn should_clear(&mut self, next: RenderBoundary) -> bool {
        let boundary_changed = self.previous.is_some_and(|previous| {
            previous.tab != next.tab
                || previous.width != next.width
                || previous.height != next.height
                || previous.stale != next.stale
                || next.rendered_items < previous.rendered_items
        });
        self.previous = Some(next);
        boundary_changed
    }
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
                    render_boundary: RenderBoundaryTracker::default(),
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

    fn draw(
        &mut self,
        view: &StatusViewModel,
        dashboard: DashboardState,
        depth: ColorDepth,
    ) -> Result<()> {
        let size = self.terminal.size().context("read status terminal size")?;
        let boundary = RenderBoundary {
            tab: dashboard.tab,
            width: size.width,
            height: size.height,
            stale: view.stale,
            rendered_items: dashboard.rendered_item_count(view),
        };
        if self.render_boundary.should_clear(boundary) {
            // `Terminal::clear` performs a real Crossterm clear and resets
            // Ratatui's previous buffer, so the following draw rebuilds the
            // complete visible screen. Do this only at layout boundaries;
            // normal refreshes continue to emit a minimal diff.
            self.terminal
                .clear()
                .context("clear status terminal at render boundary")?;
        }
        self.terminal
            .draw(|frame| render_status_with_depth(frame, view, dashboard, depth))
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
include!("status_tui_tests.rs");
