//! Upload dashboard state machine.
//!
//! Tracks per-item and per-file upload progress with byte-level granularity,
//! rate limit status, and throughput sampling.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ia_core::upload::{UploadProgress, UploadProgressStatus};

use super::widgets::ThroughputTracker;

// ---------------------------------------------------------------------------
// Error tracking
// ---------------------------------------------------------------------------

/// A single error event tracked by the dashboard.
#[derive(Debug, Clone)]
pub struct ErrorEntry {
    /// Item identifier this error belongs to.
    pub identifier: String,
    /// File key (e.g., `file.txt`).
    pub file: String,
    /// Human-readable error message (sanitized, no XML).
    pub message: String,
    /// When this error occurred.
    pub timestamp: Instant,
    /// Whether this file was later uploaded successfully.
    pub resolved: bool,
}

/// Extract an error category from the error message for grouping.
/// Returns the S3 error code if present, or a generic label.
pub fn error_category(message: &str) -> &str {
    // S3 errors from single.rs are formatted as "Code: message"
    if let Some(colon_pos) = message.find(':') {
        let code = message[..colon_pos].trim();
        // Only treat it as a code if it looks like a PascalCase identifier
        if !code.is_empty()
            && code.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && code.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return code;
        }
    }
    if message.contains("timeout") || message.contains("Timeout") {
        return "Timeout";
    }
    if message.starts_with("HTTP ") {
        return "HTTP Error";
    }
    "Other"
}

// ---------------------------------------------------------------------------
// Per-item status
// ---------------------------------------------------------------------------

/// Status of a single item in the upload batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadItemStatus {
    Pending,
    Verifying,
    Uploading,
    RateLimited,
    Complete,
    Failed(String),
}

// ---------------------------------------------------------------------------
// Per-item state
// ---------------------------------------------------------------------------

/// Aggregated state for one item being uploaded.
#[derive(Debug, Clone)]
pub struct UploadItemState {
    pub identifier: String,
    pub status: UploadItemStatus,
    pub files_total: usize,
    pub files_completed: usize,
    pub files_skipped: usize,
    pub files_failed: usize,
    pub bytes_uploaded: u64,
    pub started_at: Instant,
    /// True once an `Enumerated` event has set `files_total` authoritatively.
    enumerated: bool,
    /// Completed files: (name, size).
    pub completed_file_names: Vec<(String, u64)>,
    /// Skipped files: (name, size).
    pub skipped_file_names: Vec<(String, u64)>,
    /// Failed files: (name, error).
    pub failed_file_names: Vec<(String, String)>,
    /// All files seen via Verifying events: (name, size).
    pub known_file_names: Vec<(String, u64)>,
    /// Last file that failed: (name, timestamp) — for temporary flash display.
    pub last_error_flash: Option<(String, Instant)>,
}

impl UploadItemState {
    /// Per-item throughput in bytes/sec.
    #[must_use]
    #[allow(dead_code)] // Will be used by batch dashboard (Task 9)
    pub fn throughput(&self) -> f64 {
        let secs = self.started_at.elapsed().as_secs_f64();
        if secs > 0.0 {
            self.bytes_uploaded as f64 / secs
        } else {
            0.0
        }
    }
}

// ---------------------------------------------------------------------------
// Per-file progress
// ---------------------------------------------------------------------------

/// Progress state for a single file currently being uploaded.
#[derive(Debug, Clone)]
pub struct UploadFileProgress {
    pub name: String,
    pub identifier: String,
    pub bytes_sent: u64,
    pub total_bytes: u64,
    pub status: UploadProgressStatus,
    #[allow(dead_code)] // Will be used for per-file ETA display
    pub started_at: Instant,
}

// ---------------------------------------------------------------------------
// File display types for tree view
// ---------------------------------------------------------------------------

/// Display status for a file in the tree view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileDisplayStatus {
    Active,
    Completed,
    Skipped,
    Failed(String),
    Pending,
}

/// Entry for rendering a file in the expandable item tree.
#[derive(Debug, Clone)]
pub struct FileDisplayEntry {
    pub name: String,
    pub size: u64,
    pub status: FileDisplayStatus,
    /// For active files: bytes sent so far.
    pub bytes_sent: u64,
    /// For active files: current upload status from core.
    pub upload_status: Option<UploadProgressStatus>,
}

// ---------------------------------------------------------------------------
// Global TUI state
// ---------------------------------------------------------------------------

/// Shared state for the upload TUI dashboard.
///
/// Analogous to [`TuiState`](super::app::TuiState) for downloads but
/// tailored to upload semantics: verifying, rate limiting, S3 task counts.
#[derive(Debug, Clone)]
pub struct UploadTuiState {
    pub items: Vec<UploadItemState>,
    /// O(1) lookup from identifier to index in `items`.
    pub item_index: HashMap<String, usize>,
    pub files_total: usize,
    pub files_completed: usize,
    pub files_skipped: usize,
    pub files_failed: usize,
    pub bytes_uploaded: u64,
    /// Bytes from successfully completed files only (excludes failed uploads).
    pub bytes_completed: u64,
    pub bytes_total: u64,
    /// Active file uploads, keyed by `file_key(identifier, key)`.
    pub active_files: HashMap<String, UploadFileProgress>,
    pub completed_files: VecDeque<String>,
    pub failed_files: Vec<ErrorEntry>,
    pub throughput: ThroughputTracker,
    pub done: bool,
    /// Error timestamps for the sparkline histogram (errors per minute).
    pub error_timestamps: Vec<Instant>,
    /// When the upload session started (for relative time axis).
    pub session_start: Instant,
}

impl UploadTuiState {
    /// Create a new state, pre-populating one [`UploadItemState`] per identifier.
    #[must_use]
    pub fn new(identifiers: &[String]) -> Self {
        let items: Vec<UploadItemState> = identifiers
            .iter()
            .map(|id| UploadItemState {
                identifier: id.clone(),
                status: UploadItemStatus::Pending,
                files_total: 0,
                files_completed: 0,
                files_skipped: 0,
                files_failed: 0,
                bytes_uploaded: 0,
                started_at: Instant::now(),
                enumerated: false,
                completed_file_names: Vec::new(),
                skipped_file_names: Vec::new(),
                failed_file_names: Vec::new(),
                known_file_names: Vec::new(),
                last_error_flash: None,
            })
            .collect();

        let item_index: HashMap<String, usize> = identifiers
            .iter()
            .enumerate()
            .map(|(i, id)| (id.clone(), i))
            .collect();

        Self {
            items,
            item_index,
            files_total: 0,
            files_completed: 0,
            files_skipped: 0,
            files_failed: 0,
            bytes_uploaded: 0,
            bytes_completed: 0,
            bytes_total: 0,
            active_files: HashMap::new(),
            completed_files: VecDeque::new(),
            failed_files: Vec::new(),
            throughput: ThroughputTracker::new(),
            done: false,
            error_timestamps: Vec::new(),
            session_start: Instant::now(),
        }
    }

    /// Composite key for `active_files` that avoids collisions when multiple
    /// items contain files with the same S3 key.
    #[must_use]
    pub fn file_key(identifier: &str, key: &str) -> String {
        format!("{identifier}\0{key}")
    }

    /// Process a single progress event and update all derived state.
    pub fn update(&mut self, p: UploadProgress) {
        let fk = Self::file_key(&p.identifier, &p.key);

        // ── Per-item state ──────────────────────────────────────────
        if let Some(&idx) = self.item_index.get(&p.identifier) {
            let item = &mut self.items[idx];
            match p.status {
                UploadProgressStatus::Enumerated {
                    files_count,
                    bytes_total,
                } => {
                    // Set the authoritative file count from the enumeration pass.
                    // Verifying events also increment files_total, but resumed
                    // files skip Verifying — so Enumerated is the reliable source.
                    item.files_total = files_count;
                    item.enumerated = true;
                    let _ = bytes_total; // tracked globally, not per-item
                }
                UploadProgressStatus::Verifying => {
                    if item.status == UploadItemStatus::Pending {
                        item.status = UploadItemStatus::Verifying;
                        item.started_at = Instant::now();
                    }
                    // Only increment files_total from Verifying when no Enumerated
                    // event was received (backwards compat with test helpers).
                    if !item.enumerated && !self.active_files.contains_key(&fk) {
                        item.files_total += 1;
                    }
                    // Track known files (deduplicate on name).
                    if !item.known_file_names.iter().any(|(n, _)| n == &p.key) {
                        item.known_file_names.push((p.key.clone(), p.total_bytes));
                    }
                }
                UploadProgressStatus::Uploading => {
                    if matches!(
                        item.status,
                        UploadItemStatus::Pending
                            | UploadItemStatus::Verifying
                            | UploadItemStatus::RateLimited
                    ) {
                        item.status = UploadItemStatus::Uploading;
                    }
                    if let Some(fp) = self.active_files.get(&fk) {
                        let delta = p.bytes_sent.saturating_sub(fp.bytes_sent);
                        item.bytes_uploaded += delta;
                    }
                }
                UploadProgressStatus::WaitingRateLimit => {
                    item.status = UploadItemStatus::RateLimited;
                }
                UploadProgressStatus::Retrying => {
                    // Treat the same as rate limited in the TUI
                    item.status = UploadItemStatus::RateLimited;
                }
                UploadProgressStatus::Complete => {
                    item.files_completed += 1;
                    item.completed_file_names
                        .push((p.key.clone(), p.total_bytes));
                    // Account for any remaining byte delta.
                    if let Some(fp) = self.active_files.get(&fk) {
                        let delta = p.bytes_sent.saturating_sub(fp.bytes_sent);
                        item.bytes_uploaded += delta;
                    } else {
                        item.bytes_uploaded += p.bytes_sent;
                    }
                    // If all files for this item are done, mark it complete.
                    if item.files_total > 0
                        && item.files_completed + item.files_skipped + item.files_failed
                            >= item.files_total
                    {
                        if item.files_failed > 0 {
                            item.status = UploadItemStatus::Failed(format!(
                                "{} file(s) failed",
                                item.files_failed
                            ));
                        } else {
                            item.status = UploadItemStatus::Complete;
                        }
                    }
                }
                UploadProgressStatus::Skipped | UploadProgressStatus::Resumed => {
                    item.files_skipped += 1;
                    item.skipped_file_names.push((p.key.clone(), p.total_bytes));
                    if item.files_total > 0
                        && item.files_completed + item.files_skipped + item.files_failed
                            >= item.files_total
                    {
                        item.status = UploadItemStatus::Complete;
                    }
                }
                UploadProgressStatus::Failed(ref msg) => {
                    item.files_failed += 1;
                    item.last_error_flash = Some((p.key.clone(), Instant::now()));
                    item.failed_file_names
                        .push((p.key.clone(), sanitize_error(msg)));
                    if item.files_total > 0
                        && item.files_completed + item.files_skipped + item.files_failed
                            >= item.files_total
                    {
                        item.status = UploadItemStatus::Failed(format!(
                            "{} file(s) failed",
                            item.files_failed
                        ));
                    }
                }
            }
        }

        // ── Global state ────────────────────────────────────────────
        match p.status {
            UploadProgressStatus::Enumerated {
                files_count,
                bytes_total,
            } => {
                // Authoritative totals from the enumeration pass.
                self.files_total += files_count;
                self.bytes_total += bytes_total;
            }
            UploadProgressStatus::Verifying => {
                // Guard: only count a file once (prevents double-count on retry).
                if self.active_files.contains_key(&fk) {
                    return;
                }
                // Only increment global files_total from Verifying when this
                // item's Enumerated event hasn't already set the count.
                let item_enumerated = self
                    .item_index
                    .get(&p.identifier)
                    .and_then(|&idx| self.items.get(idx))
                    .is_some_and(|item| item.enumerated);
                if !item_enumerated {
                    self.files_total += 1;
                    self.bytes_total += p.total_bytes;
                }
                self.active_files.insert(
                    fk,
                    UploadFileProgress {
                        name: p.key,
                        identifier: p.identifier,
                        bytes_sent: 0,
                        total_bytes: p.total_bytes,
                        status: UploadProgressStatus::Verifying,
                        started_at: Instant::now(),
                    },
                );
            }
            UploadProgressStatus::Uploading => {
                if let Some(fp) = self.active_files.get_mut(&fk) {
                    let delta = p.bytes_sent.saturating_sub(fp.bytes_sent);
                    self.bytes_uploaded += delta;
                    fp.bytes_sent = p.bytes_sent;
                    fp.status = UploadProgressStatus::Uploading;
                }
            }
            UploadProgressStatus::WaitingRateLimit => {
                if let Some(fp) = self.active_files.get_mut(&fk) {
                    fp.status = UploadProgressStatus::WaitingRateLimit;
                }
            }
            UploadProgressStatus::Retrying => {
                if let Some(fp) = self.active_files.get_mut(&fk) {
                    fp.status = UploadProgressStatus::Retrying;
                }
            }
            UploadProgressStatus::Complete => {
                if let Some(fp) = self.active_files.remove(&fk) {
                    let delta = p.bytes_sent.saturating_sub(fp.bytes_sent);
                    self.bytes_uploaded += delta;
                } else {
                    self.bytes_uploaded += p.bytes_sent;
                }
                self.bytes_completed += p.total_bytes;
                self.files_completed += 1;
                self.completed_files.push_back(p.key);
                if self.completed_files.len() > 10 {
                    self.completed_files.pop_front();
                }
            }
            UploadProgressStatus::Skipped | UploadProgressStatus::Resumed => {
                self.active_files.remove(&fk);
                self.files_skipped += 1;
            }
            UploadProgressStatus::Failed(msg) => {
                self.active_files.remove(&fk);
                self.files_failed += 1;
                let now = Instant::now();
                self.error_timestamps.push(now);
                self.failed_files.push(ErrorEntry {
                    identifier: p.identifier,
                    file: p.key,
                    message: sanitize_error(&msg),
                    timestamp: now,
                    resolved: false,
                });
            }
        }

        // Sample throughput
        self.throughput.set_bytes(self.bytes_uploaded);
        self.throughput.maybe_sample();
    }

    /// Get all file display entries for a given identifier.
    ///
    /// Returns active files, completed, skipped, failed, and pending files.
    /// Pending = known via Verifying but not in any terminal state or active.
    #[must_use]
    pub fn files_for_item(&self, identifier: &str) -> Vec<FileDisplayEntry> {
        let mut entries = Vec::new();
        let prefix = format!("{identifier}\0");

        // Active files for this item.
        // Files still in Verifying status are not truly active — they will be
        // classified as Pending below via known_file_names instead.
        for (key, fp) in &self.active_files {
            if key.starts_with(&prefix) && fp.status != UploadProgressStatus::Verifying {
                entries.push(FileDisplayEntry {
                    name: fp.name.clone(),
                    size: fp.total_bytes,
                    status: FileDisplayStatus::Active,
                    bytes_sent: fp.bytes_sent,
                    upload_status: Some(fp.status.clone()),
                });
            }
        }

        // Get item state for completed/skipped/failed/known
        if let Some(&idx) = self.item_index.get(identifier) {
            let item = &self.items[idx];

            for (name, size) in &item.completed_file_names {
                entries.push(FileDisplayEntry {
                    name: name.clone(),
                    size: *size,
                    status: FileDisplayStatus::Completed,
                    bytes_sent: *size,
                    upload_status: None,
                });
            }

            for (name, size) in &item.skipped_file_names {
                entries.push(FileDisplayEntry {
                    name: name.clone(),
                    size: *size,
                    status: FileDisplayStatus::Skipped,
                    bytes_sent: 0,
                    upload_status: None,
                });
            }

            for (name, error) in &item.failed_file_names {
                entries.push(FileDisplayEntry {
                    name: name.clone(),
                    size: 0,
                    status: FileDisplayStatus::Failed(error.clone()),
                    bytes_sent: 0,
                    upload_status: None,
                });
            }

            // Pending: in known_file_names but not in any other category or active.
            // Only count non-Verifying files as active (Verifying = not yet uploading).
            let active_names: std::collections::HashSet<&str> = self
                .active_files
                .iter()
                .filter(|(k, fp)| {
                    k.starts_with(&prefix) && fp.status != UploadProgressStatus::Verifying
                })
                .map(|(_, fp)| fp.name.as_str())
                .collect();
            let completed_names: std::collections::HashSet<&str> = item
                .completed_file_names
                .iter()
                .map(|(n, _)| n.as_str())
                .collect();
            let skipped_names: std::collections::HashSet<&str> = item
                .skipped_file_names
                .iter()
                .map(|(n, _)| n.as_str())
                .collect();
            let failed_names: std::collections::HashSet<&str> = item
                .failed_file_names
                .iter()
                .map(|(n, _)| n.as_str())
                .collect();

            for (name, size) in &item.known_file_names {
                if !active_names.contains(name.as_str())
                    && !completed_names.contains(name.as_str())
                    && !skipped_names.contains(name.as_str())
                    && !failed_names.contains(name.as_str())
                {
                    entries.push(FileDisplayEntry {
                        name: name.clone(),
                        size: *size,
                        status: FileDisplayStatus::Pending,
                        bytes_sent: 0,
                        upload_status: None,
                    });
                }
            }
        }

        entries
    }
}

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------
// Shared dashboard lifecycle
// ---------------------------------------------------------------------------

/// Shared dashboard lifecycle: poll S3 tasks, run the event loop, collect
/// results, and print a summary. Used by both [`run_upload_tui`] and
/// [`run_upload_batch_tui`].
async fn run_dashboard_and_summarize(
    client: &ia_core::IaClient,
    state: Arc<Mutex<UploadTuiState>>,
    mut terminal: super::framework::Term,
    _guard: super::framework::TerminalGuard,
    handles: Vec<
        tokio::task::JoinHandle<
            std::result::Result<Vec<ia_core::upload::UploadResult>, ia_core::error::IaError>,
        >,
    >,
    joblog_path: Option<&std::path::Path>,
    paused: Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<()> {
    use std::time::Duration;

    use super::dashboard::MultiTabDashboard;
    use super::joblog_state::JoblogState;
    use super::s3_state::{S3TaskEntry, S3TaskState};

    // Create shared state for the multi-tab dashboard.
    let s3_state = Arc::new(Mutex::new(S3TaskState::new()));
    let joblog_state = Arc::new(Mutex::new(match joblog_path {
        Some(p) => JoblogState::open(p).unwrap_or_else(|_| JoblogState::empty()),
        None => JoblogState::empty(),
    }));

    // 1. Spawn S3 tasks polling loop (every 15s, or on manual refresh).
    //    Uses list_tasks (JSONL streaming with limit=0) which is the
    //    reliable format for the IA Tasks API.
    //    One query WITHOUT submitter filter gives true global counts.
    //    We filter locally by submitter email for user-specific counts.
    let poll_s3 = Arc::clone(&s3_state);
    let tasks_client = client.clone();
    let submitter = client.config().cookies.get("logged-in-user").map(|s| {
        urlencoding::decode(s)
            .unwrap_or(std::borrow::Cow::Borrowed(s))
            .into_owned()
    });
    let refresh_notify = Arc::new(tokio::sync::Notify::new());
    let poll_notify = Arc::clone(&refresh_notify);
    let tasks_handle = tokio::spawn(async move {
        loop {
            // Global tasks query (no submitter filter) with catalog entries.
            // Uses list_tasks which sends limit=0 for JSONL streaming. No
            // resends after a 429: the next poll is the retry.
            match ia_core::tasks::list_tasks_with_rate_limit(
                &tasks_client,
                &ia_core::tasks::TasksQuery {
                    args: Some("*s3-put*".to_string()),
                    submitter: None,
                    catalog: Some(true),
                    history: Some(false),
                    summary: Some(true),
                    ..Default::default()
                },
                ia_core::retry::RateLimitRetry::new(0),
            )
            .await
            {
                Ok((summary, catalog)) => {
                    if let Ok(mut s3) = poll_s3.lock() {
                        // Convert catalog entries to S3TaskEntry for display.
                        // TaskEntry.color maps to display status: green=queued,
                        // blue=running, red=error, brown=paused.
                        let all_entries: Vec<S3TaskEntry> = catalog
                            .iter()
                            .map(|e| S3TaskEntry {
                                identifier: e.identifier.clone(),
                                cmd: e.cmd.clone(),
                                submitter: e.submitter.clone(),
                                status: match e.color.as_str() {
                                    "green" => "queued".to_string(),
                                    "blue" => "running".to_string(),
                                    "red" => "error".to_string(),
                                    "brown" => "paused".to_string(),
                                    other => other.to_string(),
                                },
                                submittime: e.submittime.clone(),
                                task_id: e.task_id,
                            })
                            .collect();

                        // Compute counts from catalog entries (more reliable than
                        // summary line which may not be present in JSONL).
                        let (mut global_queued, mut global_running, mut global_errors) =
                            (0u32, 0u32, 0u32);
                        let (mut user_queued, mut user_running, mut user_errors) =
                            (0u32, 0u32, 0u32);
                        for entry in &all_entries {
                            match entry.status.as_str() {
                                "queued" => global_queued += 1,
                                "running" => global_running += 1,
                                "error" => global_errors += 1,
                                _ => {}
                            }
                            let is_user = submitter
                                .as_ref()
                                .is_some_and(|email| entry.submitter == *email);
                            if is_user {
                                match entry.status.as_str() {
                                    "queued" => user_queued += 1,
                                    "running" => user_running += 1,
                                    "error" => user_errors += 1,
                                    _ => {}
                                }
                            }
                        }

                        // Use catalog-derived counts, with summary as fallback for global
                        let global_from_summary =
                            summary.queued + summary.running + summary.error + summary.paused;
                        let global_from_catalog = global_queued + global_running + global_errors;
                        s3.update_global_count(global_from_summary.max(global_from_catalog));
                        s3.update_global_summary(global_queued, global_running, global_errors);
                        s3.update_summary(user_queued, user_running, user_errors);

                        // Filter to user's tasks only and sort by identifier
                        // then submittime (most recent at bottom).
                        let mut user_entries: Vec<_> = all_entries
                            .into_iter()
                            .filter(|e| {
                                submitter
                                    .as_ref()
                                    .is_some_and(|email| e.submitter == *email)
                            })
                            .collect();
                        user_entries.sort_by(|a, b| {
                            a.identifier
                                .cmp(&b.identifier)
                                .then_with(|| a.submittime.cmp(&b.submittime))
                        });
                        s3.update_tasks(user_entries);
                        s3.mark_polled();
                    }
                }
                Err(e) => {
                    tracing::debug!("S3 tasks poll failed: {e}");
                    // Mark as polled even on failure so "polled Xs ago" shows
                    // time since last attempt, not "0s ago" forever.
                    if let Ok(mut s3) = poll_s3.lock() {
                        s3.mark_polled();
                    }
                }
            }

            // Wait 15s or until manual refresh is requested.
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(15)) => {}
                _ = poll_notify.notified() => {}
            }
        }
    });

    // 2. Run the dashboard event loop on a blocking thread so the async
    //    upload tasks keep running on the tokio runtime.
    let tick_rate = Duration::from_millis(100);
    let dashboard_upload = Arc::clone(&state);
    let dashboard_s3 = Arc::clone(&s3_state);
    let dashboard_joblog = Arc::clone(&joblog_state);
    let dashboard_paused = Arc::clone(&paused);
    tokio::task::spawn_blocking(move || {
        let mut dashboard = MultiTabDashboard::new(
            dashboard_upload,
            dashboard_s3,
            dashboard_joblog,
            refresh_notify,
            dashboard_paused,
        );
        super::framework::run_dashboard_sync(&mut terminal, &mut dashboard, tick_rate)
    })
    .await??;

    // 3. Clean up
    tasks_handle.abort();
    drop(_guard);

    // Let the user know if uploads are still in-flight.
    let in_flight = handles.iter().filter(|h| !h.is_finished()).count();
    if in_flight > 0 {
        eprintln!("Waiting for {in_flight} in-flight upload(s) to finish (Ctrl-C to abort)...");
    }

    // 4. Collect results and print summary
    let mut total_uploaded = 0usize;
    let mut total_skipped = 0usize;
    let mut total_failed = 0usize;
    let mut total_bytes = 0u64;

    for handle in handles {
        match handle.await {
            Ok(Ok(results)) => {
                for r in &results {
                    match &r.status {
                        ia_core::upload::UploadStatus::Uploaded => {
                            total_uploaded += 1;
                            total_bytes += r.bytes;
                        }
                        ia_core::upload::UploadStatus::Skipped
                        | ia_core::upload::UploadStatus::Resumed => {
                            total_skipped += 1;
                        }
                        ia_core::upload::UploadStatus::Failed(_) => {
                            total_failed += 1;
                        }
                        ia_core::upload::UploadStatus::DryRun => {
                            total_skipped += 1;
                        }
                        // #[non_exhaustive]: an unknown status is not a success.
                        _ => {
                            total_failed += 1;
                        }
                    }
                }
            }
            Ok(Err(e)) => {
                eprintln!("Error: {e}");
                total_failed += 1;
            }
            Err(e) => {
                eprintln!("Task panicked: {e}");
                total_failed += 1;
            }
        }
    }

    let elapsed = state
        .lock()
        .map_or(Duration::ZERO, |s| s.throughput.elapsed());
    eprintln!(
        "Uploaded {} files, {} skipped, {} failed ({}) in {:.1}s",
        total_uploaded,
        total_skipped,
        total_failed,
        crate::output::format_bytes(total_bytes),
        elapsed.as_secs_f64(),
    );

    if total_failed > 0 {
        anyhow::bail!("{total_failed} file(s) failed to upload");
    }

    Ok(())
}

/// Post-upload cleanup: remove lingering active files, mark item status, and
/// check if all items are done. Shared by both `run_upload_tui` and
/// `run_upload_batch_tui` task closures.
fn finalize_item(
    state: &Mutex<UploadTuiState>,
    id: &str,
    result: &std::result::Result<Vec<ia_core::upload::UploadResult>, ia_core::error::IaError>,
) {
    if let Ok(mut s) = state.lock() {
        let prefix = format!("{id}\0");
        s.active_files.retain(|k, _| !k.starts_with(&prefix));

        if let Some(&idx) = s.item_index.get(id) {
            match result {
                Ok(results) => {
                    // Mark resolved errors: files that failed earlier but
                    // succeeded on retry show as resolved in the errors tab.
                    for r in results {
                        if matches!(
                            &r.status,
                            ia_core::upload::UploadStatus::Uploaded
                                | ia_core::upload::UploadStatus::Resumed
                        ) {
                            for entry in &mut s.failed_files {
                                if entry.identifier == id && entry.file == r.key && !entry.resolved
                                {
                                    entry.resolved = true;
                                }
                            }
                        }
                    }

                    let item = &mut s.items[idx];
                    if !matches!(
                        item.status,
                        UploadItemStatus::Complete | UploadItemStatus::Failed(_)
                    ) {
                        if item.files_failed > 0 {
                            item.status = UploadItemStatus::Failed(format!(
                                "{} file(s) failed",
                                item.files_failed
                            ));
                        } else {
                            item.status = UploadItemStatus::Complete;
                        }
                    }
                }
                Err(e) => {
                    s.items[idx].status = UploadItemStatus::Failed(sanitize_error(&e.to_string()));
                }
            }
        }

        if s.items.iter().all(|i| {
            matches!(
                i.status,
                UploadItemStatus::Complete | UploadItemStatus::Failed(_)
            )
        }) {
            s.done = true;
        }
    }
}

/// Strip XML/HTML tags and collapse whitespace so raw S3 error bodies don't
/// clutter the dashboard. Truncates to 200 chars.
///
/// Used at the source (finalize_item) AND as a defense-in-depth safety net
/// at the rendering layer (upload_tab, errors_tab).
pub(crate) fn sanitize_error(msg: &str) -> String {
    let clean = ia_core::upload::s3_error::strip_xml(msg);
    if clean.chars().count() > 200 {
        let truncated: String = clean.chars().take(197).collect();
        format!("{truncated}...")
    } else {
        clean
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Entry point for `ia-cli upload --dashboard`.
///
/// Sets up the terminal, spawns upload tasks with progress callbacks that
/// update shared TUI state, optionally polls the S3 tasks API, and runs
/// the dashboard event loop on a blocking thread. Prints a summary line
/// after the dashboard exits.
#[allow(clippy::too_many_arguments)]
pub async fn run_upload_tui(
    client: &ia_core::IaClient,
    identifiers: Vec<String>,
    files_per_item: Vec<Vec<std::path::PathBuf>>,
    opts: ia_core::upload::UploadOpts,
    concurrency: usize,
    skip_set: Option<Arc<std::collections::HashSet<(String, String)>>>,
    joblog_path: Option<&std::path::Path>,
    file_concurrency: usize,
) -> anyhow::Result<()> {
    // Set up terminal — the guard ensures cleanup even on panic.
    let (terminal, _guard) = super::framework::setup_terminal()?;

    let state = Arc::new(Mutex::new(UploadTuiState::new(&identifiers)));
    let paused = Arc::new(std::sync::atomic::AtomicBool::new(false));

    // Semaphore to limit how many items upload concurrently
    let semaphore = Arc::new(tokio::sync::Semaphore::new(concurrency));

    // Open joblog writer if a path was provided.
    let on_result = if let Some(path) = joblog_path {
        let jl = ia_core::joblog::JoblogWriter::open(path)?;
        Some(Arc::new(move |r: &ia_core::upload::UploadResult| {
            crate::commands::upload::write_upload_result(&jl, r);
        })
            as Arc<dyn Fn(&ia_core::upload::UploadResult) + Send + Sync>)
    } else {
        None
    };

    // Spawn upload tasks (one per item)
    let mut handles = Vec::new();
    for (id, files) in identifiers.iter().zip(files_per_item.iter()) {
        let client = client.clone();
        let id = id.clone();
        let files = files.clone();
        let opts = opts.clone();
        let sem = Arc::clone(&semaphore);
        let progress_state = Arc::clone(&state);
        let cleanup_state = Arc::clone(&state);
        let skip = skip_set.clone();
        let task_paused = Arc::clone(&paused);
        let on_result = on_result.clone();

        handles.push(tokio::spawn(async move {
            let Ok(_permit) = sem.acquire().await else {
                return Err(ia_core::error::IaError::Config(
                    "upload semaphore closed".into(),
                ));
            };
            let progress_fn: Arc<dyn Fn(UploadProgress) + Send + Sync> =
                Arc::new(move |p: UploadProgress| {
                    if let Ok(mut s) = progress_state.lock() {
                        s.update(p);
                    }
                });
            let result = ia_core::upload::upload_item(
                &client,
                &id,
                &files,
                &opts,
                Some(progress_fn),
                skip.as_deref(),
                on_result,
                file_concurrency,
                Some(task_paused),
            )
            .await;

            finalize_item(&cleanup_state, &id, &result);
            result
        }));
    }

    run_dashboard_and_summarize(
        client,
        state,
        terminal,
        _guard,
        handles,
        joblog_path,
        paused,
    )
    .await
}

// ---------------------------------------------------------------------------
// Batch (import) entry point
// ---------------------------------------------------------------------------

/// Entry point for `ia-cli upload --spreadsheet <FILE> --dashboard`.
///
/// Validates the spreadsheet's item groups (`batch::validate_batch`), then
/// runs the upload dashboard with per-item concurrency
/// controlled by a semaphore matching the `--jobs` parameter.
pub async fn run_upload_batch_tui(
    client: &ia_core::IaClient,
    groups: Vec<ia_core::upload::batch::ItemGroup>,
    opts: ia_core::upload::UploadOpts,
    jobs: usize,
    skip_set: Option<Arc<std::collections::HashSet<(String, String)>>>,
    joblog_path: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    // 1. Set aside the rows the joblog records as uploaded whose files are
    //    gone (#261), then validate (the checks the plain run makes). An
    //    item with no rows left is not shown.
    let (groups, _resumed) =
        ia_core::upload::batch::set_aside_uploaded(groups, &opts, skip_set.as_deref());
    if groups.is_empty() {
        eprintln!("Nothing to upload: the joblog records every file as uploaded.");
        return Ok(());
    }
    ia_core::upload::batch::validate_batch(client, &groups, &opts).await?;

    // 2. Extract identifiers for TUI state initialization
    let identifiers: Vec<String> = groups.iter().map(|g| g.identifier.clone()).collect();

    // 3. Set up terminal — the guard ensures cleanup even on panic.
    let (terminal, _guard) = super::framework::setup_terminal()?;
    let state = Arc::new(Mutex::new(UploadTuiState::new(&identifiers)));
    let paused = Arc::new(std::sync::atomic::AtomicBool::new(false));

    // 4. Spawn upload tasks (one per item group, with concurrency semaphore)
    let semaphore = Arc::new(tokio::sync::Semaphore::new(jobs));
    let mut handles = Vec::new();

    // Open joblog writer if a path was provided.
    let on_result = if let Some(path) = joblog_path {
        let jl = ia_core::joblog::JoblogWriter::open(path)?;
        Some(Arc::new(move |r: &ia_core::upload::UploadResult| {
            crate::commands::upload::write_upload_result(&jl, r);
        })
            as Arc<dyn Fn(&ia_core::upload::UploadResult) + Send + Sync>)
    } else {
        None
    };

    for group in groups {
        let client = client.clone();
        let opts = opts.clone();

        let sem = Arc::clone(&semaphore);
        let progress_state = Arc::clone(&state);
        let cleanup_state = Arc::clone(&state);
        let skip = skip_set.clone();
        let task_paused = Arc::clone(&paused);
        let on_result = on_result.clone();

        handles.push(tokio::spawn(async move {
            let Ok(_permit) = sem.acquire().await else {
                return Err(ia_core::error::IaError::Config(
                    "upload semaphore closed".into(),
                ));
            };
            let id = group.identifier.clone();

            let progress_fn: Arc<dyn Fn(UploadProgress) + Send + Sync> =
                Arc::new(move |p: UploadProgress| {
                    if let Ok(mut s) = progress_state.lock() {
                        s.update(p);
                    }
                });
            // An item that fails as a whole still logs each of its files
            // as failed (#254).
            let result = ia_core::upload::batch::upload_group(
                &client,
                &group,
                &opts,
                Some(progress_fn),
                skip.as_deref(),
                on_result,
                1, // sequential within batch items; concurrency is across items
                Some(task_paused),
            )
            .await;

            finalize_item(&cleanup_state, &id, &result);
            result
        }));
    }

    // 5-7. Run dashboard lifecycle (tasks polling, event loop, summary).
    run_dashboard_and_summarize(
        client,
        state,
        terminal,
        _guard,
        handles,
        joblog_path,
        paused,
    )
    .await
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper to build an `UploadProgress` event.
    fn progress(
        id: &str,
        key: &str,
        bytes_sent: u64,
        total_bytes: u64,
        status: UploadProgressStatus,
    ) -> UploadProgress {
        UploadProgress {
            identifier: id.to_string(),
            key: key.to_string(),
            bytes_sent,
            total_bytes,
            status,
        }
    }

    // 1. Single file: Verifying → Uploading (with bytes) → Complete
    #[test]
    fn test_single_file_progress_tracking() {
        let mut state = UploadTuiState::new(&["item-a".to_string()]);

        // Verifying — registers the file
        state.update(progress(
            "item-a",
            "file.txt",
            0,
            1000,
            UploadProgressStatus::Verifying,
        ));
        assert_eq!(state.files_total, 1);
        assert_eq!(state.bytes_total, 1000);
        assert_eq!(state.active_files.len(), 1);
        assert_eq!(state.items[0].status, UploadItemStatus::Verifying);
        assert_eq!(state.items[0].files_total, 1);

        // Uploading — partial bytes
        state.update(progress(
            "item-a",
            "file.txt",
            400,
            1000,
            UploadProgressStatus::Uploading,
        ));
        assert_eq!(state.bytes_uploaded, 400);
        assert_eq!(state.items[0].status, UploadItemStatus::Uploading);
        assert_eq!(state.items[0].bytes_uploaded, 400);

        // Uploading — more bytes
        state.update(progress(
            "item-a",
            "file.txt",
            800,
            1000,
            UploadProgressStatus::Uploading,
        ));
        assert_eq!(state.bytes_uploaded, 800);
        assert_eq!(state.items[0].bytes_uploaded, 800);

        // Complete
        state.update(progress(
            "item-a",
            "file.txt",
            1000,
            1000,
            UploadProgressStatus::Complete,
        ));
        assert_eq!(state.bytes_uploaded, 1000);
        assert_eq!(state.files_completed, 1);
        assert!(state.active_files.is_empty());
        assert_eq!(
            state.completed_files,
            VecDeque::from(vec!["file.txt".to_string()])
        );
        assert_eq!(state.items[0].status, UploadItemStatus::Complete);
        assert_eq!(state.items[0].bytes_uploaded, 1000);
    }

    // 2. Two items, verify independent tracking
    #[test]
    fn test_batch_progress_multiple_items() {
        let mut state = UploadTuiState::new(&["item-a".to_string(), "item-b".to_string()]);

        // Verify and upload item-a
        state.update(progress(
            "item-a",
            "a.txt",
            0,
            500,
            UploadProgressStatus::Verifying,
        ));
        state.update(progress(
            "item-b",
            "b.txt",
            0,
            300,
            UploadProgressStatus::Verifying,
        ));

        assert_eq!(state.files_total, 2);
        assert_eq!(state.bytes_total, 800);
        assert_eq!(state.items[0].files_total, 1);
        assert_eq!(state.items[1].files_total, 1);

        // Progress on item-a
        state.update(progress(
            "item-a",
            "a.txt",
            250,
            500,
            UploadProgressStatus::Uploading,
        ));
        assert_eq!(state.items[0].bytes_uploaded, 250);
        assert_eq!(state.items[1].bytes_uploaded, 0);
        assert_eq!(state.bytes_uploaded, 250);

        // Progress on item-b
        state.update(progress(
            "item-b",
            "b.txt",
            150,
            300,
            UploadProgressStatus::Uploading,
        ));
        assert_eq!(state.items[0].bytes_uploaded, 250);
        assert_eq!(state.items[1].bytes_uploaded, 150);
        assert_eq!(state.bytes_uploaded, 400);

        // Complete item-a
        state.update(progress(
            "item-a",
            "a.txt",
            500,
            500,
            UploadProgressStatus::Complete,
        ));
        assert_eq!(state.items[0].status, UploadItemStatus::Complete);
        assert_eq!(state.items[1].status, UploadItemStatus::Uploading);
        assert_eq!(state.bytes_uploaded, 650);

        // Complete item-b
        state.update(progress(
            "item-b",
            "b.txt",
            300,
            300,
            UploadProgressStatus::Complete,
        ));
        assert_eq!(state.items[1].status, UploadItemStatus::Complete);
        assert_eq!(state.bytes_uploaded, 800);
        assert_eq!(state.files_completed, 2);
    }

    // 3. WaitingRateLimit updates item status
    #[test]
    fn test_rate_limit_tracking() {
        let mut state = UploadTuiState::new(&["item-a".to_string()]);

        state.update(progress(
            "item-a",
            "file.txt",
            0,
            1000,
            UploadProgressStatus::Verifying,
        ));
        state.update(progress(
            "item-a",
            "file.txt",
            200,
            1000,
            UploadProgressStatus::Uploading,
        ));
        assert_eq!(state.items[0].status, UploadItemStatus::Uploading);

        // Rate limited
        state.update(progress(
            "item-a",
            "file.txt",
            200,
            1000,
            UploadProgressStatus::WaitingRateLimit,
        ));
        assert_eq!(state.items[0].status, UploadItemStatus::RateLimited);

        // File status in active_files should also reflect rate limit
        let fk = UploadTuiState::file_key("item-a", "file.txt");
        assert_eq!(
            state.active_files[&fk].status,
            UploadProgressStatus::WaitingRateLimit
        );

        // Resuming upload after rate limit clears
        state.update(progress(
            "item-a",
            "file.txt",
            500,
            1000,
            UploadProgressStatus::Uploading,
        ));
        assert_eq!(state.items[0].status, UploadItemStatus::Uploading);
        assert_eq!(state.bytes_uploaded, 500);
    }

    // 4. Files properly counted, removed from active
    #[test]
    fn test_skipped_files() {
        let mut state = UploadTuiState::new(&["item-a".to_string()]);

        state.update(progress(
            "item-a",
            "a.txt",
            0,
            500,
            UploadProgressStatus::Verifying,
        ));
        state.update(progress(
            "item-a",
            "b.txt",
            0,
            300,
            UploadProgressStatus::Verifying,
        ));
        assert_eq!(state.active_files.len(), 2);
        assert_eq!(state.items[0].files_total, 2);

        // Skip a.txt
        state.update(progress(
            "item-a",
            "a.txt",
            0,
            500,
            UploadProgressStatus::Skipped,
        ));
        assert_eq!(state.files_skipped, 1);
        assert_eq!(state.active_files.len(), 1);
        assert_eq!(state.items[0].files_skipped, 1);
        // Bytes should not increase from a skip
        assert_eq!(state.bytes_uploaded, 0);

        // Complete b.txt
        state.update(progress(
            "item-a",
            "b.txt",
            300,
            300,
            UploadProgressStatus::Complete,
        ));
        assert_eq!(state.files_completed, 1);
        assert_eq!(state.items[0].status, UploadItemStatus::Complete);
        assert!(state.active_files.is_empty());
    }

    // 5. Failed files in failed_files vec
    #[test]
    fn test_failed_files_tracked_as_errors() {
        let mut state = UploadTuiState::new(&["item-a".to_string()]);

        state.update(progress(
            "item-a",
            "good.txt",
            0,
            200,
            UploadProgressStatus::Verifying,
        ));
        state.update(progress(
            "item-a",
            "bad.txt",
            0,
            100,
            UploadProgressStatus::Verifying,
        ));

        // Fail bad.txt
        state.update(progress(
            "item-a",
            "bad.txt",
            0,
            100,
            UploadProgressStatus::Failed("503 after 10 retries: SlowDown".into()),
        ));
        assert_eq!(state.files_failed, 1);
        assert_eq!(state.failed_files.len(), 1);
        assert_eq!(state.failed_files[0].file, "bad.txt");
        assert_eq!(
            state.failed_files[0].message,
            "503 after 10 retries: SlowDown"
        );
        assert_eq!(state.items[0].files_failed, 1);
        assert!(state
            .active_files
            .contains_key(&UploadTuiState::file_key("item-a", "good.txt")));
        assert!(!state
            .active_files
            .contains_key(&UploadTuiState::file_key("item-a", "bad.txt")));

        // Complete good.txt — item should be Failed because of bad.txt
        state.update(progress(
            "item-a",
            "good.txt",
            200,
            200,
            UploadProgressStatus::Complete,
        ));
        assert!(matches!(state.items[0].status, UploadItemStatus::Failed(_)));
    }

    // 7. Multiple Uploading events, verify cumulative bytes are correct (not double-counted)
    #[test]
    fn test_byte_delta_tracking() {
        let mut state = UploadTuiState::new(&["item-a".to_string()]);

        state.update(progress(
            "item-a",
            "file.txt",
            0,
            1000,
            UploadProgressStatus::Verifying,
        ));
        assert_eq!(state.bytes_uploaded, 0);

        // First chunk: 0 → 100
        state.update(progress(
            "item-a",
            "file.txt",
            100,
            1000,
            UploadProgressStatus::Uploading,
        ));
        assert_eq!(state.bytes_uploaded, 100);
        assert_eq!(state.items[0].bytes_uploaded, 100);

        // Second chunk: 100 → 350
        state.update(progress(
            "item-a",
            "file.txt",
            350,
            1000,
            UploadProgressStatus::Uploading,
        ));
        assert_eq!(state.bytes_uploaded, 350);
        assert_eq!(state.items[0].bytes_uploaded, 350);

        // Third chunk: 350 → 700
        state.update(progress(
            "item-a",
            "file.txt",
            700,
            1000,
            UploadProgressStatus::Uploading,
        ));
        assert_eq!(state.bytes_uploaded, 700);
        assert_eq!(state.items[0].bytes_uploaded, 700);

        // Complete: 700 → 1000
        state.update(progress(
            "item-a",
            "file.txt",
            1000,
            1000,
            UploadProgressStatus::Complete,
        ));
        assert_eq!(state.bytes_uploaded, 1000);
        assert_eq!(state.items[0].bytes_uploaded, 1000);
        // No double-counting — total should match total_bytes exactly
        assert_eq!(state.bytes_uploaded, state.bytes_total);
    }

    // --- Bounded completed_files ---

    #[test]
    fn completed_files_bounded() {
        let mut state = UploadTuiState::new(&["item-1".into()]);
        for i in 0..20 {
            state.update(progress(
                "item-1",
                &format!("file-{i}.txt"),
                0,
                100,
                UploadProgressStatus::Verifying,
            ));
            state.update(progress(
                "item-1",
                &format!("file-{i}.txt"),
                100,
                100,
                UploadProgressStatus::Complete,
            ));
        }
        assert!(state.completed_files.len() <= 10);
        assert_eq!(state.completed_files.back().unwrap(), "file-19.txt");
    }

    #[test]
    fn test_per_item_file_names_tracked() {
        let mut state = UploadTuiState::new(&["item-a".to_string()]);

        // Verifying — should add to known_file_names
        state.update(progress(
            "item-a",
            "file1.txt",
            0,
            100,
            UploadProgressStatus::Verifying,
        ));
        state.update(progress(
            "item-a",
            "file2.txt",
            0,
            200,
            UploadProgressStatus::Verifying,
        ));

        let item = &state.items[0];
        assert_eq!(item.known_file_names.len(), 2);
        assert_eq!(item.known_file_names[0], ("file1.txt".to_string(), 100));
        assert_eq!(item.known_file_names[1], ("file2.txt".to_string(), 200));

        // Complete file1
        state.update(progress(
            "item-a",
            "file1.txt",
            100,
            100,
            UploadProgressStatus::Complete,
        ));
        let item = &state.items[0];
        assert_eq!(item.completed_file_names.len(), 1);
        assert_eq!(item.completed_file_names[0], ("file1.txt".to_string(), 100));

        // Skip file2
        state.update(progress(
            "item-a",
            "file2.txt",
            0,
            200,
            UploadProgressStatus::Skipped,
        ));
        let item = &state.items[0];
        assert_eq!(item.skipped_file_names.len(), 1);
        assert_eq!(item.skipped_file_names[0], ("file2.txt".to_string(), 200));
    }

    #[test]
    fn test_files_for_item_returns_all_statuses() {
        let mut state = UploadTuiState::new(&["item-a".to_string()]);

        // Set up various file states
        state.update(progress(
            "item-a",
            "active.txt",
            0,
            500,
            UploadProgressStatus::Verifying,
        ));
        state.update(progress(
            "item-a",
            "done.txt",
            0,
            100,
            UploadProgressStatus::Verifying,
        ));
        state.update(progress(
            "item-a",
            "skip.txt",
            0,
            200,
            UploadProgressStatus::Verifying,
        ));
        state.update(progress(
            "item-a",
            "fail.txt",
            0,
            300,
            UploadProgressStatus::Verifying,
        ));
        state.update(progress(
            "item-a",
            "pending.txt",
            0,
            400,
            UploadProgressStatus::Verifying,
        ));

        // Move files to various states
        state.update(progress(
            "item-a",
            "active.txt",
            100,
            500,
            UploadProgressStatus::Uploading,
        ));
        state.update(progress(
            "item-a",
            "done.txt",
            100,
            100,
            UploadProgressStatus::Complete,
        ));
        state.update(progress(
            "item-a",
            "skip.txt",
            0,
            200,
            UploadProgressStatus::Skipped,
        ));
        state.update(progress(
            "item-a",
            "fail.txt",
            0,
            300,
            UploadProgressStatus::Failed("upload error".into()),
        ));

        let files = state.files_for_item("item-a");
        assert_eq!(files.len(), 5);

        // Check each status is represented
        assert!(files
            .iter()
            .any(|f| f.name == "active.txt" && f.status == FileDisplayStatus::Active));
        assert!(files
            .iter()
            .any(|f| f.name == "done.txt" && f.status == FileDisplayStatus::Completed));
        assert!(files
            .iter()
            .any(|f| f.name == "skip.txt" && f.status == FileDisplayStatus::Skipped));
        assert!(files
            .iter()
            .any(|f| matches!(&f.status, FileDisplayStatus::Failed(_)) && f.name == "fail.txt"));
        assert!(files
            .iter()
            .any(|f| f.name == "pending.txt" && f.status == FileDisplayStatus::Pending));
    }

    #[test]
    fn test_files_for_item_pending_derived() {
        let mut state = UploadTuiState::new(&["item-a".to_string()]);

        // Register 3 files as known
        state.update(progress(
            "item-a",
            "a.txt",
            0,
            100,
            UploadProgressStatus::Verifying,
        ));
        state.update(progress(
            "item-a",
            "b.txt",
            0,
            200,
            UploadProgressStatus::Verifying,
        ));
        state.update(progress(
            "item-a",
            "c.txt",
            0,
            300,
            UploadProgressStatus::Verifying,
        ));

        // Complete only one
        state.update(progress(
            "item-a",
            "a.txt",
            100,
            100,
            UploadProgressStatus::Complete,
        ));

        let files = state.files_for_item("item-a");
        // a.txt = completed, b.txt and c.txt are still in active_files with
        // Verifying status — they should be classified as Pending (not yet
        // actively uploading).
        let pending: Vec<_> = files
            .iter()
            .filter(|f| f.status == FileDisplayStatus::Pending)
            .collect();
        assert_eq!(pending.len(), 2);
        let active: Vec<_> = files
            .iter()
            .filter(|f| f.status == FileDisplayStatus::Active)
            .collect();
        assert_eq!(active.len(), 0);
    }
}
