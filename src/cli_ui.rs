//! Shared presentation helpers for human-facing CLI output.
//!
//! This module deliberately keeps presentation separate from command execution:
//! callers provide plain strings and select a [`Tone`], while this layer owns
//! ANSI policy, Unicode-aware alignment, badges, headings, and output streams.
//! Machine-readable output should bypass this module entirely.

use std::env;
use std::fmt;
use std::io::{self, IsTerminal};
use std::str::FromStr;

use anstream::{AutoStream, ColorChoice};
use anstyle::{Ansi256Color, AnsiColor, Color, RgbColor, Style};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// User-selected ANSI color policy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
#[value(rename_all = "lower")]
pub enum ColorPolicy {
    /// Enable color only on a capable terminal, respecting `NO_COLOR` and
    /// `TERM=dumb`.
    #[default]
    Auto,
    /// Emit ANSI styling even when output is redirected.
    Always,
    /// Never emit ANSI styling.
    Never,
}

impl fmt::Display for ColorPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Never => "never",
        })
    }
}

impl FromStr for ColorPolicy {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "always" => Ok(Self::Always),
            "never" => Ok(Self::Never),
            other => Err(format!(
                "invalid color policy {other:?}; expected auto, always, or never"
            )),
        }
    }
}

/// Selects which terminal is inspected by [`TerminalStyle::detect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputTarget {
    Stdout,
    Stderr,
}

/// Color fidelity supported by the active terminal.
///
/// This is deliberately separate from [`ColorPolicy`]: the policy decides
/// whether color is allowed, while this value selects escape sequences that
/// the terminal can render faithfully. In particular, Xshell sessions often
/// advertise plain `xterm` even when newer profiles support richer colors.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ColorDepth {
    #[default]
    Monochrome,
    Ansi16,
    Ansi256,
    TrueColor,
}

/// Semantic color roles shared by static CLI output and the status TUI.
///
/// Color never carries meaning on its own: badges rendered by this module
/// always include a symbol and label.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Ordinary foreground text.
    #[default]
    Plain,
    /// Titles and primary identifiers.
    Primary,
    /// Network and disk transfer activity.
    Transfer,
    /// Queued work.
    Queue,
    /// Active archive pipeline work.
    Archive,
    /// Healthy or completed work.
    Success,
    /// Waiting, retrying, or degraded work.
    Warning,
    /// Failed or blocked work.
    Error,
    /// Secondary metadata such as timestamps and paths.
    Muted,
}

/// A resolved style for one output stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalStyle {
    depth: ColorDepth,
}

impl TerminalStyle {
    /// Resolve a policy against the selected process stream and environment.
    pub fn detect(policy: ColorPolicy, target: OutputTarget) -> Self {
        let is_terminal = match target {
            OutputTarget::Stdout => io::stdout().is_terminal(),
            OutputTarget::Stderr => io::stderr().is_terminal(),
        };
        let no_color = env::var_os("NO_COLOR").is_some();
        let term = env::var("TERM").ok();
        let color_term = env::var("COLORTERM").ok();
        Self::resolve_with_capabilities(
            policy,
            is_terminal,
            no_color,
            term.as_deref(),
            color_term.as_deref(),
        )
    }

    /// Resolve a color policy from explicit capabilities.
    ///
    /// This is public both for deterministic tests and for callers rendering
    /// into a terminal-like stream that is not stdout/stderr.
    pub fn resolve(
        policy: ColorPolicy,
        is_terminal: bool,
        no_color: bool,
        term: Option<&str>,
    ) -> Self {
        Self::resolve_with_capabilities(policy, is_terminal, no_color, term, None)
    }

    /// Resolve color policy and terminal fidelity from explicit capabilities.
    pub fn resolve_with_capabilities(
        policy: ColorPolicy,
        is_terminal: bool,
        no_color: bool,
        term: Option<&str>,
        color_term: Option<&str>,
    ) -> Self {
        let dumb = term.is_some_and(|value| value.eq_ignore_ascii_case("dumb"));
        let enabled = match policy {
            ColorPolicy::Always => true,
            ColorPolicy::Never => false,
            ColorPolicy::Auto => is_terminal && !no_color && !dumb,
        };
        if !enabled {
            return Self {
                depth: ColorDepth::Monochrome,
            };
        }

        let color_term = color_term.unwrap_or_default().to_ascii_lowercase();
        let term = term.unwrap_or_default().to_ascii_lowercase();
        let depth = if matches!(color_term.as_str(), "truecolor" | "24bit") {
            ColorDepth::TrueColor
        } else if term.contains("256color") {
            ColorDepth::Ansi256
        } else {
            // A conservative 16-color theme is intentional for Xshell and
            // other SSH clients that advertise only `xterm`.
            ColorDepth::Ansi16
        };
        Self { depth }
    }

    /// Build a style with color explicitly enabled or disabled.
    pub const fn new(color: bool) -> Self {
        Self {
            depth: if color {
                ColorDepth::Ansi16
            } else {
                ColorDepth::Monochrome
            },
        }
    }

    /// Build a style at an explicit fidelity, primarily for deterministic
    /// render tests and presentation layers sharing this detector.
    pub const fn with_depth(depth: ColorDepth) -> Self {
        Self { depth }
    }

    pub const fn color_enabled(self) -> bool {
        !matches!(self.depth, ColorDepth::Monochrome)
    }

    pub const fn color_depth(self) -> ColorDepth {
        self.depth
    }

    /// Apply one semantic style to text.
    pub fn paint(self, tone: Tone, value: impl fmt::Display) -> String {
        let value = value.to_string();
        if !self.color_enabled() || tone == Tone::Plain {
            return value;
        }
        let style = ansi_style(tone, self.depth);
        format!("{style}{value}{}", style.render_reset())
    }

    /// Render a status badge such as `[● ACTIVE]` or `[! RETRY]`.
    pub fn badge(self, tone: Tone, label: impl AsRef<str>) -> String {
        let symbol = match tone {
            Tone::Success => "●",
            Tone::Warning => "!",
            Tone::Error => "×",
            Tone::Queue => "◆",
            Tone::Archive => "▶",
            Tone::Transfer => "↕",
            Tone::Muted | Tone::Plain | Tone::Primary => "•",
        };
        let label = sanitize_terminal_text(label.as_ref());
        self.paint(tone, format!("[{symbol} {}]", label.to_ascii_uppercase()))
    }

    /// Render a section heading with a Unicode rule fitted to `width`.
    pub fn heading(self, title: impl AsRef<str>, width: usize) -> String {
        let title = sanitize_terminal_text(title.as_ref());
        let title_width = UnicodeWidthStr::width(title.as_str());
        let rule_width = width.saturating_sub(title_width + 1);
        let rendered = format!("{title} {}", "─".repeat(rule_width));
        self.paint(Tone::Primary, rendered)
    }

    /// Render a muted label and a value on one line.
    pub fn key_value(
        self,
        label: impl AsRef<str>,
        value: impl fmt::Display,
        label_width: usize,
        value_tone: Tone,
    ) -> String {
        let label = sanitize_terminal_text(label.as_ref());
        let label = pad_to_width(&label, label_width, Alignment::Left);
        let value = sanitize_terminal_text(&value.to_string());
        format!(
            "{}  {}",
            self.paint(Tone::Muted, label),
            self.paint(value_tone, value)
        )
    }
}

fn ansi_style(tone: Tone, depth: ColorDepth) -> Style {
    let color = match depth {
        ColorDepth::Monochrome => return Style::new(),
        ColorDepth::Ansi16 => Color::Ansi(match tone {
            Tone::Plain => return Style::new(),
            Tone::Primary => AnsiColor::BrightWhite,
            Tone::Transfer => AnsiColor::BrightCyan,
            Tone::Queue => AnsiColor::BrightBlue,
            Tone::Archive => AnsiColor::BrightMagenta,
            Tone::Success => AnsiColor::BrightGreen,
            Tone::Warning => AnsiColor::BrightYellow,
            Tone::Error => AnsiColor::BrightRed,
            Tone::Muted => AnsiColor::BrightBlack,
        }),
        ColorDepth::Ansi256 => Color::Ansi256(Ansi256Color(match tone {
            Tone::Plain => return Style::new(),
            Tone::Primary => 253,
            Tone::Transfer => 80,
            Tone::Queue => 111,
            Tone::Archive => 141,
            Tone::Success => 79,
            Tone::Warning => 221,
            Tone::Error => 210,
            Tone::Muted => 245,
        })),
        ColorDepth::TrueColor => Color::Rgb(match tone {
            Tone::Plain => return Style::new(),
            Tone::Primary => RgbColor(216, 226, 236),
            Tone::Transfer => RgbColor(68, 199, 232),
            Tone::Queue => RgbColor(107, 148, 255),
            Tone::Archive => RgbColor(139, 124, 246),
            Tone::Success => RgbColor(82, 214, 160),
            Tone::Warning => RgbColor(242, 198, 109),
            Tone::Error => RgbColor(255, 107, 120),
            Tone::Muted => RgbColor(113, 128, 150),
        }),
    };
    let style = color.on_default();
    match tone {
        Tone::Primary
        | Tone::Transfer
        | Tone::Queue
        | Tone::Archive
        | Tone::Success
        | Tone::Warning
        | Tone::Error => style.bold(),
        Tone::Plain | Tone::Muted => style,
    }
}

/// Construct stdout with ANSI filtering matching [`ColorPolicy`].
///
/// Rendered static output may contain ANSI sequences when `policy` resolves to
/// color. `AutoStream` is retained as a second safety boundary so redirected
/// output cannot accidentally leak escape sequences.
pub fn stdout_stream(policy: ColorPolicy) -> AutoStream<io::Stdout> {
    let choice = stream_choice(policy, OutputTarget::Stdout);
    AutoStream::new(io::stdout(), choice)
}

/// Construct stderr with ANSI filtering matching [`ColorPolicy`].
pub fn stderr_stream(policy: ColorPolicy) -> AutoStream<io::Stderr> {
    let choice = stream_choice(policy, OutputTarget::Stderr);
    AutoStream::new(io::stderr(), choice)
}

fn stream_choice(policy: ColorPolicy, target: OutputTarget) -> ColorChoice {
    if TerminalStyle::detect(policy, target).color_enabled() {
        ColorChoice::AlwaysAnsi
    } else {
        ColorChoice::Never
    }
}

/// Horizontal alignment for a table cell.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Alignment {
    #[default]
    Left,
    Right,
    Center,
}

/// One unstyled table cell. Styling is deliberately applied after column
/// measurement so ANSI bytes never affect alignment.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TableCell {
    pub value: String,
    pub tone: Tone,
    pub alignment: Alignment,
}

impl TableCell {
    pub fn new(value: impl Into<String>) -> Self {
        let value = value.into();
        Self {
            value: sanitize_terminal_text(&value),
            ..Self::default()
        }
    }

    pub const fn tone(mut self, tone: Tone) -> Self {
        self.tone = tone;
        self
    }

    pub const fn align(mut self, alignment: Alignment) -> Self {
        self.alignment = alignment;
        self
    }
}

/// Replace terminal control characters in untrusted labels, names, paths, and
/// diagnostics. ANSI styling is applied only after this boundary.
pub fn sanitize_terminal_text(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

impl<T> From<T> for TableCell
where
    T: Into<String>,
{
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

/// A compact, borderless table suited to one-shot CLI commands.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Table {
    headers: Vec<String>,
    rows: Vec<Vec<TableCell>>,
    column_gap: usize,
}

impl Table {
    pub fn new(headers: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            headers: headers.into_iter().map(Into::into).collect(),
            rows: Vec::new(),
            column_gap: 2,
        }
    }

    pub const fn column_gap(mut self, width: usize) -> Self {
        self.column_gap = width;
        self
    }

    pub fn push_row(&mut self, cells: impl IntoIterator<Item = impl Into<TableCell>>) {
        self.rows
            .push(cells.into_iter().map(Into::into).collect::<Vec<_>>());
    }

    pub fn with_row(mut self, cells: impl IntoIterator<Item = impl Into<TableCell>>) -> Self {
        self.push_row(cells);
        self
    }

    /// Render the table within `max_width` terminal columns.
    pub fn render(&self, style: TerminalStyle, max_width: usize) -> String {
        let columns = self
            .rows
            .iter()
            .map(Vec::len)
            .max()
            .unwrap_or_default()
            .max(self.headers.len());
        if columns == 0 || max_width == 0 {
            return String::new();
        }

        let mut widths = vec![1_usize; columns];
        for (index, header) in self.headers.iter().enumerate() {
            widths[index] = widths[index].max(UnicodeWidthStr::width(header.as_str()));
        }
        for row in &self.rows {
            for (index, cell) in row.iter().enumerate() {
                widths[index] = widths[index].max(UnicodeWidthStr::width(cell.value.as_str()));
            }
        }
        fit_widths(&mut widths, self.column_gap, max_width);

        let mut lines = Vec::with_capacity(self.rows.len() + usize::from(!self.headers.is_empty()));
        if !self.headers.is_empty() {
            let header_cells = (0..columns)
                .map(|index| {
                    let value = self.headers.get(index).map_or("", String::as_str);
                    let value = truncate_width(value, widths[index]);
                    style.paint(
                        Tone::Primary,
                        pad_to_width(&value, widths[index], Alignment::Left),
                    )
                })
                .collect::<Vec<_>>();
            lines.push(header_cells.join(&" ".repeat(self.column_gap)));
        }
        for row in &self.rows {
            let cells = (0..columns)
                .map(|index| {
                    let empty = TableCell::default();
                    let cell = row.get(index).unwrap_or(&empty);
                    let value = truncate_width(&cell.value, widths[index]);
                    style.paint(
                        cell.tone,
                        pad_to_width(&value, widths[index], cell.alignment),
                    )
                })
                .collect::<Vec<_>>();
            lines.push(cells.join(&" ".repeat(self.column_gap)));
        }
        lines.join("\n")
    }
}

fn fit_widths(widths: &mut [usize], gap: usize, max_width: usize) {
    let gaps = gap.saturating_mul(widths.len().saturating_sub(1));
    let available = max_width.saturating_sub(gaps).max(widths.len());
    while widths.iter().sum::<usize>() > available {
        let Some((index, _)) = widths
            .iter()
            .enumerate()
            .filter(|(_, width)| **width > 1)
            .max_by_key(|(_, width)| **width)
        else {
            break;
        };
        widths[index] -= 1;
    }
}

/// Truncate a string by display width, appending an ellipsis when possible.
pub fn truncate_width(value: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(value) <= max_width {
        return value.to_owned();
    }
    if max_width == 0 {
        return String::new();
    }
    if max_width == 1 {
        return "…".to_owned();
    }

    let content_width = max_width - 1;
    let mut rendered = String::new();
    let mut used = 0;
    for character in value.chars() {
        let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
        if used + character_width > content_width {
            break;
        }
        rendered.push(character);
        used += character_width;
    }
    rendered.push('…');
    rendered
}

fn pad_to_width(value: &str, width: usize, alignment: Alignment) -> String {
    let value_width = UnicodeWidthStr::width(value);
    let padding = width.saturating_sub(value_width);
    let (left, right) = match alignment {
        Alignment::Left => (0, padding),
        Alignment::Right => (padding, 0),
        Alignment::Center => (padding / 2, padding - padding / 2),
    };
    format!("{}{}{}", " ".repeat(left), value, " ".repeat(right))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_color_requires_capable_terminal() {
        assert!(
            TerminalStyle::resolve(ColorPolicy::Auto, true, false, Some("xterm-256color"))
                .color_enabled()
        );
        assert!(
            !TerminalStyle::resolve(ColorPolicy::Auto, false, false, Some("xterm")).color_enabled()
        );
        assert!(
            !TerminalStyle::resolve(ColorPolicy::Auto, true, true, Some("xterm")).color_enabled()
        );
        assert!(
            !TerminalStyle::resolve(ColorPolicy::Auto, true, false, Some("DuMb")).color_enabled()
        );
    }

    #[test]
    fn explicit_policy_wins_over_environment() {
        assert!(
            TerminalStyle::resolve(ColorPolicy::Always, false, true, Some("dumb")).color_enabled()
        );
        assert!(
            !TerminalStyle::resolve(ColorPolicy::Never, true, false, Some("xterm")).color_enabled()
        );
    }

    #[test]
    fn color_depth_is_conservative_for_xshell_and_upgrades_when_advertised() {
        assert_eq!(
            TerminalStyle::resolve_with_capabilities(
                ColorPolicy::Auto,
                true,
                false,
                Some("xterm"),
                None,
            )
            .color_depth(),
            ColorDepth::Ansi16
        );
        assert_eq!(
            TerminalStyle::resolve_with_capabilities(
                ColorPolicy::Auto,
                true,
                false,
                Some("xterm-256color"),
                None,
            )
            .color_depth(),
            ColorDepth::Ansi256
        );
        assert_eq!(
            TerminalStyle::resolve_with_capabilities(
                ColorPolicy::Auto,
                true,
                false,
                Some("xterm-256color"),
                Some("truecolor"),
            )
            .color_depth(),
            ColorDepth::TrueColor
        );
    }

    #[test]
    fn badge_retains_non_color_semantics() {
        let style = TerminalStyle::new(false);
        assert_eq!(style.badge(Tone::Success, "healthy"), "[● HEALTHY]");
        assert_eq!(style.badge(Tone::Warning, "retry"), "[! RETRY]");
        assert_eq!(style.badge(Tone::Error, "blocked"), "[× BLOCKED]");
    }

    #[test]
    fn unicode_truncation_uses_terminal_columns() {
        assert_eq!(truncate_width("媒体归档流程", 7), "媒体归…");
        assert_eq!(
            UnicodeWidthStr::width(truncate_width("媒体归档流程", 7).as_str()),
            7
        );
        assert_eq!(truncate_width("abcdef", 4), "abc…");
        assert_eq!(truncate_width("abcdef", 1), "…");
    }

    #[test]
    fn table_aligns_unicode_and_fits_width() {
        let mut table = Table::new(["LIBRARY", "STATE", "ITEMS"]);
        table.push_row([
            TableCell::new("媒体库"),
            TableCell::new("healthy").tone(Tone::Success),
            TableCell::new("42").align(Alignment::Right),
        ]);
        table.push_row([
            TableCell::new("cloud-main"),
            TableCell::new("retrying").tone(Tone::Warning),
            TableCell::new("1200").align(Alignment::Right),
        ]);

        let output = table.render(TerminalStyle::new(false), 30);
        assert!(!output.contains('\u{1b}'));
        assert!(output.contains("媒体库"));
        assert!(output
            .lines()
            .all(|line| UnicodeWidthStr::width(line) <= 30));
        let widths = output
            .lines()
            .map(UnicodeWidthStr::width)
            .collect::<Vec<_>>();
        assert!(widths.windows(2).all(|pair| pair[0] == pair[1]));
    }

    #[test]
    fn colored_output_is_reset_after_each_fragment() {
        let output = TerminalStyle::new(true).badge(Tone::Archive, "faststart");
        assert!(output.starts_with("\u{1b}["));
        assert!(output.ends_with("\u{1b}[0m"));
        assert!(output.contains("FASTSTART"));
    }

    #[test]
    fn untrusted_cells_and_labels_cannot_inject_terminal_controls() {
        let cell = TableCell::new("name\u{1b}[2J\nnext");
        assert_eq!(cell.value, "name [2J next");
        let badge = TerminalStyle::new(true).badge(Tone::Error, "bad\u{1b}[0m");
        let baseline = TerminalStyle::new(true).badge(Tone::Error, "bad [0m");
        assert_eq!(
            badge.matches("\u{1b}[").count(),
            baseline.matches("\u{1b}[").count()
        );
        assert!(badge.contains("BAD [0M"));
    }
}
