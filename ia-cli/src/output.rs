use console::{style, Color};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ia_core::download::{DownloadProgress, DownloadStatus, ItemDownloadResult};
pub use ia_core::format::format_bytes;
use ia_core::upload::{UploadProgress, UploadProgressStatus, UploadResult, UploadStatus};

// ─── Shared progress style ──────────────────────────────────────────────────

/// Progress bar characters: filled, head, empty.
pub const PROGRESS_CHARS: &str = "━╸─";

/// Progress bar width for per-item bars.
/// Total line: 2 (indent) + BAR + bytes + speed + msg ≈ 78 cols.
pub const BAR_WIDTH: usize = 28;

// Icons used across all progress displays.
pub const ICON_HEADER: &str = "▸";
pub const ICON_SUCCESS: &str = "✓";
pub const ICON_ERROR: &str = "✗";
pub const ICON_SKIPPED: &str = "–";
pub const ICON_DRY_RUN: &str = "⊘";

/// The template of a per-item byte bar: bar, bytes moved and total, rate,
/// and a message.
fn item_bar_template() -> String {
    format!(
        "  {{bar:{BAR_WIDTH}.cyan/dim}} {{bytes}}/{{total_bytes}} {{bytes_per_sec:.dim}}  ({{msg}})"
    )
}

/// The shared style of a per-item byte bar.
fn item_bar_style() -> ProgressStyle {
    // The template is fixed and tested to parse (`item_bar_template_parses`);
    // the default style is a fallback only.
    ProgressStyle::with_template(&item_bar_template())
        .unwrap_or_else(|_| ProgressStyle::default_bar())
        .progress_chars(PROGRESS_CHARS)
}

/// Create a progress bar with the shared style.
fn make_progress_bar(total_bytes: u64) -> ProgressBar {
    let bar = ProgressBar::new(total_bytes);
    bar.set_style(item_bar_style());
    bar.set_message("starting...");
    bar
}

/// Print `▸ identifier` header line to stderr.
fn print_item_header(identifier: &str) {
    eprintln!("{} {}", style(ICON_HEADER).cyan(), style(identifier).bold(),);
}

/// Format transfer speed as `· X.X MiB/s`, or empty string if elapsed is zero.
fn format_speed(bytes: u64, elapsed_secs: f64) -> String {
    if elapsed_secs > 0.0 {
        format!(
            " · {}/s",
            format_bytes((bytes as f64 / elapsed_secs) as u64)
        )
    } else {
        String::new()
    }
}

/// Insert ASCII thousands separators: `1234567` -> `"1,234,567"`.
fn format_count(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

/// Format a duration like `12s`, `4m12s`, `1h23m45s`. Zero → `"0s"`.
fn format_elapsed(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h{m:02}m{s:02}s")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

/// Format a count: colored with `color` if non-zero, plain "0" otherwise.
fn colored_count(count: usize, color: Color) -> String {
    if count > 0 {
        style(count.to_string()).fg(color).to_string()
    } else {
        "0".to_string()
    }
}

/// Stats for a completed single-item operation.
struct ItemFinish<'a> {
    identifier: &'a str,
    verb: &'a str,
    files_done: usize,
    files_skipped: usize,
    files_failed: usize,
    bytes_total: u64,
    elapsed_secs: f64,
    dry_run: bool,
}

/// Print the standard item completion block to stderr.
fn print_item_finish(f: &ItemFinish<'_>) {
    let speed = format_speed(f.bytes_total, f.elapsed_secs);
    let icon = if f.dry_run {
        style(ICON_DRY_RUN).dim()
    } else if f.files_failed > 0 {
        style(ICON_ERROR).red()
    } else if f.files_done == 0 && f.files_skipped > 0 {
        style(ICON_SKIPPED).dim()
    } else {
        style(ICON_SUCCESS).green()
    };
    eprintln!(
        "{}  {} files ({}) in {:.1}s{}",
        style(f.identifier).bold(),
        f.files_done,
        format_bytes(f.bytes_total),
        f.elapsed_secs,
        style(&speed).dim(),
    );
    eprintln!(
        "  {} {} {} · {} skipped · {} errors",
        icon,
        f.files_done,
        f.verb,
        colored_count(f.files_skipped, Color::Yellow),
        colored_count(f.files_failed, Color::Red),
    );
}

/// Aggregate stats for a batch operation's summary block.
pub struct BatchSummary {
    pub items_total: usize,
    pub items_succeeded: usize,
    pub items_failed: usize,
    pub files_skipped: usize,
    pub files_failed: usize,
    pub bytes_total: u64,
    pub elapsed_secs: f64,
}

/// Print the batch summary footer to stderr.
pub fn print_batch_summary(
    summary: &BatchSummary,
    verb: &str,
    disk_statuses: Option<&[ia_core::disk_pool::DiskStatus]>,
) {
    let speed = format_speed(summary.bytes_total, summary.elapsed_secs);

    eprintln!(
        "{}",
        style("────────────────────────────────────────────────────").dim()
    );
    let errors_total = summary.files_failed + summary.items_failed;
    eprintln!(
        "{}/{} items ({} done) · {} files skipped · {} file errors",
        summary.items_succeeded,
        summary.items_total,
        style(summary.items_succeeded).green(),
        colored_count(summary.files_skipped, Color::Yellow),
        colored_count(errors_total, Color::Red),
    );
    eprintln!(
        "{} {}{}",
        format_bytes(summary.bytes_total),
        verb,
        style(&speed).dim(),
    );

    if let Some(statuses) = disk_statuses {
        let disk_line: Vec<String> = statuses
            .iter()
            .map(|ds| {
                format!(
                    "{}: {} free",
                    style(ds.path.display()).dim(),
                    format_bytes(ds.free_bytes)
                )
            })
            .collect();
        eprintln!("{}", disk_line.join(" │ "));
    }

    eprintln!("{:.1}s elapsed", summary.elapsed_secs);
}

/// Print a one-line HTTP diagnostics summary to stderr.
///
/// Shows request count, retries (429/5xx breakdown), and p50/p95 latency.
/// The count includes the download transport's requests (each `/download/`
/// request, each redirect hop to a data node, each resend), recorded
/// through `RetryStats::record_exchange`. Silent when the client made no
/// requests. Useful for diagnosing whether "slow" is archive.org
/// rate-limiting, bad data-nodes, or something else.
pub fn print_http_diagnostics(stats: &ia_core::retry::RetryStats) {
    let summary = stats.summary();
    if summary.requests_total == 0 {
        return;
    }

    let mut parts = vec![format!("{} requests", summary.requests_total)];
    if summary.retries_total > 0 || summary.status_429_count > 0 || summary.status_5xx_count > 0 {
        let mut detail = Vec::new();
        if summary.status_429_count > 0 {
            detail.push(format!("{}\u{00d7} 429", summary.status_429_count));
        }
        if summary.status_5xx_count > 0 {
            detail.push(format!("{}\u{00d7} 5xx", summary.status_5xx_count));
        }
        let detail_str = if detail.is_empty() {
            String::new()
        } else {
            format!(" ({})", detail.join(", "))
        };
        parts.push(format!("{} retries{}", summary.retries_total, detail_str));
    }
    if let Some(p) = stats.percentiles() {
        parts.push(format!("p50 {} ms", p.p50_ms));
        parts.push(format!("p95 {} ms", p.p95_ms));
    }

    eprintln!(
        "{} {}",
        style("HTTP:").dim(),
        style(parts.join(" \u{00b7} ")).dim()
    );
}

// ─── DownloadDisplay ────────────────────────────────────────────────────────

/// Single-item download progress: one aggregate bar, no dynamic insertion.
///
/// Uses a single `ProgressBar` tracking total bytes across all files.
/// The header is printed once via `eprintln!`, errors are collected and
/// printed at the end to avoid any redraw/flicker issues.
pub struct DownloadDisplay {
    identifier: String,
    bar: ProgressBar,
    per_file_bytes: Mutex<HashMap<String, u64>>,
    files_processed: Mutex<usize>,
    files_total: Mutex<usize>,
    errors: Mutex<Vec<String>>,
}

impl DownloadDisplay {
    /// Print `line` on stderr above the bar, which is redrawn after it.
    pub fn print_line(&self, line: &str) {
        self.bar.suspend(|| eprintln!("{line}"));
    }

    pub fn new(identifier: &str) -> Self {
        print_item_header(identifier);
        let bar = make_progress_bar(0);

        Self {
            identifier: identifier.to_string(),
            bar,
            per_file_bytes: Mutex::new(HashMap::new()),
            files_processed: Mutex::new(0),
            files_total: Mutex::new(0),
            errors: Mutex::new(Vec::new()),
        }
    }

    pub fn update(&self, progress: DownloadProgress) {
        match &progress.status {
            DownloadStatus::Resolving => {
                self.bar.set_message("resolving\u{2026}".to_string());
            }
            DownloadStatus::Enumerated {
                files_count,
                bytes_total,
            } => {
                self.bar.set_length(*bytes_total);
                if let Ok(mut ft) = self.files_total.lock() {
                    *ft = *files_count;
                }
                self.bar.set_message(format!("0/{files_count} files"));
            }
            DownloadStatus::Starting | DownloadStatus::Downloading => {
                if let Ok(mut map) = self.per_file_bytes.lock() {
                    map.insert(progress.file_name.clone(), progress.bytes_downloaded);
                    let total: u64 = map.values().sum();
                    self.bar.set_position(total);
                }
            }
            DownloadStatus::Complete => {
                if let Some(size) = progress.total_bytes {
                    if let Ok(mut map) = self.per_file_bytes.lock() {
                        map.insert(progress.file_name.clone(), size);
                        let total: u64 = map.values().sum();
                        self.bar.set_position(total);
                    }
                }
                let msg = match (self.files_processed.lock(), self.files_total.lock()) {
                    (Ok(mut processed), Ok(total)) => {
                        *processed += 1;
                        format!("{processed}/{total} files")
                    }
                    _ => String::new(),
                };
                if !msg.is_empty() {
                    self.bar.set_message(msg);
                }
            }
            DownloadStatus::Skipped(_) => {
                let msg = match (self.files_processed.lock(), self.files_total.lock()) {
                    (Ok(mut processed), Ok(total)) => {
                        *processed += 1;
                        format!("{processed}/{total} files")
                    }
                    _ => String::new(),
                };
                if !msg.is_empty() {
                    self.bar.set_message(msg);
                }
            }
            DownloadStatus::Failed(err) => {
                if let Ok(mut errors) = self.errors.lock() {
                    errors.push(format!(
                        "  {} {} {}",
                        style(ICON_ERROR).red(),
                        style(&progress.file_name).dim(),
                        style(format!("— {err}")).red(),
                    ));
                }
                let msg = match (self.files_processed.lock(), self.files_total.lock()) {
                    (Ok(mut processed), Ok(total)) => {
                        *processed += 1;
                        format!("{processed}/{total} files")
                    }
                    _ => String::new(),
                };
                if !msg.is_empty() {
                    self.bar.set_message(msg);
                }
            }
            DownloadStatus::Verifying => {
                self.bar
                    .set_message(format!("verifying {}\u{2026}", progress.file_name));
            }
        }
    }

    /// Clear the progress bar on cancellation. Caller is responsible for
    /// any "Interrupted." marker printed to stderr.
    pub fn finish_cancelled(&self) {
        self.bar.finish_and_clear();
    }

    pub fn finish(&self, result: &ItemDownloadResult, destdir: &Path) {
        self.bar.finish_and_clear();

        // Print collected errors
        if let Ok(errors) = self.errors.lock() {
            for err in errors.iter() {
                eprintln!("{err}");
            }
        }

        print_item_finish(&ItemFinish {
            identifier: &self.identifier,
            verb: "downloaded",
            files_done: result.files_downloaded,
            files_skipped: result.files_skipped,
            files_failed: result.files_failed,
            bytes_total: result.bytes_total,
            elapsed_secs: result.elapsed.as_secs_f64(),
            dry_run: false,
        });

        if let Some(free) = disk_space_free(destdir) {
            eprintln!(
                "  {}: {} free",
                style(destdir.display()).dim(),
                format_bytes(free)
            );
        }
    }
}

// ─── BatchDisplay ───────────────────────────────────────────────────────────

pub struct BatchDisplay {
    multi: MultiProgress,
    batch_header: ProgressBar,
    bottom_sentinel: ProgressBar,
    active_item_bars: Mutex<HashMap<String, ItemBars>>,
    started_at: Instant,
    items_total: AtomicUsize,
    items_done: AtomicUsize,
    items_failed: AtomicUsize,
    /// Items with no failed file whose other files a 429 stopped the run
    /// before they finished (see `DownloadOpts::stop`): neither done nor
    /// failed.
    items_stopped: AtomicUsize,
    bytes_downloaded: AtomicU64,
    /// (identifier, reason) pairs for the end-of-run Errors block.
    /// Populated on per-item failures; surfaced by `finish()`.
    errors: Mutex<Vec<(String, String)>>,
    /// Optional joblog path shown in the summary as the pointer to the
    /// durable per-item record.
    joblog_path: Mutex<Option<PathBuf>>,
}

struct ItemBars {
    header: ProgressBar,
    bar: ProgressBar,
    per_file_bytes: HashMap<String, u64>,
    files_processed: usize,
    files_total: usize,
    errors: Vec<String>,
}

impl BatchDisplay {
    /// Print `line` on stderr above the bars, which are redrawn after it.
    /// Unlike `MultiProgress::println`, it prints when the bars are hidden
    /// too.
    pub fn print_line(&self, line: &str) {
        self.multi.suspend(|| eprintln!("{line}"));
    }

    pub fn new(items_total: usize) -> Self {
        let multi = MultiProgress::new();

        // Spinner + message; steady_tick makes the spinner visibly animate
        // even when no item is completing, so users see the process is alive
        // during long mid-item downloads.
        let batch_header = multi.add(ProgressBar::new_spinner());
        batch_header.set_style(
            ProgressStyle::with_template("{spinner:.cyan} {msg}")
                .unwrap()
                .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏", " "]),
        );
        batch_header.enable_steady_tick(Duration::from_millis(100));

        // Bottom sentinel — new item bars are inserted before this
        let bottom_sentinel = multi.add(ProgressBar::new_spinner());
        bottom_sentinel.set_style(ProgressStyle::with_template("{msg}").unwrap());
        bottom_sentinel.set_message("");
        bottom_sentinel.finish();

        let display = Self {
            multi,
            batch_header,
            bottom_sentinel,
            active_item_bars: Mutex::new(HashMap::new()),
            started_at: Instant::now(),
            items_total: AtomicUsize::new(items_total),
            items_done: AtomicUsize::new(0),
            items_failed: AtomicUsize::new(0),
            items_stopped: AtomicUsize::new(0),
            bytes_downloaded: AtomicU64::new(0),
            errors: Mutex::new(Vec::new()),
            joblog_path: Mutex::new(None),
        };
        display.refresh_header();
        display
    }

    /// Record the joblog path so the end-of-run summary can point
    /// users to it for the full per-item record.
    pub fn set_joblog_path(&self, path: Option<PathBuf>) {
        if let Ok(mut slot) = self.joblog_path.lock() {
            *slot = path;
        }
    }

    /// Record a per-item error for the end-of-run summary.
    fn add_error(&self, identifier: &str, reason: &str) {
        if let Ok(mut list) = self.errors.lock() {
            list.push((identifier.to_string(), reason.to_string()));
        }
    }

    /// Update the single top status line from the live counters. Called
    /// on item start/complete/error. The spinner keeps animating via
    /// `enable_steady_tick` even between these calls, so the line
    /// always looks alive.
    ///
    /// Example:
    ///
    /// ```text
    /// ⠼ Downloaded 1,247 of 125,061 · 3.4 GiB · 14.0 MiB/s · 4m12s · 3 errors
    /// ```
    fn refresh_header(&self) {
        let done = self.items_done.load(Ordering::Relaxed);
        let failed = self.items_failed.load(Ordering::Relaxed);
        let total = self.items_total.load(Ordering::Relaxed);
        let bytes = self.bytes_downloaded.load(Ordering::Relaxed);
        let elapsed = self.started_at.elapsed().as_secs_f64();

        let count_segment = if total > 0 {
            format!(
                "Downloaded {} of {}",
                format_count(done),
                format_count(total)
            )
        } else {
            format!("Downloaded {} items", format_count(done))
        };

        let rate_segment = if elapsed > 0.0 {
            format!(" · {}/s", format_bytes((bytes as f64 / elapsed) as u64))
        } else {
            String::new()
        };

        let errors_segment = if failed > 0 {
            format!(
                " · {}",
                style(format!(
                    "{} error{}",
                    failed,
                    if failed == 1 { "" } else { "s" }
                ))
                .red()
            )
        } else {
            String::new()
        };

        self.batch_header.set_message(format!(
            "{} · {}{} · {}{}",
            count_segment,
            format_bytes(bytes),
            rate_segment,
            format_elapsed(elapsed as u64),
            errors_segment,
        ));
    }

    pub fn on_item_start(&self, identifier: &str, _current: usize, _total: usize) {
        // Insert bare bars first, configure after — configuring before
        // insertion corrupts MultiProgress cursor tracking (indicatif #677).
        let item_header = self
            .multi
            .insert_before(&self.bottom_sentinel, ProgressBar::new_spinner());
        item_header.set_style(ProgressStyle::with_template("{msg}").unwrap());
        item_header.set_message(format!(
            "{} {}",
            style(ICON_HEADER).cyan(),
            style(identifier).bold(),
        ));

        let bar = self
            .multi
            .insert_before(&self.bottom_sentinel, ProgressBar::new(0));
        bar.set_style(item_bar_style());
        bar.set_message("starting...");

        if let Ok(mut items) = self.active_item_bars.lock() {
            items.insert(
                identifier.to_string(),
                ItemBars {
                    header: item_header,
                    bar,
                    per_file_bytes: HashMap::new(),
                    files_processed: 0,
                    files_total: 0,
                    errors: Vec::new(),
                },
            );
        }
        self.refresh_header();
    }

    pub fn on_progress(&self, progress: DownloadProgress) {
        let identifier = &progress.identifier;
        let Ok(mut items) = self.active_item_bars.lock() else {
            return;
        };
        let Some(item) = items.get_mut(identifier) else {
            return;
        };

        match &progress.status {
            DownloadStatus::Resolving => {
                item.bar.set_message("resolving\u{2026}".to_string());
            }
            DownloadStatus::Enumerated {
                files_count,
                bytes_total,
            } => {
                item.bar.set_length(*bytes_total);
                item.files_total = *files_count;
                item.bar.set_message(format!("0/{files_count} files"));
            }
            DownloadStatus::Starting | DownloadStatus::Downloading => {
                item.per_file_bytes
                    .insert(progress.file_name.clone(), progress.bytes_downloaded);
                let total: u64 = item.per_file_bytes.values().sum();
                item.bar.set_position(total);
            }
            DownloadStatus::Complete => {
                if let Some(size) = progress.total_bytes {
                    item.per_file_bytes.insert(progress.file_name.clone(), size);
                    let total: u64 = item.per_file_bytes.values().sum();
                    item.bar.set_position(total);
                }
                item.files_processed += 1;
                item.bar.set_message(format!(
                    "{}/{} files",
                    item.files_processed, item.files_total
                ));
            }
            DownloadStatus::Skipped(_) => {
                item.files_processed += 1;
                item.bar.set_message(format!(
                    "{}/{} files",
                    item.files_processed, item.files_total
                ));
            }
            DownloadStatus::Failed(err) => {
                item.errors.push(format!(
                    "  {} {} {}",
                    style(ICON_ERROR).red(),
                    style(&progress.file_name).dim(),
                    style(format!("— {err}")).red(),
                ));
                item.files_processed += 1;
                item.bar.set_message(format!(
                    "{}/{} files",
                    item.files_processed, item.files_total
                ));
            }
            DownloadStatus::Verifying => {
                item.bar
                    .set_message(format!("verifying {}\u{2026}", progress.file_name));
            }
        }
    }

    pub fn on_item_complete(&self, result: &ia_core::download::ItemDownloadResult) {
        let identifier = &result.identifier;
        let Ok(mut items) = self.active_item_bars.lock() else {
            return;
        };

        // Harvest per-file error strings before we drop the row. They are
        // recorded in the end-of-run summary (not printed mid-flight, so
        // scrollback stays clean per the uv-style design).
        let per_file_errors: Vec<String> = items
            .get(identifier)
            .map(|item| item.errors.clone())
            .unwrap_or_default();

        if let Some(item) = items.remove(identifier) {
            item.bar.finish_and_clear();
            item.header.finish_and_clear();
        }
        drop(items); // release lock before we re-acquire in refresh_header

        // Record errors from per-file failures (full item errors go through
        // on_item_error).
        if result.files_failed > 0 {
            self.items_failed.fetch_add(1, Ordering::Relaxed);
            let reason = if per_file_errors.is_empty() {
                format!("{} file errors", result.files_failed)
            } else {
                // strip ANSI styling and leading whitespace that the
                // mid-flight formatter adds — we want a plain reason
                // for the summary block.
                console::strip_ansi_codes(&per_file_errors[0])
                    .trim()
                    .to_string()
            };
            self.add_error(identifier, &reason);
        } else if result.files_stopped > 0 {
            self.items_stopped.fetch_add(1, Ordering::Relaxed);
        } else {
            self.items_done.fetch_add(1, Ordering::Relaxed);
        }

        self.bytes_downloaded
            .fetch_add(result.bytes_total, Ordering::Relaxed);
        self.refresh_header();
    }

    /// An item that was started and then not reported because a 429
    /// stopped the run (see `DownloadOpts::stop`): its rows are cleared
    /// and it is counted nowhere, as an item never started is not. A no-op
    /// for an item with no rows.
    pub fn on_item_stopped(&self, identifier: &str) {
        let Ok(mut items) = self.active_item_bars.lock() else {
            return;
        };
        if let Some(item) = items.remove(identifier) {
            item.bar.finish_and_clear();
            item.header.finish_and_clear();
        }
        drop(items);
        self.refresh_header();
    }

    /// Handle an item-level failure (404, disk full, etc.) by updating the
    /// display with an error icon and cleaning up any active progress bars.
    pub fn on_item_error(&self, identifier: &str, error: &str) {
        let Ok(mut items) = self.active_item_bars.lock() else {
            return;
        };
        if let Some(item) = items.remove(identifier) {
            item.bar.finish_and_clear();
            item.header.finish_and_clear();
        }
        drop(items);
        self.items_failed.fetch_add(1, Ordering::Relaxed);
        self.add_error(identifier, error);
        self.refresh_header();
    }

    pub fn finish(
        &self,
        _result: &ia_core::download::BatchDownloadResult,
        disk_statuses: Option<&[ia_core::disk_pool::DiskStatus]>,
    ) {
        self.print_summary(None, disk_statuses);
    }

    /// Ctrl-C / SIGINT path. Same layout as `finish` but prefixed with
    /// "Interrupted." so the user knows the summary is partial.
    pub fn finish_cancelled(&self, disk_statuses: Option<&[ia_core::disk_pool::DiskStatus]>) {
        self.print_summary(Some("Interrupted."), disk_statuses);
    }

    /// Render the end-of-run summary from the live counters so it works
    /// on both clean completion and SIGINT cancellation.
    fn print_summary(
        &self,
        prefix: Option<&str>,
        disk_statuses: Option<&[ia_core::disk_pool::DiskStatus]>,
    ) {
        self.batch_header.finish_and_clear();
        self.bottom_sentinel.finish_and_clear();

        let done = self.items_done.load(Ordering::Relaxed);
        let failed = self.items_failed.load(Ordering::Relaxed);
        let stopped = self.items_stopped.load(Ordering::Relaxed);
        let total = self.items_total.load(Ordering::Relaxed);
        let bytes = self.bytes_downloaded.load(Ordering::Relaxed);
        let elapsed = self.started_at.elapsed().as_secs_f64();

        if let Some(p) = prefix {
            eprintln!("{}", style(p).bold().yellow());
        }

        eprintln!(
            "{}",
            style("────────────────────────────────────────────────────").dim()
        );

        let total_str = if total > 0 {
            format!("/{}", format_count(total))
        } else {
            String::new()
        };
        let errors_segment = if failed > 0 {
            format!(
                " · {}",
                style(format!(
                    "{} error{}",
                    failed,
                    if failed == 1 { "" } else { "s" }
                ))
                .red()
            )
        } else {
            String::new()
        };
        let stopped_segment = if stopped > 0 {
            format!(
                " · {}",
                style(format!("{} not finished (stopped)", format_count(stopped))).yellow()
            )
        } else {
            String::new()
        };
        eprintln!(
            "{}{} items ({} done){}{}",
            format_count(done + failed + stopped),
            total_str,
            style(format_count(done)).green(),
            stopped_segment,
            errors_segment,
        );

        let rate = if elapsed > 0.0 {
            format!(" · {}/s", format_bytes((bytes as f64 / elapsed) as u64))
        } else {
            String::new()
        };
        eprintln!(
            "{} downloaded{} · {}",
            format_bytes(bytes),
            style(&rate).dim(),
            format_elapsed(elapsed as u64),
        );

        if let Some(statuses) = disk_statuses {
            let disk_line: Vec<String> = statuses
                .iter()
                .map(|ds| {
                    format!(
                        "{}: {} free",
                        style(ds.path.display()).dim(),
                        format_bytes(ds.free_bytes)
                    )
                })
                .collect();
            eprintln!("{}", disk_line.join(" │ "));
        }

        if let Ok(errs) = self.errors.lock() {
            if !errs.is_empty() {
                eprintln!();
                eprintln!("{}", style("Errors:").bold().red());
                let show = errs.len().min(10);
                for (id, reason) in errs.iter().take(show) {
                    eprintln!(
                        "  {} {} {} {}",
                        style(ICON_ERROR).red(),
                        style(id).bold(),
                        style("—").dim(),
                        reason.trim(),
                    );
                }
                if errs.len() > show {
                    let remaining = errs.len() - show;
                    let joblog = self.joblog_path.lock().ok().and_then(|g| g.clone());
                    let tail = match joblog {
                        Some(p) => format!(
                            "  {} {} more (see {})",
                            style("…").dim(),
                            remaining,
                            style(p.display()).dim(),
                        ),
                        None => format!(
                            "  {} {} more (run with --joblog to capture all)",
                            style("…").dim(),
                            remaining,
                        ),
                    };
                    eprintln!("{tail}");
                }
            }
        }
    }
}

// ─── SpeedtestDisplay ───────────────────────────────────────────────────────

/// The style of a speed test bar: the direction, then the shared bar, then
/// the message (bytes, rate and time).
fn speedtest_bar_style() -> ProgressStyle {
    // Fixed and tested to parse (`speedtest_bar_template_parses`); the
    // default style is a fallback only.
    ProgressStyle::with_template(&speedtest_bar_template())
        .unwrap_or_else(|_| ProgressStyle::default_bar())
        .progress_chars(PROGRESS_CHARS)
}

fn speedtest_bar_template() -> String {
    format!("{{prefix:.bold}} {{bar:{BAR_WIDTH}.cyan/dim}} {{msg}}")
}

/// The rate shown is that of the bytes moved over this much recent time.
const SPEEDTEST_RATE_WINDOW: Duration = Duration::from_secs(2);

/// `ia-cli speedtest` progress: one bar per direction.
///
/// The bar fills with the time the direction has run against the time it
/// is sized to fill ([`ia_core::speedtest::TARGET`]), so it only moves
/// forward. Beside it: the bytes moved in the direction, the recent rate,
/// and the time, in the decimal units of the result lines. When the next
/// direction starts, the finished bar stays above the new one; `finish`
/// clears both before the result is printed.
pub struct SpeedtestDisplay {
    multi: MultiProgress,
    bars: Mutex<Vec<ProgressBar>>,
    current: Mutex<Option<SpeedtestDirectionBar>>,
}

struct SpeedtestDirectionBar {
    direction: ia_core::speedtest::Direction,
    bar: ProgressBar,
    started: Instant,
    /// (when, bytes moved) over the last [`SPEEDTEST_RATE_WINDOW`].
    samples: std::collections::VecDeque<(Instant, u64)>,
}

impl Default for SpeedtestDisplay {
    fn default() -> Self {
        Self::new()
    }
}

impl SpeedtestDisplay {
    pub fn new() -> Self {
        Self::with_multi(MultiProgress::new())
    }

    fn with_multi(multi: MultiProgress) -> Self {
        Self {
            multi,
            bars: Mutex::new(Vec::new()),
            current: Mutex::new(None),
        }
    }

    /// `bytes` moved so far in `direction`.
    pub fn update(&self, direction: ia_core::speedtest::Direction, bytes: u64) {
        self.update_at(direction, bytes, Instant::now());
    }

    fn update_at(&self, direction: ia_core::speedtest::Direction, bytes: u64, now: Instant) {
        let Ok(mut current) = self.current.lock() else {
            return;
        };
        if current.as_ref().is_none_or(|c| c.direction != direction) {
            if let Some(done) = current.take() {
                done.bar.set_position(done.bar.length().unwrap_or(0));
                done.bar.finish();
            }
            let target = ia_core::speedtest::TARGET.as_millis() as u64;
            let bar = self.multi.add(ProgressBar::new(target));
            bar.set_style(speedtest_bar_style());
            // Padded to one width so the bars line up.
            bar.set_prefix(match direction {
                ia_core::speedtest::Direction::Download => "Download".to_string(),
                ia_core::speedtest::Direction::Upload => "Upload  ".to_string(),
                other => format!("{:<8}", other.as_str()),
            });
            if let Ok(mut bars) = self.bars.lock() {
                bars.push(bar.clone());
            }
            *current = Some(SpeedtestDirectionBar {
                direction,
                bar,
                started: now,
                samples: std::collections::VecDeque::new(),
            });
        }
        let Some(c) = current.as_mut() else { return };
        let elapsed = now.saturating_duration_since(c.started);
        // Past the target the bar stays full while the last request ends.
        c.bar
            .set_position((elapsed.as_millis() as u64).min(c.bar.length().unwrap_or(0)));
        c.samples.push_back((now, bytes));
        while c.samples.len() > 2
            && c.samples
                .get(1)
                .is_some_and(|(t, _)| now.saturating_duration_since(*t) >= SPEEDTEST_RATE_WINDOW)
        {
            c.samples.pop_front();
        }
        let rate = c.samples.front().and_then(|(t, b)| {
            let secs = now.saturating_duration_since(*t).as_secs_f64();
            (secs > 0.0).then(|| bytes.saturating_sub(*b) as f64 / secs)
        });
        c.bar.set_message(speedtest_message(bytes, rate, elapsed));
    }

    /// Clear the bars, before the result is printed.
    pub fn finish(&self) {
        if let Ok(bars) = self.bars.lock() {
            for bar in bars.iter() {
                bar.finish_and_clear();
            }
        }
        let _ = self.multi.clear();
    }
}

/// `47.45 MB  4.56 MB/s  (11s)`: decimal units, as in the result lines.
fn speedtest_message(bytes: u64, rate: Option<f64>, elapsed: Duration) -> String {
    let rate = rate.map_or_else(String::new, |r| format!("{:.2} MB/s", r / 1e6));
    format!(
        "{:.2} MB  {}  ({})",
        bytes as f64 / 1e6,
        style(rate).dim(),
        format_elapsed(elapsed.as_secs())
    )
}

// ─── UploadDisplay ──────────────────────────────────────────────────────────

/// Single-item upload progress: one aggregate bar, no per-file bars.
///
/// Matches `DownloadDisplay` pattern: header on creation, aggregate byte
/// bar during transfer, summary block on finish.
pub struct UploadDisplay {
    identifier: String,
    bar: ProgressBar,
    per_file_bytes: Mutex<HashMap<String, u64>>,
    files_processed: Mutex<usize>,
    files_skipped: Mutex<usize>,
    files_total: Mutex<usize>,
    bytes_total: Mutex<u64>,
    errors: Mutex<Vec<String>>,
    dry_run: Mutex<bool>,
    started_at: Instant,
}

impl UploadDisplay {
    pub fn new(identifier: &str, dry_run: bool) -> Self {
        print_item_header(identifier);
        let bar = make_progress_bar(0);

        Self {
            identifier: identifier.to_string(),
            bar,
            per_file_bytes: Mutex::new(HashMap::new()),
            files_processed: Mutex::new(0),
            files_skipped: Mutex::new(0),
            files_total: Mutex::new(0),
            bytes_total: Mutex::new(0),
            errors: Mutex::new(Vec::new()),
            dry_run: Mutex::new(dry_run),
            started_at: Instant::now(),
        }
    }

    /// Handle an upload progress event.
    pub fn update(&self, p: UploadProgress) {
        match p.status {
            UploadProgressStatus::Enumerated {
                files_count,
                bytes_total,
            } => {
                self.bar.set_length(bytes_total);
                if let Ok(mut ft) = self.files_total.lock() {
                    *ft = files_count;
                }
                if let Ok(mut bt) = self.bytes_total.lock() {
                    *bt = bytes_total;
                }
                self.bar.set_message(format!("0/{files_count} files"));
            }
            UploadProgressStatus::Uploading => {
                if let Ok(mut map) = self.per_file_bytes.lock() {
                    map.insert(p.key.clone(), p.bytes_sent);
                    let total: u64 = map.values().sum();
                    self.bar.set_position(total);
                }
            }
            UploadProgressStatus::Verifying => {
                // Verifying doesn't change byte count
            }
            UploadProgressStatus::Complete => {
                if let Ok(mut map) = self.per_file_bytes.lock() {
                    map.insert(p.key.clone(), p.total_bytes);
                    let total: u64 = map.values().sum();
                    self.bar.set_position(total);
                }
                if let (Ok(mut processed), Ok(files_total)) =
                    (self.files_processed.lock(), self.files_total.lock())
                {
                    *processed += 1;
                    self.bar
                        .set_message(format!("{processed}/{files_total} files"));
                }
            }
            UploadProgressStatus::Skipped | UploadProgressStatus::Resumed => {
                if let Ok(mut sk) = self.files_skipped.lock() {
                    *sk += 1;
                }
                if let (Ok(mut processed), Ok(files_total)) =
                    (self.files_processed.lock(), self.files_total.lock())
                {
                    *processed += 1;
                    self.bar
                        .set_message(format!("{processed}/{files_total} files"));
                }
            }
            UploadProgressStatus::Failed(ref msg) => {
                if let Ok(mut errors) = self.errors.lock() {
                    errors.push(format!(
                        "  {} {} {}",
                        style(ICON_ERROR).red(),
                        style(&p.key).dim(),
                        style(format!("— {msg}")).red(),
                    ));
                }
                if let (Ok(mut processed), Ok(files_total)) =
                    (self.files_processed.lock(), self.files_total.lock())
                {
                    *processed += 1;
                    self.bar
                        .set_message(format!("{processed}/{files_total} files"));
                }
            }
            UploadProgressStatus::WaitingRateLimit => {
                self.bar.set_message("rate limited, waiting...");
            }
            UploadProgressStatus::Retrying => {
                self.bar.set_message("retrying...");
            }
        }
    }

    /// Finish the display: clear the bar and print summary.
    pub fn finish(&self) {
        self.bar.finish_and_clear();

        let files_failed = if let Ok(errors) = self.errors.lock() {
            for err in errors.iter() {
                eprintln!("{err}");
            }
            errors.len()
        } else {
            0
        };

        let elapsed = self.started_at.elapsed().as_secs_f64();
        let files_processed = self.files_processed.lock().map_or(0, |v| *v);
        let files_skipped = self.files_skipped.lock().map_or(0, |v| *v);
        let files_uploaded = files_processed
            .saturating_sub(files_failed)
            .saturating_sub(files_skipped);
        let bytes_total = self.bytes_total.lock().map_or(0, |v| *v);
        let dry_run = self.dry_run.lock().is_ok_and(|v| *v);

        print_item_finish(&ItemFinish {
            identifier: &self.identifier,
            verb: "uploaded",
            files_done: files_uploaded,
            files_skipped,
            files_failed,
            bytes_total,
            elapsed_secs: elapsed,
            dry_run,
        });
    }
}

// ─── UploadBatchDisplay ─────────────────────────────────────────────────────

/// Multi-item upload progress display.
///
/// Driven entirely by `UploadProgress` events: creates aggregate bars on
/// `Enumerated`, tracks bytes on `Uploading`, auto-detects item completion
/// when the file counter reaches the expected count.
pub struct UploadBatchDisplay {
    multi: MultiProgress,
    batch_header: ProgressBar,
    bottom_sentinel: ProgressBar,
    active_items: Mutex<HashMap<String, UploadItemBars>>,
    items_total: usize,
    items_completed: AtomicUsize,
    bytes_uploaded: AtomicU64,
    started_at: Instant,
    last_header_refresh: Mutex<Instant>,
}

struct UploadItemBars {
    header: ProgressBar,
    bar: ProgressBar,
    per_file_bytes: HashMap<String, u64>,
    files_processed: usize,
    files_skipped: usize,
    files_total: usize,
    bytes_total: u64,
    errors: Vec<String>,
    started_at: Instant,
}

impl UploadBatchDisplay {
    pub fn new(items_total: usize, _jobs: usize) -> Self {
        let multi = MultiProgress::new();

        // Primary status line — bright, the thing your eye should land on
        let batch_header = multi.add(ProgressBar::new_spinner());
        batch_header.set_style(ProgressStyle::with_template("{spinner:.cyan} {msg}").unwrap());
        batch_header.set_message(format!(
            "Uploading  0/{} items  0 B uploaded",
            style(items_total).bold(),
        ));
        batch_header.enable_steady_tick(Duration::from_millis(80));

        // Blank line separating summary from per-item detail
        let spacer = multi.add(ProgressBar::new_spinner());
        spacer.set_style(ProgressStyle::with_template(" ").unwrap());
        spacer.finish();

        let bottom_sentinel = multi.add(ProgressBar::new_spinner());
        bottom_sentinel.set_style(ProgressStyle::with_template("{msg}").unwrap());
        bottom_sentinel.set_message("");
        bottom_sentinel.finish();

        Self {
            multi,
            batch_header,
            bottom_sentinel,
            active_items: Mutex::new(HashMap::new()),
            items_total,
            items_completed: AtomicUsize::new(0),
            bytes_uploaded: AtomicU64::new(0),
            started_at: Instant::now(),
            last_header_refresh: Mutex::new(Instant::now()),
        }
    }

    /// Handle an upload progress event.
    pub fn update(&self, p: UploadProgress) {
        let identifier = &p.identifier;

        match p.status {
            UploadProgressStatus::Enumerated {
                files_count,
                bytes_total,
            } => {
                // Guard: only create bars once per item (ignore duplicate Enumerated events)
                let Ok(mut items) = self.active_items.lock() else {
                    return;
                };
                if items.contains_key(identifier) {
                    return;
                }

                // Insert bare bars into MultiProgress THEN configure — configuring
                // before insertion corrupts cursor tracking (indicatif #677).
                let header = self
                    .multi
                    .insert_before(&self.bottom_sentinel, ProgressBar::new_spinner());
                header.set_style(ProgressStyle::with_template("{msg}").unwrap());
                header.set_message(format!(
                    "{} {}",
                    style(ICON_HEADER).dim().cyan(),
                    style(identifier).dim().bold(),
                ));

                let bar = self
                    .multi
                    .insert_before(&self.bottom_sentinel, ProgressBar::new(bytes_total));
                bar.set_style(
                    ProgressStyle::with_template(&format!(
                        "  {{bar:{BAR_WIDTH}.cyan/dim}} {{bytes:.dim}}/{{total_bytes:.dim}} {{bytes_per_sec:.dim}}  ({{msg:.dim}})"
                    ))
                    .unwrap()
                    .progress_chars(PROGRESS_CHARS),
                );
                bar.set_message(format!("0/{files_count} files"));

                items.insert(
                    identifier.to_string(),
                    UploadItemBars {
                        header,
                        bar,
                        per_file_bytes: HashMap::new(),
                        files_processed: 0,
                        files_skipped: 0,
                        files_total: files_count,
                        bytes_total,
                        errors: Vec::new(),
                        started_at: Instant::now(),
                    },
                );
            }
            UploadProgressStatus::Uploading => {
                let delta = {
                    let Ok(mut items) = self.active_items.lock() else {
                        return;
                    };
                    if let Some(item) = items.get_mut(identifier) {
                        let prev: u64 = item.per_file_bytes.values().sum();
                        item.per_file_bytes.insert(p.key.clone(), p.bytes_sent);
                        let now: u64 = item.per_file_bytes.values().sum();
                        item.bar.set_position(now);
                        now.saturating_sub(prev)
                    } else {
                        0
                    }
                };
                if delta > 0 {
                    self.bytes_uploaded.fetch_add(delta, Ordering::Relaxed);
                    self.refresh_header();
                }
            }
            UploadProgressStatus::Complete => {
                let (should_finish, byte_delta) = {
                    let Ok(mut items) = self.active_items.lock() else {
                        return;
                    };
                    if let Some(item) = items.get_mut(identifier) {
                        let prev: u64 = item.per_file_bytes.values().sum();
                        item.per_file_bytes.insert(p.key.clone(), p.total_bytes);
                        let now: u64 = item.per_file_bytes.values().sum();
                        item.bar.set_position(now);
                        item.files_processed += 1;
                        item.bar.set_message(format!(
                            "{}/{} files",
                            item.files_processed, item.files_total
                        ));
                        (
                            item.files_processed >= item.files_total,
                            now.saturating_sub(prev),
                        )
                    } else {
                        (false, 0)
                    }
                };
                if byte_delta > 0 {
                    self.bytes_uploaded.fetch_add(byte_delta, Ordering::Relaxed);
                    self.refresh_header();
                }
                if should_finish {
                    self.maybe_finish_item(identifier);
                }
            }
            UploadProgressStatus::Skipped | UploadProgressStatus::Resumed => {
                let should_finish = {
                    let Ok(mut items) = self.active_items.lock() else {
                        return;
                    };
                    if let Some(item) = items.get_mut(identifier) {
                        item.files_skipped += 1;
                        item.files_processed += 1;
                        item.bar.set_message(format!(
                            "{}/{} files",
                            item.files_processed, item.files_total
                        ));
                        item.files_processed >= item.files_total
                    } else {
                        false
                    }
                };
                if should_finish {
                    self.maybe_finish_item(identifier);
                }
            }
            UploadProgressStatus::Failed(ref msg) => {
                let should_finish = {
                    let Ok(mut items) = self.active_items.lock() else {
                        return;
                    };
                    if let Some(item) = items.get_mut(identifier) {
                        item.errors.push(format!(
                            "  {} {} {}",
                            style(ICON_ERROR).red(),
                            style(&p.key).dim(),
                            style(format!("— {msg}")).red(),
                        ));
                        item.files_processed += 1;
                        item.bar.set_message(format!(
                            "{}/{} files",
                            item.files_processed, item.files_total
                        ));
                        item.files_processed >= item.files_total
                    } else {
                        false
                    }
                };
                if should_finish {
                    self.maybe_finish_item(identifier);
                }
            }
            UploadProgressStatus::WaitingRateLimit => {
                if let Ok(mut items) = self.active_items.lock() {
                    if let Some(item) = items.get_mut(identifier) {
                        item.bar.set_message("rate limited, waiting...");
                    }
                }
            }
            UploadProgressStatus::Retrying => {
                if let Ok(mut items) = self.active_items.lock() {
                    if let Some(item) = items.get_mut(identifier) {
                        item.bar.set_message("retrying...");
                    }
                }
            }
            UploadProgressStatus::Verifying => {
                // No visual update needed
            }
        }
    }

    /// Update the batch header spinner with current item/byte counters.
    fn refresh_header(&self) {
        // Throttle: skip if <80ms since last refresh (matches spinner tick rate).
        let now = Instant::now();
        {
            let Ok(mut last) = self.last_header_refresh.lock() else {
                return;
            };
            if now.duration_since(*last) < Duration::from_millis(80) {
                return;
            }
            *last = now;
        }

        let completed = self.items_completed.load(Ordering::Relaxed);
        let bytes = self.bytes_uploaded.load(Ordering::Relaxed);
        let elapsed = self.started_at.elapsed().as_secs_f64();
        let speed = if elapsed > 0.0 {
            format!("  {}/s", format_bytes((bytes as f64 / elapsed) as u64))
        } else {
            String::new()
        };
        self.batch_header.set_message(format!(
            "Uploading  {}/{} items  {} uploaded{}",
            completed,
            style(self.items_total).bold(),
            format_bytes(bytes),
            style(&speed).dim(),
        ));
    }

    /// Finalize an item when all its files are done.
    fn maybe_finish_item(&self, identifier: &str) {
        // Extract the item from the lock, then release the lock before
        // calling multi.println() (which must not be called while holding
        // the items mutex).
        let item = {
            let Ok(mut items) = self.active_items.lock() else {
                return;
            };
            items.remove(identifier)
        };

        let Some(item) = item else { return };

        self.items_completed.fetch_add(1, Ordering::Relaxed);
        self.refresh_header();

        item.bar.finish_and_clear();

        for err in &item.errors {
            let _ = self.multi.println(err);
        }

        let has_errors = !item.errors.is_empty();
        let elapsed = item.started_at.elapsed().as_secs_f64();
        let speed = format_speed(item.bytes_total, elapsed);
        let files_uploaded = item
            .files_processed
            .saturating_sub(item.errors.len())
            .saturating_sub(item.files_skipped);
        let error_info = if has_errors {
            format!(
                "  {} {} errors",
                style(ICON_ERROR).red(),
                style(item.errors.len()).red()
            )
        } else {
            String::new()
        };
        let skipped_info = if item.files_skipped > 0 {
            format!(
                "  {} {} skipped",
                style(ICON_SKIPPED).dim(),
                style(item.files_skipped).yellow()
            )
        } else {
            String::new()
        };

        let icon = if has_errors {
            style(ICON_ERROR).red()
        } else if files_uploaded == 0 && item.files_skipped > 0 {
            style(ICON_SKIPPED).dim()
        } else {
            style(ICON_SUCCESS).green()
        };

        item.header.set_message(format!(
            "{} {}  {} files ({}) {:.0}s{}{}{}",
            icon,
            style(identifier).bold(),
            files_uploaded,
            format_bytes(item.bytes_total),
            elapsed,
            style(&speed).dim(),
            error_info,
            skipped_info,
        ));

        if has_errors {
            item.header.finish();
        } else {
            item.header.finish_and_clear();
        }
    }

    /// Finish the batch display and print a summary.
    pub fn finish(&self, results: &[UploadResult], elapsed: Duration) {
        self.batch_header.finish_and_clear();
        self.bottom_sentinel.finish_and_clear();

        let mut items_succeeded = 0usize;
        let mut items_failed = 0usize;
        let mut files_skipped = 0usize;
        let mut files_failed = 0usize;
        let mut bytes_total = 0u64;

        // Group results by identifier to compute per-item stats
        let mut item_had_failure: HashMap<String, bool> = HashMap::new();
        for r in results {
            match &r.status {
                UploadStatus::Uploaded => {
                    bytes_total += r.bytes;
                }
                UploadStatus::Skipped | UploadStatus::Resumed => {
                    files_skipped += 1;
                }
                UploadStatus::Failed(_) => {
                    files_failed += 1;
                    item_had_failure.insert(r.identifier.clone(), true);
                }
                UploadStatus::DryRun => {
                    bytes_total += r.bytes;
                }
                // UploadStatus is #[non_exhaustive]; a status this binary
                // does not know is not known to be a success.
                _ => {
                    files_failed += 1;
                    item_had_failure.insert(r.identifier.clone(), true);
                }
            }
        }

        // Count items that succeeded vs failed
        let mut seen_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for r in results {
            seen_ids.insert(&r.identifier);
        }

        for id in &seen_ids {
            if item_had_failure.contains_key(*id) {
                items_failed += 1;
            } else {
                items_succeeded += 1;
            }
        }

        let summary = BatchSummary {
            items_total: self.items_total,
            items_succeeded,
            items_failed,
            files_skipped,
            files_failed,
            bytes_total,
            elapsed_secs: elapsed.as_secs_f64(),
        };
        print_batch_summary(&summary, "uploaded", None);
    }
}

// ─── Utilities ──────────────────────────────────────────────────────────────

/// Get free disk space for a path (bytes).
pub fn disk_space_free(path: &std::path::Path) -> Option<u64> {
    #[cfg(unix)]
    {
        let c_path = std::ffi::CString::new(path.to_str()?).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let ret = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if ret == 0 {
            #[allow(clippy::unnecessary_cast)]
            Some(stat.f_bavail as u64 * stat.f_frsize as u64)
        } else {
            None
        }
    }
    #[cfg(not(unix))]
    {
        None
    }
}

// ─── Retry summary ─────────────────────────────────────────────────────────

/// Print HTTP retry summary to stderr if any retry, 429 or 5xx occurred.
///
/// Shows retry count, 429/5xx breakdown, total server-requested wait time,
/// and latency percentiles. Called at end of batch operations.
pub fn print_retry_summary(stats: &ia_core::RetryStats) {
    if !stats.had_retries() {
        return;
    }
    let s = stats.summary();
    eprintln!(
        "  {} {} retries ({} rate-limited, {} server errors), {:.0}s total wait",
        style("⚠").yellow(),
        s.retries_total,
        s.status_429_count,
        s.status_5xx_count,
        s.total_retry_wait.as_secs_f64(),
    );
    if let Some(p) = stats.percentiles() {
        eprintln!(
            "  {} p50={}ms p95={}ms p99={}ms",
            style("latency:").dim(),
            p.p50_ms,
            p.p95_ms,
            p.p99_ms,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ia_core::speedtest::Direction;
    use indicatif::ProgressDrawTarget;

    #[test]
    fn item_bar_template_parses() {
        assert!(ProgressStyle::with_template(&item_bar_template()).is_ok());
    }

    #[test]
    fn speedtest_bar_template_parses() {
        assert!(ProgressStyle::with_template(&speedtest_bar_template()).is_ok());
    }

    #[test]
    fn speedtest_message_uses_decimal_units() {
        let plain = |s: String| console::strip_ansi_codes(&s).to_string();
        assert_eq!(
            plain(speedtest_message(
                47_449_853,
                Some(4_560_000.0),
                Duration::from_secs(11)
            )),
            "47.45 MB  4.56 MB/s  (11s)"
        );
        assert_eq!(
            plain(speedtest_message(0, None, Duration::ZERO)),
            "0.00 MB    (0s)"
        );
    }

    #[test]
    fn speedtest_bar_moves_forward_with_time_one_bar_per_direction() {
        let display = SpeedtestDisplay::with_multi(MultiProgress::with_draw_target(
            ProgressDrawTarget::hidden(),
        ));
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);

        display.update_at(Direction::Download, 0, at(0));
        display.update_at(Direction::Download, 250_000, at(500));
        // A new, larger request starts: the bar does not go back.
        display.update_at(Direction::Download, 2_250_000, at(1_000));
        let down = display.bars.lock().unwrap()[0].clone();
        assert_eq!(down.length(), Some(15_000));
        assert_eq!(down.position(), 1_000);
        assert_eq!(down.prefix(), "Download");
        assert!(
            down.message().starts_with("2.25 MB  "),
            "{}",
            down.message()
        );
        assert!(down.message().contains("2.25 MB/s"), "{}", down.message());

        // Past the target the bar stays full.
        display.update_at(Direction::Download, 9_000_000, at(18_000));
        assert_eq!(down.position(), 15_000);

        // Upload: the download bar is finished and full, a second bar starts.
        display.update_at(Direction::Upload, 0, at(18_100));
        let bars = display.bars.lock().unwrap().clone();
        assert_eq!(bars.len(), 2);
        assert!(bars[0].is_finished());
        assert_eq!(bars[0].position(), 15_000);
        assert_eq!(bars[1].prefix(), "Upload  ");
        assert_eq!(bars[1].position(), 0);

        display.finish();
        assert!(bars.iter().all(|b| b.is_finished()));
    }

    fn item(id: &str, failed: usize, stopped: usize) -> ia_core::download::ItemDownloadResult {
        ia_core::download::ItemDownloadResult {
            identifier: id.to_string(),
            files_total: 3,
            files_downloaded: 3 - failed - stopped,
            files_skipped: 0,
            files_failed: failed,
            files_stopped: stopped,
            bytes_total: 0,
            elapsed: Duration::ZERO,
            results: vec![],
        }
    }

    /// An item the run's stop left unfinished is not counted done; with a
    /// failed file it is failed. An item started and then not reported
    /// has its rows cleared and is counted nowhere.
    #[test]
    fn batch_display_does_not_count_a_stopped_item_done() {
        let bd = BatchDisplay::new(4);
        for id in ["ok", "stopped", "failed", "not-sent"] {
            bd.on_item_start(id, 0, 4);
        }
        bd.on_item_complete(&item("ok", 0, 0));
        bd.on_item_complete(&item("stopped", 0, 2));
        bd.on_item_complete(&item("failed", 1, 1));
        bd.on_item_stopped("not-sent");

        assert_eq!(bd.items_done.load(Ordering::Relaxed), 1);
        assert_eq!(bd.items_stopped.load(Ordering::Relaxed), 1);
        assert_eq!(bd.items_failed.load(Ordering::Relaxed), 1);
        assert!(bd.active_item_bars.lock().unwrap().is_empty());
    }

    #[test]
    fn format_count_basic() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(5), "5");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(12_345), "12,345");
        assert_eq!(format_count(1_234_567), "1,234,567");
        assert_eq!(format_count(125_061), "125,061");
    }

    #[test]
    fn format_elapsed_basic() {
        assert_eq!(format_elapsed(0), "0s");
        assert_eq!(format_elapsed(12), "12s");
        assert_eq!(format_elapsed(60), "1m00s");
        assert_eq!(format_elapsed(252), "4m12s");
        assert_eq!(format_elapsed(3600), "1h00m00s");
        assert_eq!(format_elapsed(5025), "1h23m45s");
    }
}
