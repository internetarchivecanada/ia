//! Multi-tab dashboard coordinator.
//!
//! Implements the [`Dashboard`] trait from `framework.rs`, wrapping all four
//! tabs and rendering the shared header, tab bar, and footer.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::Frame;

use super::errors_tab::ErrorsTab;
use super::framework::Dashboard;
use super::help;
use super::joblog_state::JoblogState;
use super::log_tab::LogTab;
use super::s3_state::S3TaskState;
use super::tab::TabId;
use super::tasks_tab::TasksTab;
use super::theme::Theme;
use super::upload_app::{UploadItemStatus, UploadTuiState};
use super::upload_tab::UploadTab;
use super::widgets;

pub struct MultiTabDashboard {
    pub active_tab: TabId,
    pub show_help: bool,
    quit: bool,
    theme: Theme,

    // Shared state
    upload_state: Arc<Mutex<UploadTuiState>>,
    s3_state: Arc<Mutex<S3TaskState>>,

    /// Notify to trigger an immediate S3 tasks refresh (used by 'r' key).
    refresh_notify: Arc<tokio::sync::Notify>,

    /// Shared pause flag — when true, upload tasks wait before starting new uploads.
    paused: Arc<AtomicBool>,

    // Tabs
    upload_tab: UploadTab,
    tasks_tab: TasksTab,
    log_tab: LogTab,
    errors_tab: ErrorsTab,
}

impl MultiTabDashboard {
    pub fn new(
        upload_state: Arc<Mutex<UploadTuiState>>,
        s3_state: Arc<Mutex<S3TaskState>>,
        joblog_state: Arc<Mutex<JoblogState>>,
        refresh_notify: Arc<tokio::sync::Notify>,
        paused: Arc<AtomicBool>,
    ) -> Self {
        let theme = Theme::detect();
        let upload_tab = UploadTab::new(upload_state.clone(), s3_state.clone(), paused.clone());
        Self {
            active_tab: TabId::Upload,
            show_help: false,
            quit: false,
            theme,
            upload_state: upload_state.clone(),
            s3_state: s3_state.clone(),
            refresh_notify,
            paused,
            upload_tab,
            tasks_tab: TasksTab::new(s3_state.clone()),
            log_tab: LogTab::new(joblog_state),
            errors_tab: ErrorsTab::new(upload_state, s3_state),
        }
    }

    /// Check if the active tab is in a mode that consumes all input (e.g., search).
    fn is_tab_consuming_input(&self) -> bool {
        match self.active_tab {
            TabId::Upload => self.upload_tab.search.is_active(),
            TabId::Tasks => self.tasks_tab.search.is_active(),
            TabId::Log => self.log_tab.search.is_active(),
            _ => false,
        }
    }

    /// Tick all tabs for periodic work (joblog tailing, gg timeout, etc.).
    pub fn tick_all(&mut self) {
        use super::tab::TabView;
        self.upload_tab.tick();
        self.tasks_tab.tick();
        self.log_tab.tick();
        self.errors_tab.tick();
    }
}

impl Dashboard for MultiTabDashboard {
    fn tick(&mut self) {
        self.tick_all();
    }

    fn draw(&self, frame: &mut Frame) {
        let area = frame.area();

        // Layout: header(1) + tab_bar(1) + spacer(1) + content(fill) + footer(1)
        let chunks = Layout::vertical([
            Constraint::Length(1), // header
            Constraint::Length(1), // tab bar
            Constraint::Length(1), // spacer
            Constraint::Min(0),    // content
            Constraint::Length(1), // footer
        ])
        .split(area);

        // Propagate rate-limit status from upload items to S3TaskState
        {
            let Ok(state) = self.upload_state.lock() else {
                return;
            };
            let any_rate_limited = state
                .items
                .iter()
                .any(|i| matches!(i.status, UploadItemStatus::RateLimited));
            if let Ok(mut s3) = self.s3_state.lock() {
                s3.set_rate_limited(any_rate_limited);
            }
        }

        // Draw header — command label only (stats are in the Progress pane).
        let is_paused = self.paused.load(Ordering::Relaxed);
        let command_label = if is_paused {
            "ia-cli upload \u{23f8}\u{fe0e} PAUSED"
        } else {
            "ia-cli upload"
        };
        widgets::draw_simple_header(frame, chunks[0], &self.theme, command_label);
        widgets::draw_tab_bar(frame, chunks[1], &self.theme, self.active_tab);

        // Draw active tab content.
        // Upload and Tasks tabs get shared S3+Progress panes above their content.
        use super::tab::TabView;
        match self.active_tab {
            TabId::Upload | TabId::Tasks => {
                // Split content area: top panes (4 rows) + tab content (fill).
                let content_chunks =
                    Layout::vertical([Constraint::Length(4), Constraint::Min(0)]).split(chunks[3]);

                // S3 Tasks (left 50%) + Progress (right 50%)
                let top_panes =
                    Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                        .split(content_chunks[0]);

                if let Ok(s3) = self.s3_state.lock() {
                    widgets::draw_compact_s3_panel(
                        frame,
                        top_panes[0],
                        &self.theme,
                        &widgets::S3PanelData {
                            queued: s3.queued,
                            running: s3.running,
                            errors: s3.errors,
                            global_count: s3.global_count,
                            rate_limited: s3.is_rate_limited,
                            seconds_ago: s3.seconds_since_poll(),
                        },
                    );
                }

                if let Ok(state) = self.upload_state.lock() {
                    let eta = widgets::format_eta(
                        state.bytes_total.saturating_sub(state.bytes_uploaded),
                        state.throughput.throughput(),
                    );
                    widgets::draw_progress_panel(
                        frame,
                        top_panes[1],
                        &self.theme,
                        &widgets::ProgressPanelData {
                            items_done: state
                                .items
                                .iter()
                                .filter(|i| matches!(i.status, UploadItemStatus::Complete))
                                .count(),
                            items_total: state.items.len(),
                            files_done: state.files_completed + state.files_skipped,
                            files_total: state.files_total,
                            files_failed: state.files_failed,
                            bytes_uploaded: state.bytes_completed,
                            eta,
                        },
                    );
                }

                // Pass remaining area to the tab.
                match self.active_tab {
                    TabId::Upload => self.upload_tab.draw(frame, content_chunks[1], &self.theme),
                    TabId::Tasks => self.tasks_tab.draw(frame, content_chunks[1], &self.theme),
                    _ => unreachable!(),
                }
            }
            TabId::Log => self.log_tab.draw(frame, chunks[3], &self.theme),
            TabId::Errors => self.errors_tab.draw(frame, chunks[3], &self.theme),
        }

        // Draw footer with context-sensitive hints and optional status text
        let hints = match self.active_tab {
            TabId::Upload => self.upload_tab.key_hints(),
            TabId::Tasks => self.tasks_tab.key_hints(),
            TabId::Log => self.log_tab.key_hints(),
            TabId::Errors => self.errors_tab.key_hints(),
        };
        let elapsed = self.upload_state.lock().map_or_else(
            |_| String::from("0s"),
            |s| widgets::format_elapsed(s.throughput.elapsed()),
        );
        let status = match self.active_tab {
            TabId::Upload => self.upload_tab.status_text(),
            TabId::Tasks => self.tasks_tab.status_text(),
            TabId::Log => self.log_tab.status_text(),
            TabId::Errors => self.errors_tab.status_text(),
        };
        widgets::draw_footer(frame, chunks[4], &self.theme, &hints, &elapsed, status);

        // Help overlay on top
        if self.show_help {
            help::draw_help_overlay(frame, area, &self.theme, self.active_tab);
        }
    }

    fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> bool {
        // Help overlay intercepts all keys
        if self.show_help {
            self.show_help = false;
            return true;
        }

        // Ctrl-C always quits
        if code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return true;
        }

        // When a tab is in search/input mode, route ALL keys to the tab first
        if self.is_tab_consuming_input() {
            use super::tab::TabView;
            return match self.active_tab {
                TabId::Upload => self.upload_tab.handle_key(code, modifiers),
                TabId::Tasks => self.tasks_tab.handle_key(code, modifiers),
                TabId::Log => self.log_tab.handle_key(code, modifiers),
                TabId::Errors => self.errors_tab.handle_key(code, modifiers),
            };
        }

        // Global keys (only when no tab is consuming input)
        match code {
            KeyCode::Char('q') => {
                self.quit = true;
                return true;
            }
            KeyCode::Char('?') => {
                self.show_help = true;
                return true;
            }
            KeyCode::Char('r') => {
                self.refresh_notify.notify_one();
                return true;
            }
            KeyCode::Char('p') => {
                let was_paused = self.paused.load(Ordering::Relaxed);
                self.paused.store(!was_paused, Ordering::Relaxed);
                return true;
            }
            KeyCode::Char('1') => {
                self.active_tab = TabId::Upload;
                return true;
            }
            KeyCode::Char('2') => {
                self.active_tab = TabId::Tasks;
                return true;
            }
            KeyCode::Char('3') => {
                self.active_tab = TabId::Log;
                return true;
            }
            KeyCode::Char('4') => {
                self.active_tab = TabId::Errors;
                return true;
            }
            _ => {}
        }

        // Route to active tab
        use super::tab::TabView;
        match self.active_tab {
            TabId::Upload => self.upload_tab.handle_key(code, modifiers),
            TabId::Tasks => self.tasks_tab.handle_key(code, modifiers),
            TabId::Log => self.log_tab.handle_key(code, modifiers),
            TabId::Errors => self.errors_tab.handle_key(code, modifiers),
        }
    }

    fn is_done(&self) -> bool {
        self.upload_state
            .lock()
            .map_or(true, |state| state.done && state.active_files.is_empty())
    }

    fn quit_requested(&self) -> bool {
        self.quit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyCode;

    fn make_dashboard() -> MultiTabDashboard {
        let upload_state = Arc::new(Mutex::new(UploadTuiState::new(&["test".to_string()])));
        let s3_state = Arc::new(Mutex::new(S3TaskState::new()));
        let joblog_state = Arc::new(Mutex::new(JoblogState::empty()));
        let refresh_notify = Arc::new(tokio::sync::Notify::new());
        let paused = Arc::new(AtomicBool::new(false));
        MultiTabDashboard::new(upload_state, s3_state, joblog_state, refresh_notify, paused)
    }

    #[test]
    fn test_initial_tab() {
        let d = make_dashboard();
        assert_eq!(d.active_tab, TabId::Upload);
    }

    #[test]
    fn test_tab_switching() {
        let mut d = make_dashboard();
        d.handle_key(KeyCode::Char('2'), KeyModifiers::NONE);
        assert_eq!(d.active_tab, TabId::Tasks);
        d.handle_key(KeyCode::Char('3'), KeyModifiers::NONE);
        assert_eq!(d.active_tab, TabId::Log);
        d.handle_key(KeyCode::Char('4'), KeyModifiers::NONE);
        assert_eq!(d.active_tab, TabId::Errors);
        d.handle_key(KeyCode::Char('1'), KeyModifiers::NONE);
        assert_eq!(d.active_tab, TabId::Upload);
    }

    #[test]
    fn test_quit() {
        let mut d = make_dashboard();
        assert!(!d.quit_requested());
        d.handle_key(KeyCode::Char('q'), KeyModifiers::NONE);
        assert!(d.quit_requested());
    }

    #[test]
    fn test_ctrl_c_quit() {
        let mut d = make_dashboard();
        assert!(!d.quit_requested());
        d.handle_key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(d.quit_requested());
    }

    #[test]
    fn test_help_toggle() {
        let mut d = make_dashboard();
        assert!(!d.show_help);
        d.handle_key(KeyCode::Char('?'), KeyModifiers::NONE);
        assert!(d.show_help);
        // Any key dismisses
        d.handle_key(KeyCode::Char('a'), KeyModifiers::NONE);
        assert!(!d.show_help);
    }

    #[test]
    fn test_keys_route_to_active_tab() {
        let mut d = make_dashboard();
        // j on Upload tab should be consumed by upload tab
        let consumed = d.handle_key(KeyCode::Char('j'), KeyModifiers::NONE);
        assert!(consumed);
    }

    #[test]
    fn test_is_done_initially_false() {
        let d = make_dashboard();
        assert!(!d.is_done());
    }

    #[test]
    fn test_help_blocks_tab_switch() {
        let mut d = make_dashboard();
        d.handle_key(KeyCode::Char('?'), KeyModifiers::NONE);
        assert!(d.show_help);
        // '2' should dismiss help, not switch tabs
        d.handle_key(KeyCode::Char('2'), KeyModifiers::NONE);
        assert!(!d.show_help);
        assert_eq!(d.active_tab, TabId::Upload);
    }

    #[test]
    fn test_search_mode_blocks_global_keys() {
        let mut d = make_dashboard();
        // Switch to Tasks tab and activate search
        d.handle_key(KeyCode::Char('2'), KeyModifiers::NONE);
        d.handle_key(KeyCode::Char('/'), KeyModifiers::NONE);

        // '1' should go to search, not switch tabs
        d.handle_key(KeyCode::Char('1'), KeyModifiers::NONE);
        assert_eq!(d.active_tab, TabId::Tasks);

        // 'q' should go to search, not quit
        d.handle_key(KeyCode::Char('q'), KeyModifiers::NONE);
        assert!(!d.quit_requested());

        // Escape exits search, then q quits
        d.handle_key(KeyCode::Esc, KeyModifiers::NONE);
        d.handle_key(KeyCode::Char('q'), KeyModifiers::NONE);
        assert!(d.quit_requested());
    }

    #[test]
    fn test_upload_search_mode_blocks_global_keys() {
        let mut d = make_dashboard();
        // On Upload tab, activate search
        assert_eq!(d.active_tab, TabId::Upload);
        d.handle_key(KeyCode::Char('/'), KeyModifiers::NONE);

        // '2' should go to search input, not switch tabs
        d.handle_key(KeyCode::Char('2'), KeyModifiers::NONE);
        assert_eq!(d.active_tab, TabId::Upload);

        // 'q' should go to search, not quit
        d.handle_key(KeyCode::Char('q'), KeyModifiers::NONE);
        assert!(!d.quit_requested());

        // Escape exits search
        d.handle_key(KeyCode::Esc, KeyModifiers::NONE);
        // Now q should quit
        d.handle_key(KeyCode::Char('q'), KeyModifiers::NONE);
        assert!(d.quit_requested());
    }

    #[test]
    fn test_tick_does_not_panic() {
        let mut d = make_dashboard();
        // Ensure tick_all doesn't crash with empty state
        d.tick_all();
    }

    #[test]
    fn test_pause_toggle() {
        let upload_state = Arc::new(Mutex::new(UploadTuiState::new(&["test".to_string()])));
        let s3_state = Arc::new(Mutex::new(S3TaskState::new()));
        let joblog_state = Arc::new(Mutex::new(JoblogState::empty()));
        let refresh_notify = Arc::new(tokio::sync::Notify::new());
        let paused = Arc::new(AtomicBool::new(false));
        let mut d = MultiTabDashboard::new(
            upload_state,
            s3_state,
            joblog_state,
            refresh_notify,
            paused.clone(),
        );
        assert!(!paused.load(Ordering::Relaxed));
        d.handle_key(KeyCode::Char('p'), KeyModifiers::NONE);
        assert!(paused.load(Ordering::Relaxed));
        d.handle_key(KeyCode::Char('p'), KeyModifiers::NONE);
        assert!(!paused.load(Ordering::Relaxed));
    }

    #[test]
    fn test_render_does_not_panic() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        let d = make_dashboard();
        terminal
            .draw(|frame| {
                d.draw(frame);
            })
            .unwrap();
        // If we got here without panicking, the layout and rendering logic is sound.
    }
}
