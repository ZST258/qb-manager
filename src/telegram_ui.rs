//! Presentation-only Telegram HTML helpers.
//!
//! This module has no transport, authorization, callback, state, or task
//! dependencies. Keeping cards here prevents operational wording and visual
//! hierarchy from drifting across notifications and the management console.

/// One label/value row in an operational card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CardField<'a> {
    pub label: &'a str,
    pub value: &'a str,
}

/// Render a compact, escaped Telegram operational card.
#[allow(clippy::too_many_arguments)]
pub fn render_card(
    icon: &str,
    instance: &str,
    title: &str,
    status: Option<&str>,
    summary: Option<&str>,
    fields: &[CardField<'_>],
    details: Option<&str>,
    note: Option<&str>,
) -> String {
    let mut html = format!(
        "{} <b>{}</b>\n<code>QB · {}</code>",
        escape_html(icon),
        escape_html(&truncate(title, 80)),
        escape_html(&truncate(instance, 40)),
    );
    if let Some(status) = status.filter(|value| !value.trim().is_empty()) {
        html.push_str("\n<code>");
        html.push_str(&escape_html(&truncate(status, 120)));
        html.push_str("</code>");
    }
    if let Some(summary) = summary.filter(|value| !value.trim().is_empty()) {
        html.push_str("\n\n");
        html.push_str(&escape_html(&truncate(summary, 300)));
    }
    if !fields.is_empty() {
        html.push_str("\n\n");
        for (index, field) in fields.iter().enumerate() {
            if index > 0 {
                html.push('\n');
            }
            html.push_str("<b>");
            html.push_str(&escape_html(&truncate(field.label, 48)));
            html.push_str("</b>  <code>");
            html.push_str(&escape_html(&truncate(field.value, 320)));
            html.push_str("</code>");
        }
    }
    if let Some(details) = details.filter(|value| !value.trim().is_empty()) {
        html.push_str("\n\n<pre>");
        html.push_str(&escape_html(&truncate(details, 2200)));
        html.push_str("</pre>");
    }
    if let Some(note) = note.filter(|value| !value.trim().is_empty()) {
        html.push_str("\n\n<i>");
        html.push_str(&escape_html(&truncate(note, 320)));
        html.push_str("</i>");
    }
    html
}

/// Escape untrusted text for Telegram's HTML parse mode.
pub fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn truncate(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let mut output = value
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect::<String>();
    output.push('…');
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_has_stable_hierarchy_and_escapes_every_field() {
        let html = render_card(
            "⚠",
            "big&disk",
            "Archive <blocked>",
            Some("RETRY · 12:30"),
            Some("Source changed"),
            &[CardField {
                label: "Task",
                value: "A&B",
            }],
            Some("line <one>"),
            Some("Check the source"),
        );
        assert!(html.starts_with("⚠ <b>Archive &lt;blocked&gt;</b>"));
        assert!(html.contains("QB · big&amp;disk"));
        assert!(html.contains("<b>Task</b>  <code>A&amp;B</code>"));
        assert!(html.contains("<pre>line &lt;one&gt;</pre>"));
        assert!(!html.contains("<blocked>"));
    }
}
