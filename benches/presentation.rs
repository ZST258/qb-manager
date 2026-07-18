use std::hint::black_box;
use std::time::{Duration, Instant};

use qb_manager::cli_ui::{ColorDepth, TerminalStyle, Tone};
use qb_manager::status_tui::{render_status, StatusViewModel};
use qb_manager::telegram_ui::{render_card, CardField};
use ratatui::backend::TestBackend;
use ratatui::Terminal;

fn main() {
    let view = StatusViewModel {
        instance: "presentation-benchmark".to_owned(),
        mode: "active".to_owned(),
        generated_at: "12:34:56".to_owned(),
        database_ready: true,
        quiescent: true,
        ..StatusViewModel::default()
    };
    let backend = TestBackend::new(180, 60);
    let mut terminal = Terminal::new(backend).expect("presentation terminal");
    let started = Instant::now();
    for _ in 0..500 {
        terminal
            .draw(|frame| render_status(frame, black_box(&view)))
            .expect("render dashboard");
    }
    let tui_elapsed = started.elapsed();
    assert!(
        tui_elapsed < Duration::from_secs(3),
        "500 dashboard frames regressed: {tui_elapsed:?}"
    );

    let style = TerminalStyle::with_depth(ColorDepth::TrueColor);
    let started = Instant::now();
    for _ in 0..10_000 {
        black_box(style.badge(Tone::Archive, "publishing"));
    }
    let cli_elapsed = started.elapsed();
    assert!(
        cli_elapsed < Duration::from_secs(2),
        "10k CLI fragments regressed: {cli_elapsed:?}"
    );

    let fields = [CardField {
        label: "Archive",
        value: "workspace → publish → verify",
    }];
    let started = Instant::now();
    for _ in 0..10_000 {
        black_box(render_card(
            "◈",
            "bigdisk",
            "Archive status",
            Some("● ACTIVE"),
            Some("One low-I/O worker is active."),
            &fields,
            None,
            None,
        ));
    }
    let telegram_elapsed = started.elapsed();
    assert!(
        telegram_elapsed < Duration::from_secs(2),
        "10k Telegram cards regressed: {telegram_elapsed:?}"
    );

    println!(
        "presentation: 500 TUI={tui_elapsed:?}; 10k CLI={cli_elapsed:?}; 10k Telegram={telegram_elapsed:?}"
    );
}
