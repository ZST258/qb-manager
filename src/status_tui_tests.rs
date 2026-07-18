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

    fn render_tab(width: u16, height: u16, view: &StatusViewModel, tab: DashboardTab) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| {
                render_status_with_depth(
                    frame,
                    view,
                    DashboardState { tab, selected: 0 },
                    ColorDepth::Ansi256,
                )
            })
            .expect("render tab");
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
        assert!(rendered.contains("Tab"));
        assert!(!rendered.contains("Ctrl+C"));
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
        assert!(rendered.contains("LIVE"));
        assert!(rendered.contains('q'));
        assert!(!rendered.contains("Ctrl+C"));
    }

    #[test]
    fn footer_progressively_compacts_without_overlapping_controls() {
        let wide = render_tab(120, 30, &fixture(), DashboardTab::Overview);
        let wide_footer = wide.lines().last().unwrap();
        assert!(wide_footer.contains("● LIVE · OVERVIEW"), "{wide_footer}");
        assert!(wide_footer.contains("Tab switch"), "{wide_footer}");
        assert!(wide_footer.contains("↑↓ select"), "{wide_footer}");
        assert!(wide_footer.contains("q quit"), "{wide_footer}");
        assert!(!wide_footer.contains("Ctrl+C"));

        let medium = render_tab(70, 24, &fixture(), DashboardTab::Archive);
        let medium_footer = medium.lines().last().unwrap();
        assert!(medium_footer.contains("● LIVE · ARCHIVE"), "{medium_footer}");
        assert!(medium_footer.contains("Tab · ↑↓ · q"), "{medium_footer}");
        assert!(!medium_footer.contains("switch"));

        let narrow = render_tab(38, 18, &fixture(), DashboardTab::Issues);
        let narrow_footer = narrow.lines().last().unwrap();
        assert!(narrow_footer.contains("● LIVE"), "{narrow_footer}");
        assert!(narrow_footer.contains("Tab · ↑↓ · q"), "{narrow_footer}");

        let tiny = render_tab(28, 14, &fixture(), DashboardTab::Overview);
        let tiny_footer = tiny.lines().last().unwrap();
        assert_eq!(tiny_footer.trim(), "q quit");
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
    fn untrusted_snapshot_text_cannot_emit_terminal_controls() {
        let mut view = fixture();
        view.mode = "active\u{1b}[2J".to_owned();
        view.generated_at = "now\rforged".to_owned();
        view.qbittorrent.version = Some("5.1\u{1b}[H".to_owned());
        view.telegram.state = "healthy\nspoofed".to_owned();
        view.libraries[0].id = "cloud\u{7}main".to_owned();
        view.libraries[0].index_state = "fresh\u{1b}[3J".to_owned();
        view.archive.items[0].operation = "copy\u{1b}[2J".to_owned();
        view.issues[0].source = "archive\u{1b}[H".to_owned();
        view.issues[0].retry_at = Some("12:36\rforged".to_owned());

        for tab in DashboardTab::ALL {
            let rendered = render_tab(120, 30, &view, tab);
            assert!(
                rendered
                    .chars()
                    .all(|character| character == '\n' || !character.is_control()),
                "control character reached rendered {tab:?} frame"
            );
        }
    }

    #[test]
    fn read_only_tabs_render_from_one_snapshot() {
        let archive = render_tab(120, 30, &fixture(), DashboardTab::Archive);
        assert!(archive.contains("ARCHIVE RAIL"));
        assert!(archive.contains("SOURCE"));
        assert!(archive.contains("faststart remux"));

        let libraries = render_tab(120, 30, &fixture(), DashboardTab::Libraries);
        assert!(libraries.contains("cloud-main"));
        assert!(libraries.contains("rclone_mount"));

        let issues = render_tab(120, 30, &fixture(), DashboardTab::Issues);
        assert!(issues.contains("workspace capacity is low"));
    }

    #[test]
    fn switching_to_a_sparse_tab_clears_every_previous_frame_symbol() {
        let mut switched = Terminal::new(TestBackend::new(120, 30)).unwrap();
        switched
            .draw(|frame| {
                render_status_with_depth(
                    frame,
                    &fixture(),
                    DashboardState {
                        tab: DashboardTab::Overview,
                        selected: 0,
                    },
                    ColorDepth::Ansi256,
                )
            })
            .unwrap();
        switched
            .draw(|frame| {
                render_status_with_depth(
                    frame,
                    &fixture(),
                    DashboardState {
                        tab: DashboardTab::Libraries,
                        selected: 0,
                    },
                    ColorDepth::Ansi256,
                )
            })
            .unwrap();

        let mut fresh = Terminal::new(TestBackend::new(120, 30)).unwrap();
        fresh
            .draw(|frame| {
                render_status_with_depth(
                    frame,
                    &fixture(),
                    DashboardState {
                        tab: DashboardTab::Libraries,
                        selected: 0,
                    },
                    ColorDepth::Ansi256,
                )
            })
            .unwrap();

        assert_eq!(switched.backend().buffer(), fresh.backend().buffer());
    }

    #[test]
    fn archive_to_issues_and_shorter_content_match_fresh_frames() {
        let mut changed = Terminal::new(TestBackend::new(120, 30)).unwrap();
        changed
            .draw(|frame| {
                render_status_with_depth(
                    frame,
                    &fixture(),
                    DashboardState {
                        tab: DashboardTab::Archive,
                        selected: 1,
                    },
                    ColorDepth::Ansi256,
                )
            })
            .unwrap();
        changed
            .draw(|frame| {
                render_status_with_depth(
                    frame,
                    &fixture(),
                    DashboardState {
                        tab: DashboardTab::Issues,
                        selected: 0,
                    },
                    ColorDepth::Ansi256,
                )
            })
            .unwrap();

        let mut short = fixture();
        short.issues.clear();
        short.issue_total = 0;
        changed
            .draw(|frame| {
                render_status_with_depth(
                    frame,
                    &short,
                    DashboardState {
                        tab: DashboardTab::Issues,
                        selected: 0,
                    },
                    ColorDepth::Ansi256,
                )
            })
            .unwrap();

        let mut fresh = Terminal::new(TestBackend::new(120, 30)).unwrap();
        fresh
            .draw(|frame| {
                render_status_with_depth(
                    frame,
                    &short,
                    DashboardState {
                        tab: DashboardTab::Issues,
                        selected: 0,
                    },
                    ColorDepth::Ansi256,
                )
            })
            .unwrap();

        assert_eq!(changed.backend().buffer(), fresh.backend().buffer());
    }

    #[test]
    fn wide_narrow_wide_resize_matches_a_fresh_frame() {
        let mut resized = Terminal::new(TestBackend::new(120, 30)).unwrap();
        resized
            .draw(|frame| render_status(frame, &fixture()))
            .unwrap();
        resized.backend_mut().resize(56, 22);
        resized
            .draw(|frame| render_status(frame, &fixture()))
            .unwrap();
        resized.backend_mut().resize(120, 30);
        resized
            .draw(|frame| render_status(frame, &fixture()))
            .unwrap();

        let mut fresh = Terminal::new(TestBackend::new(120, 30)).unwrap();
        fresh
            .draw(|frame| render_status(frame, &fixture()))
            .unwrap();

        assert_eq!(resized.backend().buffer(), fresh.backend().buffer());
    }

    #[test]
    fn keyboard_controls_cover_quit_navigation_and_selection() {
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
            control_from_event(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))),
            Some(StatusControl::NextTab)
        );
        assert_eq!(
            control_from_event(Event::Key(KeyEvent::new(
                KeyCode::Char('3'),
                KeyModifiers::NONE
            ))),
            Some(StatusControl::SelectTab(DashboardTab::Libraries))
        );
        assert_eq!(
            control_from_event(Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))),
            Some(StatusControl::Move(1))
        );
        assert_eq!(
            control_from_event(Event::Resize(100, 40)),
            Some(StatusControl::Redraw)
        );
    }

    #[test]
    fn physical_clear_is_limited_to_render_boundaries() {
        let overview = RenderBoundary {
            tab: DashboardTab::Overview,
            width: 120,
            height: 30,
            stale: false,
            rendered_items: 3,
        };
        let mut tracker = RenderBoundaryTracker::default();

        // Initial entry is already cleared by TerminalSession::enter.
        assert!(!tracker.should_clear(overview));
        // Ordinary data refreshes retain the same shape and stay on Ratatui's
        // low-I/O differential rendering path.
        assert!(!tracker.should_clear(overview));

        let libraries = RenderBoundary {
            tab: DashboardTab::Libraries,
            ..overview
        };
        assert!(tracker.should_clear(libraries));
        assert!(!tracker.should_clear(libraries));

        let narrow = RenderBoundary {
            width: 78,
            ..libraries
        };
        assert!(tracker.should_clear(narrow));
        // A duplicate Resize notification for the current size cannot cause
        // a physical-clear storm.
        assert!(!tracker.should_clear(narrow));
        assert!(tracker.should_clear(libraries));

        let stale = RenderBoundary {
            stale: true,
            ..libraries
        };
        assert!(tracker.should_clear(stale));
        assert!(!tracker.should_clear(stale));

        let added = RenderBoundary {
            rendered_items: 4,
            ..stale
        };
        assert!(!tracker.should_clear(added));
        let shortened = RenderBoundary {
            rendered_items: 2,
            ..added
        };
        assert!(tracker.should_clear(shortened));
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
