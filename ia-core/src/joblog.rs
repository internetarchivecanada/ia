use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::ai::types::{JoblogChange, JoblogTokens};

/// A single joblog entry (one JSON line).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoblogEntry {
    /// ISO 8601 timestamp.
    pub ts: String,
    /// Operation type (e.g. "download", "ai", "ai-undo").
    pub op: String,
    /// Item identifier.
    pub item: String,
    /// File name within the item (empty for AI operations).
    pub file: String,
    /// Status: "ok", "skipped", or "error".
    pub status: String,
    /// Bytes transferred (0 for skipped/error).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// Wall-clock milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// Error message (only for status == "error").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Number of retries attempted (only for errors).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retries: Option<usize>,
    /// Metadata changes (for AI operations).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changes: Option<Vec<JoblogChange>>,
    /// Token usage (for AI operations).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<JoblogTokens>,
    /// The account item name a lock or unlock was sent with (for
    /// `account-lock` and `account-unlock`, when the lookup returned one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub itemname: Option<String>,
    /// The comment a lock or unlock was sent with (for `account-lock` and
    /// `account-unlock`, when one was sent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

/// Thread-safe append-only JSONL writer.
#[derive(Clone)]
pub struct JoblogWriter {
    inner: Arc<Mutex<std::fs::File>>,
    path: PathBuf,
}

impl JoblogWriter {
    /// Open (or create) a joblog file for appending.
    pub fn open(path: &Path) -> crate::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(file)),
            path: path.to_path_buf(),
        })
    }

    /// Write a single entry to the joblog.
    pub fn write(&self, entry: &JoblogEntry) {
        let Ok(mut line) = serde_json::to_string(entry) else {
            warn!("failed to serialize joblog entry");
            return;
        };
        line.push('\n');

        if let Ok(mut f) = self.inner.lock() {
            if let Err(e) = f.write_all(line.as_bytes()) {
                warn!(path = %self.path.display(), error = %e, "failed to write joblog entry");
            }
        }
    }

    /// Path to the joblog file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl JoblogEntry {
    /// Create a new entry with the current timestamp.
    pub fn new(op: &str, item: &str, file: &str) -> Self {
        Self {
            ts: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            op: op.to_string(),
            item: item.to_string(),
            file: file.to_string(),
            status: String::new(),
            bytes: None,
            elapsed_ms: None,
            error: None,
            retries: None,
            changes: None,
            tokens: None,
            itemname: None,
            comment: None,
        }
    }

    pub fn ok(mut self, bytes: u64, elapsed_ms: u64) -> Self {
        self.status = "ok".to_string();
        self.bytes = Some(bytes);
        self.elapsed_ms = Some(elapsed_ms);
        self
    }

    /// Status `skipped`, with nothing else recorded. For a download,
    /// resume does not count such an entry as done; record a file a real run
    /// found on disk with [`JoblogEntry::skipped_on_disk`].
    pub fn skipped(mut self) -> Self {
        self.status = "skipped".to_string();
        self
    }

    /// A download a real run did not need because the file was already on
    /// disk and matched: status `skipped` with `bytes` 0 and the time the
    /// check took. `bytes` is what tells it apart, on resume, from the bare
    /// `skipped` entries that `ia-cli download --dry-run` wrote up to 0.32.0
    /// (see [`items_fully_downloaded`]).
    pub fn skipped_on_disk(mut self, elapsed_ms: u64) -> Self {
        self.status = "skipped".to_string();
        self.bytes = Some(0);
        self.elapsed_ms = Some(elapsed_ms);
        self
    }

    pub fn error(mut self, msg: &str, retries: usize) -> Self {
        self.status = "error".to_string();
        self.error = Some(msg.to_string());
        self.retries = Some(retries);
        self
    }

    /// Set metadata changes (for AI operations).
    pub fn with_changes(mut self, changes: Vec<JoblogChange>) -> Self {
        self.changes = Some(changes);
        self
    }

    /// Set token usage (for AI operations).
    pub fn with_tokens(mut self, tokens: JoblogTokens) -> Self {
        self.tokens = Some(tokens);
        self
    }

    /// Create an AI operation entry with status "ok".
    pub fn ai_ok(
        mut self,
        changes: Vec<JoblogChange>,
        tokens: Option<JoblogTokens>,
        elapsed_ms: u64,
    ) -> Self {
        self.status = "ok".to_string();
        self.changes = Some(changes);
        self.tokens = tokens;
        self.elapsed_ms = Some(elapsed_ms);
        self
    }

    /// Create an AI operation entry with status "error".
    pub fn ai_error(mut self, msg: &str, elapsed_ms: u64) -> Self {
        self.status = "error".to_string();
        self.error = Some(msg.to_string());
        self.changes = Some(vec![]);
        self.elapsed_ms = Some(elapsed_ms);
        self
    }
}

/// Read and parse a joblog file.
pub fn read(path: &Path) -> crate::Result<Vec<JoblogEntry>> {
    let content = std::fs::read_to_string(path)?;
    let mut entries = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<JoblogEntry>(trimmed) {
            Ok(entry) => entries.push(entry),
            Err(e) => {
                warn!(error = %e, "skipping malformed joblog line");
            }
        }
    }
    Ok(entries)
}

/// Get identifiers of files that failed (for --retry-failed).
///
/// Deduplicates by (item, file) latest status. Item-level errors (file == "")
/// are superseded if any later entry for that item succeeds.
pub fn failed_files(entries: &[JoblogEntry]) -> Vec<(String, String)> {
    use std::collections::{HashMap, HashSet};

    // Build a map of (item, file) -> latest status
    let mut latest: HashMap<(String, String), &str> = HashMap::new();
    for entry in entries {
        latest.insert(
            (entry.item.clone(), entry.file.clone()),
            if entry.status == "ok" {
                "ok"
            } else if entry.status == "skipped" {
                "skipped"
            } else {
                "error"
            },
        );
    }

    // Items that have any success — used to supersede item-level errors (file == "")
    let items_with_success: HashSet<&str> = entries
        .iter()
        .filter(|e| e.status == "ok" && !e.file.is_empty())
        .map(|e| e.item.as_str())
        .collect();

    latest
        .into_iter()
        .filter(|((item, file), status)| {
            if *status != "error" {
                return false;
            }
            // Item-level errors (file == "") are superseded by any per-file success
            if file.is_empty() && items_with_success.contains(item.as_str()) {
                return false;
            }
            true
        })
        .map(|((item, file), _)| (item, file))
        .collect()
}

/// Get unique item identifiers that never succeeded.
///
/// An item is "failed" if none of its entries (across all files) have `status == "ok"`.
/// Returns a sorted, deduplicated list of identifiers.
pub fn failed_items(entries: &[JoblogEntry]) -> Vec<String> {
    use std::collections::{BTreeSet, HashSet};

    let succeeded: HashSet<&str> = entries
        .iter()
        .filter(|e| e.status == "ok")
        .map(|e| e.item.as_str())
        .collect();

    let failed: BTreeSet<&str> = entries
        .iter()
        .filter(|e| !succeeded.contains(e.item.as_str()))
        .map(|e| e.item.as_str())
        .collect();

    failed.into_iter().map(String::from).collect()
}

/// Get item identifiers that succeeded, for auto-resume of item-level operations.
///
/// Scans entries filtered by `op`, keeps latest status per item,
/// returns items where latest status is `"ok"`. Used to skip already-processed
/// items when resuming a batch (e.g. QA, AI analysis).
pub fn successful_items(entries: &[JoblogEntry], op: &str) -> std::collections::HashSet<String> {
    use std::collections::HashMap;

    let mut latest: HashMap<String, &str> = HashMap::new();
    for entry in entries.iter().filter(|e| e.op == op) {
        latest.insert(entry.item.clone(), entry.status.as_str());
    }

    latest
        .into_iter()
        .filter(|(_, status)| *status == "ok")
        .map(|(item, _)| item)
        .collect()
}

/// Get items whose every recorded file is done, for auto-resume of batch
/// downloads.
///
/// A file's state is its latest entry in `op` that is `"ok"`, `"error"`, or
/// `"skipped"` with `bytes` recorded (a real run found the file on disk; see
/// [`JoblogEntry::skipped_on_disk`]). Later entries supersede earlier ones —
/// matches `successful_items` semantics, just at file granularity since
/// download entries are per-file. A `"skipped"` entry without `bytes` is
/// passed over: `ia-cli download --dry-run --joblog` wrote one up to 0.32.0 for
/// every file it would download, and a real run of that version wrote the
/// same entry for a file it found on disk, so it does not say whether the
/// file is on disk. A file is done when its state is `"ok"` or `"skipped"`;
/// a file with no state (only bare `"skipped"` entries) is not done.
///
/// An item is "fully downloaded" iff at least one entry exists for it in
/// `op` and every file is done. An entry with an empty `file` records a
/// failure of the whole item (its metadata could not be fetched, or no disk
/// had room); a later entry for one of the item's files supersedes it, since
/// a run writes file entries only after it got that far. An item that is not is entered again; a file
/// already on disk is then skipped by the local size and mtime check,
/// without a download, and recorded with `bytes`.
///
/// This means a successful re-run of a previously-failed item clears the
/// failure from the skip computation. A download run interrupted mid-item
/// writes no joblog entries (writes happen at item completion), so such
/// items are not mistakenly skipped.
///
/// Edge case: a different `--glob` between runs means we only know about
/// files we've seen. This is the same limitation per-file resume already
/// has.
pub fn items_fully_downloaded(
    entries: &[JoblogEntry],
    op: &str,
) -> std::collections::HashSet<String> {
    use std::collections::HashMap;

    // (item, file) -> latest entry that says whether the file is on disk
    let mut latest: HashMap<(&str, &str), Option<&JoblogEntry>> = HashMap::new();
    for entry in entries.iter().filter(|e| e.op == op) {
        if !entry.file.is_empty() {
            latest.remove(&(entry.item.as_str(), ""));
        }
        let slot = latest.entry((&entry.item, &entry.file)).or_insert(None);
        if !(entry.status == "skipped" && entry.bytes.is_none()) {
            *slot = Some(entry);
        }
    }

    // item -> every file done
    let mut per_item: HashMap<&str, bool> = HashMap::new();
    for ((item, _), state) in &latest {
        let done = state.is_some_and(|e| e.status == "ok" || e.status == "skipped");
        *per_item.entry(item).or_insert(true) &= done;
    }

    per_item
        .into_iter()
        .filter(|(_, all)| *all)
        .map(|(item, _)| item.to_string())
        .collect()
}

/// Get (item, file) pairs that succeeded, for auto-resume.
///
/// Scans entries filtered by `op`, keeps latest status per `(item, file)`,
/// returns pairs where latest status is `"ok"`. Used to skip already-uploaded
/// files when resuming a batch upload.
pub fn successful_files(
    entries: &[JoblogEntry],
    op: &str,
) -> std::collections::HashSet<(String, String)> {
    use std::collections::HashMap;

    let mut latest: HashMap<(String, String), &str> = HashMap::new();
    for entry in entries.iter().filter(|e| e.op == op) {
        latest.insert(
            (entry.item.clone(), entry.file.clone()),
            entry.status.as_str(),
        );
    }

    latest
        .into_iter()
        .filter(|(_, status)| *status == "ok")
        .map(|((item, file), _)| (item, file))
        .collect()
}

/// Summary statistics from a joblog.
#[derive(Debug, Default)]
pub struct JoblogSummary {
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub skipped: usize,
}

/// AI-specific summary statistics from a joblog.
#[derive(Debug, Default)]
pub struct AiSummary {
    /// Total AI analysis operations.
    pub items_analyzed: usize,
    /// Items that had changes applied successfully.
    pub items_with_changes: usize,
    /// Items that errored during AI processing.
    pub items_errored: usize,
    /// Items that were skipped.
    pub items_skipped: usize,
    /// Total number of field changes applied.
    pub changes_applied: usize,
    /// Total prompt tokens used.
    pub prompt_tokens: u64,
    /// Total completion tokens used.
    pub completion_tokens: u64,
    /// Number of undo operations performed.
    pub undos: usize,
    /// Number of changes reversed by undo.
    pub changes_reversed: usize,
}

/// Compute summary statistics from entries (raw count, no dedup).
pub fn summarize(entries: &[JoblogEntry]) -> JoblogSummary {
    let mut summary = JoblogSummary {
        total: entries.len(),
        ..Default::default()
    };
    for entry in entries {
        match entry.status.as_str() {
            "ok" => summary.succeeded += 1,
            "error" => summary.failed += 1,
            "skipped" => summary.skipped += 1,
            _ => {}
        }
    }
    summary
}

/// Compute deduplicated summary: only the latest status per (item, file).
///
/// If a file failed then succeeded on retry, it counts as succeeded.
/// Item-level errors (file == "") are superseded by any per-file success.
pub fn summarize_dedup(entries: &[JoblogEntry]) -> JoblogSummary {
    use std::collections::{HashMap, HashSet};

    let mut latest: HashMap<(String, String), &str> = HashMap::new();
    for entry in entries {
        latest.insert(
            (entry.item.clone(), entry.file.clone()),
            entry.status.as_str(),
        );
    }

    // Items that have any per-file success
    let items_with_success: HashSet<&str> = entries
        .iter()
        .filter(|e| e.status == "ok" && !e.file.is_empty())
        .map(|e| e.item.as_str())
        .collect();

    // Filter out item-level errors superseded by per-file successes
    let latest: HashMap<_, _> = latest
        .into_iter()
        .filter(|((item, file), status)| {
            !(file.is_empty() && *status == "error" && items_with_success.contains(item.as_str()))
        })
        .collect();

    let mut summary = JoblogSummary {
        total: latest.len(),
        ..Default::default()
    };
    for status in latest.values() {
        match *status {
            "ok" => summary.succeeded += 1,
            "error" => summary.failed += 1,
            "skipped" => summary.skipped += 1,
            _ => {}
        }
    }
    summary
}

/// Compute AI-specific summary statistics from entries.
///
/// Returns `None` if there are no AI entries in the joblog.
pub fn ai_summarize(entries: &[JoblogEntry]) -> Option<AiSummary> {
    let ai_entries: Vec<&JoblogEntry> = entries
        .iter()
        .filter(|e| e.op == "ai" || e.op == "ai-undo" || e.op == "ai-qa")
        .collect();

    if ai_entries.is_empty() {
        return None;
    }

    let mut summary = AiSummary::default();

    for entry in &ai_entries {
        match entry.op.as_str() {
            "ai" | "ai-qa" => match entry.status.as_str() {
                "ok" => {
                    summary.items_analyzed += 1;
                    if let Some(ref changes) = entry.changes {
                        if !changes.is_empty() {
                            summary.items_with_changes += 1;
                            summary.changes_applied += changes.len();
                        }
                    }
                    if let Some(ref tokens) = entry.tokens {
                        summary.prompt_tokens += tokens.prompt;
                        summary.completion_tokens += tokens.completion;
                    }
                }
                "error" => {
                    summary.items_errored += 1;
                    if let Some(ref tokens) = entry.tokens {
                        summary.prompt_tokens += tokens.prompt;
                        summary.completion_tokens += tokens.completion;
                    }
                }
                "skipped" => {
                    summary.items_skipped += 1;
                }
                _ => {}
            },
            "ai-undo" if entry.status == "ok" => {
                summary.undos += 1;
                if let Some(ref changes) = entry.changes {
                    summary.changes_reversed += changes.len();
                }
            }
            _ => {}
        }
    }

    Some(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_serializes_to_json() {
        let entry = JoblogEntry::new("download", "nasa", "photo.jpg").ok(4200000, 2100);
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"op\":\"download\""));
        assert!(json.contains("\"item\":\"nasa\""));
        assert!(json.contains("\"status\":\"ok\""));
        assert!(json.contains("\"bytes\":4200000"));
        // error and retries should not be present
        assert!(!json.contains("\"error\""));
        assert!(!json.contains("\"retries\""));
    }

    #[test]
    fn error_entry_includes_error_and_retries() {
        let entry = JoblogEntry::new("download", "nasa", "video.mp4").error("timeout after 12s", 5);
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"status\":\"error\""));
        assert!(json.contains("\"error\":\"timeout after 12s\""));
        assert!(json.contains("\"retries\":5"));
        // bytes and elapsed should not be present
        assert!(!json.contains("\"bytes\""));
        assert!(!json.contains("\"elapsed_ms\""));
    }

    #[test]
    fn skipped_entry_is_minimal() {
        let entry = JoblogEntry::new("download", "nasa", "thumb.jpg").skipped();
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"status\":\"skipped\""));
        assert!(!json.contains("\"bytes\""));
        assert!(!json.contains("\"error\""));
    }

    #[test]
    fn roundtrip_through_json() {
        let entry = JoblogEntry::new("download", "nasa", "photo.jpg").ok(100, 50);
        let json = serde_json::to_string(&entry).unwrap();
        let parsed: JoblogEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.op, "download");
        assert_eq!(parsed.item, "nasa");
        assert_eq!(parsed.file, "photo.jpg");
        assert_eq!(parsed.status, "ok");
        assert_eq!(parsed.bytes, Some(100));
    }

    #[test]
    fn write_and_read_joblog_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.jsonl");

        let writer = JoblogWriter::open(&path).unwrap();
        writer.write(&JoblogEntry::new("download", "nasa", "a.jpg").ok(100, 50));
        writer.write(&JoblogEntry::new("download", "nasa", "b.jpg").error("timeout", 3));
        writer.write(&JoblogEntry::new("download", "nasa", "c.jpg").skipped());

        let entries = read(&path).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].status, "ok");
        assert_eq!(entries[1].status, "error");
        assert_eq!(entries[2].status, "skipped");
    }

    #[test]
    fn failed_files_returns_latest_status() {
        let entries = vec![
            JoblogEntry::new("download", "nasa", "a.jpg").error("timeout", 3),
            JoblogEntry::new("download", "nasa", "a.jpg").ok(100, 50), // retry succeeded
            JoblogEntry::new("download", "nasa", "b.jpg").error("404", 0),
        ];

        let failed = failed_files(&entries);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0], ("nasa".to_string(), "b.jpg".to_string()));
    }

    #[test]
    fn summarize_counts_statuses() {
        let entries = vec![
            JoblogEntry::new("download", "nasa", "a.jpg").ok(100, 50),
            JoblogEntry::new("download", "nasa", "b.jpg").ok(200, 60),
            JoblogEntry::new("download", "nasa", "c.jpg").error("timeout", 3),
            JoblogEntry::new("download", "nasa", "d.jpg").skipped(),
        ];
        let summary = summarize(&entries);
        assert_eq!(summary.total, 4);
        assert_eq!(summary.succeeded, 2);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.skipped, 1);
    }

    #[test]
    fn read_handles_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.jsonl");
        std::fs::write(&path, "").unwrap();
        let entries = read(&path).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn read_skips_malformed_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.jsonl");
        let content = "{\"ts\":\"2026-02-20T15:30:00Z\",\"op\":\"download\",\"item\":\"nasa\",\"file\":\"a.jpg\",\"status\":\"ok\"}\nnot json\n{\"ts\":\"2026-02-20T15:30:01Z\",\"op\":\"download\",\"item\":\"nasa\",\"file\":\"b.jpg\",\"status\":\"ok\"}\n";
        std::fs::write(&path, content).unwrap();
        let entries = read(&path).unwrap();
        assert_eq!(entries.len(), 2);
    }

    // --- failed_items tests ---

    #[test]
    fn failed_items_empty() {
        assert!(failed_items(&[]).is_empty());
    }

    #[test]
    fn failed_items_all_succeeded() {
        let entries = vec![
            JoblogEntry::new("download", "item-a", "f1.jpg").ok(100, 50),
            JoblogEntry::new("download", "item-b", "f2.jpg").ok(200, 60),
        ];
        assert!(failed_items(&entries).is_empty());
    }

    #[test]
    fn failed_items_some_failed() {
        let entries = vec![
            JoblogEntry::new("download", "item-a", "f1.jpg").ok(100, 50),
            JoblogEntry::new("download", "item-b", "f1.jpg").error("timeout", 3),
            JoblogEntry::new("download", "item-c", "f1.jpg").error("404", 0),
        ];
        let failed = failed_items(&entries);
        assert_eq!(failed, vec!["item-b", "item-c"]);
    }

    #[test]
    fn failed_items_retry_succeeds() {
        let entries = vec![
            JoblogEntry::new("download", "item-a", "f1.jpg").error("timeout", 3),
            JoblogEntry::new("download", "item-a", "f1.jpg").ok(100, 50), // retry succeeded
            JoblogEntry::new("download", "item-b", "f1.jpg").error("404", 0),
        ];
        let failed = failed_items(&entries);
        assert_eq!(failed, vec!["item-b"]);
    }

    #[test]
    fn failed_items_mixed_files_per_item() {
        // item-a: one file ok, another error — item still counts as succeeded
        let entries = vec![
            JoblogEntry::new("download", "item-a", "f1.jpg").ok(100, 50),
            JoblogEntry::new("download", "item-a", "f2.jpg").error("timeout", 3),
            JoblogEntry::new("download", "item-b", "f1.jpg").error("404", 0),
        ];
        let failed = failed_items(&entries);
        assert_eq!(failed, vec!["item-b"]);
    }

    #[test]
    fn failed_items_skipped_only() {
        // items with only skipped entries are not "succeeded"
        let entries = vec![
            JoblogEntry::new("download", "item-a", "f1.jpg").skipped(),
            JoblogEntry::new("download", "item-b", "f1.jpg").ok(100, 50),
        ];
        let failed = failed_items(&entries);
        assert_eq!(failed, vec!["item-a"]);
    }

    #[test]
    fn failed_items_sorted_deduped() {
        let entries = vec![
            JoblogEntry::new("download", "zzz", "f1.jpg").error("err", 0),
            JoblogEntry::new("download", "aaa", "f1.jpg").error("err", 0),
            JoblogEntry::new("download", "aaa", "f2.jpg").error("err", 0),
        ];
        let failed = failed_items(&entries);
        assert_eq!(failed, vec!["aaa", "zzz"]);
    }

    // --- AI joblog extension tests ---

    #[test]
    fn ai_entry_serializes_with_changes_and_tokens() {
        let entry = JoblogEntry::new("ai", "nasa_photo", "").ai_ok(
            vec![
                JoblogChange {
                    field: "date".to_string(),
                    old: None,
                    new: serde_json::json!("1969-07-20"),
                },
                JoblogChange {
                    field: "title".to_string(),
                    old: Some(serde_json::json!("nasa photo")),
                    new: serde_json::json!("NASA Photo"),
                },
            ],
            Some(JoblogTokens {
                prompt: 1200,
                completion: 300,
            }),
            2100,
        );

        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"op\":\"ai\""));
        assert!(json.contains("\"status\":\"ok\""));
        assert!(json.contains("\"changes\""));
        assert!(json.contains("\"tokens\""));
        assert!(json.contains("\"date\""));
        assert!(json.contains("\"1969-07-20\""));
        assert!(json.contains("\"prompt\":1200"));
    }

    #[test]
    fn ai_error_entry_has_empty_changes() {
        let entry =
            JoblogEntry::new("ai", "bad_item", "").ai_error("metadata write failed: 403", 500);

        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"status\":\"error\""));
        assert!(json.contains("\"error\":\"metadata write failed: 403\""));
        assert!(json.contains("\"changes\":[]"));
        assert!(!json.contains("\"tokens\""));
    }

    #[test]
    fn ai_entry_roundtrip() {
        let entry = JoblogEntry::new("ai", "test_item", "").ai_ok(
            vec![JoblogChange {
                field: "title".to_string(),
                old: Some(serde_json::json!("old")),
                new: serde_json::json!("new"),
            }],
            Some(JoblogTokens {
                prompt: 500,
                completion: 100,
            }),
            1000,
        );

        let json = serde_json::to_string(&entry).unwrap();
        let parsed: JoblogEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.op, "ai");
        assert_eq!(parsed.item, "test_item");
        assert_eq!(parsed.status, "ok");
        let changes = parsed.changes.unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].field, "title");
        let tokens = parsed.tokens.unwrap();
        assert_eq!(tokens.prompt, 500);
        assert_eq!(tokens.completion, 100);
    }

    #[test]
    fn backward_compat_download_entry_has_no_ai_fields() {
        let entry = JoblogEntry::new("download", "nasa", "photo.jpg").ok(4200000, 2100);
        let json = serde_json::to_string(&entry).unwrap();
        assert!(!json.contains("\"changes\""));
        assert!(!json.contains("\"tokens\""));
    }

    #[test]
    fn backward_compat_parse_old_download_entries() {
        let old_json = r#"{"ts":"2026-02-20T15:30:00Z","op":"download","item":"nasa","file":"a.jpg","status":"ok","bytes":100,"elapsed_ms":50}"#;
        let entry: JoblogEntry = serde_json::from_str(old_json).unwrap();
        assert_eq!(entry.op, "download");
        assert_eq!(entry.item, "nasa");
        assert!(entry.changes.is_none());
        assert!(entry.tokens.is_none());
    }

    #[test]
    fn ai_entry_with_builder_methods() {
        let entry = JoblogEntry::new("ai", "test", "")
            .with_changes(vec![JoblogChange {
                field: "date".to_string(),
                old: None,
                new: serde_json::json!("2026-01-01"),
            }])
            .with_tokens(JoblogTokens {
                prompt: 800,
                completion: 200,
            });

        assert!(entry.changes.is_some());
        assert!(entry.tokens.is_some());
        assert_eq!(entry.changes.unwrap().len(), 1);
    }

    #[test]
    fn write_and_read_mixed_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.jsonl");

        let writer = JoblogWriter::open(&path).unwrap();
        writer.write(&JoblogEntry::new("download", "nasa", "a.jpg").ok(100, 50));
        writer.write(&JoblogEntry::new("ai", "nasa", "").ai_ok(
            vec![JoblogChange {
                field: "title".to_string(),
                old: Some(serde_json::json!("old")),
                new: serde_json::json!("new"),
            }],
            Some(JoblogTokens {
                prompt: 1000,
                completion: 200,
            }),
            1500,
        ));

        let entries = read(&path).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].op, "download");
        assert!(entries[0].changes.is_none());
        assert_eq!(entries[1].op, "ai");
        assert!(entries[1].changes.is_some());
    }

    // --- AI summary tests ---

    #[test]
    fn ai_summarize_returns_none_for_no_ai_entries() {
        let entries = vec![
            JoblogEntry::new("download", "nasa", "a.jpg").ok(100, 50),
            JoblogEntry::new("download", "nasa", "b.jpg").ok(200, 60),
        ];
        assert!(ai_summarize(&entries).is_none());
    }

    #[test]
    fn ai_summarize_returns_none_for_empty() {
        assert!(ai_summarize(&[]).is_none());
    }

    #[test]
    fn ai_summarize_counts_analyzed_and_changes() {
        let entries = vec![
            JoblogEntry::new("ai", "item1", "").ai_ok(
                vec![
                    JoblogChange {
                        field: "title".to_string(),
                        old: Some(serde_json::json!("old")),
                        new: serde_json::json!("New"),
                    },
                    JoblogChange {
                        field: "date".to_string(),
                        old: None,
                        new: serde_json::json!("2026-01-01"),
                    },
                ],
                Some(JoblogTokens {
                    prompt: 1000,
                    completion: 200,
                }),
                500,
            ),
            JoblogEntry::new("ai", "item2", "").ai_ok(
                vec![JoblogChange {
                    field: "title".to_string(),
                    old: Some(serde_json::json!("bad")),
                    new: serde_json::json!("Good"),
                }],
                Some(JoblogTokens {
                    prompt: 800,
                    completion: 150,
                }),
                400,
            ),
            // Item with no changes (ok but empty changes)
            JoblogEntry::new("ai", "item3", "").ai_ok(vec![], None, 100),
        ];

        let summary = ai_summarize(&entries).unwrap();
        assert_eq!(summary.items_analyzed, 3);
        assert_eq!(summary.items_with_changes, 2);
        assert_eq!(summary.changes_applied, 3);
        assert_eq!(summary.prompt_tokens, 1800);
        assert_eq!(summary.completion_tokens, 350);
        assert_eq!(summary.items_errored, 0);
        assert_eq!(summary.items_skipped, 0);
        assert_eq!(summary.undos, 0);
    }

    #[test]
    fn ai_summarize_counts_errors_and_skips() {
        let entries = vec![
            JoblogEntry::new("ai", "item1", "").ai_ok(
                vec![JoblogChange {
                    field: "title".to_string(),
                    old: None,
                    new: serde_json::json!("Title"),
                }],
                None,
                100,
            ),
            JoblogEntry::new("ai", "item2", "").ai_error("write failed", 200),
            JoblogEntry::new("ai", "item3", "").skipped(),
        ];

        let summary = ai_summarize(&entries).unwrap();
        assert_eq!(summary.items_analyzed, 1);
        assert_eq!(summary.items_errored, 1);
        assert_eq!(summary.items_skipped, 1);
    }

    #[test]
    fn ai_summarize_counts_undos() {
        let entries = vec![
            JoblogEntry::new("ai", "item1", "").ai_ok(
                vec![JoblogChange {
                    field: "title".to_string(),
                    old: Some(serde_json::json!("old")),
                    new: serde_json::json!("new"),
                }],
                Some(JoblogTokens {
                    prompt: 500,
                    completion: 100,
                }),
                100,
            ),
            JoblogEntry::new("ai-undo", "item1", "").ai_ok(
                vec![JoblogChange {
                    field: "title".to_string(),
                    old: Some(serde_json::json!("new")),
                    new: serde_json::json!("old"),
                }],
                None,
                50,
            ),
        ];

        let summary = ai_summarize(&entries).unwrap();
        assert_eq!(summary.items_analyzed, 1);
        assert_eq!(summary.changes_applied, 1);
        assert_eq!(summary.undos, 1);
        assert_eq!(summary.changes_reversed, 1);
        assert_eq!(summary.prompt_tokens, 500);
        assert_eq!(summary.completion_tokens, 100);
    }

    #[test]
    fn ai_summarize_ignores_download_entries() {
        let entries = vec![
            JoblogEntry::new("download", "nasa", "a.jpg").ok(100, 50),
            JoblogEntry::new("ai", "nasa", "").ai_ok(
                vec![JoblogChange {
                    field: "date".to_string(),
                    old: None,
                    new: serde_json::json!("1969-07-20"),
                }],
                Some(JoblogTokens {
                    prompt: 1200,
                    completion: 300,
                }),
                1500,
            ),
            JoblogEntry::new("download", "nasa", "b.jpg").ok(200, 60),
        ];

        let summary = ai_summarize(&entries).unwrap();
        assert_eq!(summary.items_analyzed, 1);
        assert_eq!(summary.changes_applied, 1);
        assert_eq!(summary.prompt_tokens, 1200);
    }

    // --- successful_files tests (upload auto-resume) ---

    #[test]
    fn successful_files_empty() {
        let set = successful_files(&[], "upload");
        assert!(set.is_empty());
    }

    #[test]
    fn successful_files_basic() {
        let entries = vec![
            JoblogEntry {
                ts: "2026-01-01T00:00:00Z".into(),
                op: "upload".into(),
                item: "item-1".into(),
                file: "file-a.txt".into(),
                status: "ok".into(),
                bytes: Some(100),
                elapsed_ms: Some(50),
                error: None,
                retries: None,
                changes: None,
                tokens: None,
                itemname: None,
                comment: None,
            },
            JoblogEntry {
                ts: "2026-01-01T00:00:01Z".into(),
                op: "upload".into(),
                item: "item-1".into(),
                file: "file-b.txt".into(),
                status: "error".into(),
                bytes: None,
                elapsed_ms: Some(10),
                error: Some("timeout".into()),
                retries: Some(3),
                changes: None,
                tokens: None,
                itemname: None,
                comment: None,
            },
            JoblogEntry {
                ts: "2026-01-01T00:00:02Z".into(),
                op: "upload".into(),
                item: "item-2".into(),
                file: "file-c.txt".into(),
                status: "skipped".into(),
                bytes: None,
                elapsed_ms: Some(5),
                error: None,
                retries: None,
                changes: None,
                tokens: None,
                itemname: None,
                comment: None,
            },
        ];
        let set = successful_files(&entries, "upload");
        assert_eq!(set.len(), 1);
        assert!(set.contains(&("item-1".into(), "file-a.txt".into())));
        assert!(!set.contains(&("item-1".into(), "file-b.txt".into())));
        assert!(!set.contains(&("item-2".into(), "file-c.txt".into())));
    }

    #[test]
    fn successful_files_latest_wins() {
        let entries = vec![
            // file-a: failed first, then succeeded → should be in set
            JoblogEntry {
                ts: "2026-01-01T00:00:00Z".into(),
                op: "upload".into(),
                item: "item-1".into(),
                file: "file-a.txt".into(),
                status: "error".into(),
                bytes: None,
                elapsed_ms: Some(10),
                error: Some("timeout".into()),
                retries: Some(1),
                changes: None,
                tokens: None,
                itemname: None,
                comment: None,
            },
            JoblogEntry {
                ts: "2026-01-01T00:00:01Z".into(),
                op: "upload".into(),
                item: "item-1".into(),
                file: "file-a.txt".into(),
                status: "ok".into(),
                bytes: Some(100),
                elapsed_ms: Some(50),
                error: None,
                retries: None,
                changes: None,
                tokens: None,
                itemname: None,
                comment: None,
            },
            // file-b: succeeded first, then failed → should NOT be in set
            JoblogEntry {
                ts: "2026-01-01T00:00:02Z".into(),
                op: "upload".into(),
                item: "item-1".into(),
                file: "file-b.txt".into(),
                status: "ok".into(),
                bytes: Some(200),
                elapsed_ms: Some(30),
                error: None,
                retries: None,
                changes: None,
                tokens: None,
                itemname: None,
                comment: None,
            },
            JoblogEntry {
                ts: "2026-01-01T00:00:03Z".into(),
                op: "upload".into(),
                item: "item-1".into(),
                file: "file-b.txt".into(),
                status: "error".into(),
                bytes: None,
                elapsed_ms: Some(10),
                error: Some("server error".into()),
                retries: Some(2),
                changes: None,
                tokens: None,
                itemname: None,
                comment: None,
            },
        ];
        let set = successful_files(&entries, "upload");
        assert!(set.contains(&("item-1".into(), "file-a.txt".into())));
        assert!(!set.contains(&("item-1".into(), "file-b.txt".into())));
    }

    #[test]
    fn successful_files_skipped_not_included() {
        let entries = vec![JoblogEntry {
            ts: "2026-01-01T00:00:00Z".into(),
            op: "upload".into(),
            item: "item-1".into(),
            file: "file-a.txt".into(),
            status: "skipped".into(),
            bytes: None,
            elapsed_ms: Some(5),
            error: None,
            retries: None,
            changes: None,
            tokens: None,
            itemname: None,
            comment: None,
        }];
        let set = successful_files(&entries, "upload");
        assert!(set.is_empty());
    }

    #[test]
    fn successful_files_filters_by_op() {
        let entries = vec![
            JoblogEntry {
                ts: "2026-01-01T00:00:00Z".into(),
                op: "download".into(),
                item: "item-1".into(),
                file: "file-a.txt".into(),
                status: "ok".into(),
                bytes: Some(100),
                elapsed_ms: Some(50),
                error: None,
                retries: None,
                changes: None,
                tokens: None,
                itemname: None,
                comment: None,
            },
            JoblogEntry {
                ts: "2026-01-01T00:00:01Z".into(),
                op: "upload".into(),
                item: "item-2".into(),
                file: "file-b.txt".into(),
                status: "ok".into(),
                bytes: Some(200),
                elapsed_ms: Some(30),
                error: None,
                retries: None,
                changes: None,
                tokens: None,
                itemname: None,
                comment: None,
            },
        ];
        let set = successful_files(&entries, "upload");
        assert!(!set.contains(&("item-1".into(), "file-a.txt".into())));
        assert!(set.contains(&("item-2".into(), "file-b.txt".into())));
    }

    // --- successful_items tests (item-level auto-resume) ---

    #[test]
    fn successful_items_empty() {
        let set = successful_items(&[], "ai-qa");
        assert!(set.is_empty());
    }

    #[test]
    fn successful_items_basic() {
        let entries = vec![
            JoblogEntry::new("ai-qa", "item1", "").ai_ok(vec![], None, 100),
            JoblogEntry::new("ai-qa", "item2", "").ai_error("timeout", 0),
            JoblogEntry::new("ai-qa", "item3", "").skipped(),
        ];
        let set = successful_items(&entries, "ai-qa");
        assert_eq!(set.len(), 1);
        assert!(set.contains("item1"));
        assert!(!set.contains("item2"));
        assert!(!set.contains("item3"));
    }

    #[test]
    fn successful_items_latest_wins() {
        let entries = vec![
            // error then ok → in set
            JoblogEntry::new("ai-qa", "item1", "").ai_error("timeout", 0),
            JoblogEntry::new("ai-qa", "item1", "").ai_ok(vec![], None, 100),
            // ok then error → NOT in set
            JoblogEntry::new("ai-qa", "item2", "").ai_ok(vec![], None, 100),
            JoblogEntry::new("ai-qa", "item2", "").ai_error("timeout", 0),
        ];
        let set = successful_items(&entries, "ai-qa");
        assert!(set.contains("item1"));
        assert!(!set.contains("item2"));
    }

    #[test]
    fn successful_items_filters_by_op() {
        let entries = vec![
            JoblogEntry::new("ai", "item1", "").ai_ok(vec![], None, 100),
            JoblogEntry::new("ai-qa", "item2", "").ai_ok(vec![], None, 100),
        ];
        let set = successful_items(&entries, "ai-qa");
        assert!(!set.contains("item1"));
        assert!(set.contains("item2"));
    }

    // --- items_fully_downloaded tests (download auto-resume) ---

    #[test]
    fn items_fully_downloaded_empty() {
        let set = items_fully_downloaded(&[], "download");
        assert!(set.is_empty());
    }

    #[test]
    fn items_fully_downloaded_all_ok() {
        let entries = vec![
            JoblogEntry::new("download", "item1", "a.txt").ok(100, 10),
            JoblogEntry::new("download", "item1", "b.txt").ok(200, 20),
        ];
        let set = items_fully_downloaded(&entries, "download");
        assert!(set.contains("item1"));
    }

    #[test]
    fn items_fully_downloaded_one_failure_blocks_item() {
        let entries = vec![
            JoblogEntry::new("download", "item1", "a.txt").ok(100, 10),
            JoblogEntry::new("download", "item1", "b.txt").error("503", 3),
        ];
        let set = items_fully_downloaded(&entries, "download");
        assert!(!set.contains("item1"));
    }

    #[test]
    fn items_fully_downloaded_skipped_on_disk_counts_as_complete() {
        let entries = vec![
            JoblogEntry::new("download", "item1", "a.txt").skipped_on_disk(3),
            JoblogEntry::new("download", "item1", "b.txt").ok(200, 20),
        ];
        let set = items_fully_downloaded(&entries, "download");
        assert!(set.contains("item1"));
    }

    /// `ia-cli download --dry-run --joblog` up to 0.32.0 wrote a bare `skipped`
    /// entry for every file it would download. Such an entry does not mark
    /// the file done, so the real run downloads it.
    #[test]
    fn items_fully_downloaded_bare_skipped_is_not_complete() {
        let line = r#"{"ts":"2026-11-30T22:56:45Z","op":"download","item":"item1","file":"a.txt","status":"skipped"}"#;
        let entry: JoblogEntry = serde_json::from_str(line).unwrap();
        let set = items_fully_downloaded(&[entry], "download");
        assert!(!set.contains("item1"));

        // Mixed with a file a real run downloaded: still not complete.
        let entries = vec![
            JoblogEntry::new("download", "item2", "a.txt").skipped(),
            JoblogEntry::new("download", "item2", "b.txt").ok(200, 20),
        ];
        let set = items_fully_downloaded(&entries, "download");
        assert!(!set.contains("item2"));
    }

    /// A bare `skipped` after an `ok` for the same file (a 0.32.0 dry run
    /// after a real run downloaded it) leaves the file done: the `ok` is the
    /// file's state.
    #[test]
    fn items_fully_downloaded_bare_skipped_after_ok_is_complete() {
        let entries = vec![
            JoblogEntry::new("download", "item1", "a.txt").ok(100, 10),
            JoblogEntry::new("download", "item1", "a.txt").skipped(),
        ];
        let set = items_fully_downloaded(&entries, "download");
        assert!(set.contains("item1"));

        // After an error, a bare `skipped` says nothing about the file:
        // the error still blocks.
        let entries = vec![
            JoblogEntry::new("download", "item2", "a.txt").ok(100, 10),
            JoblogEntry::new("download", "item2", "a.txt").error("503", 3),
            JoblogEntry::new("download", "item2", "a.txt").skipped(),
        ];
        let set = items_fully_downloaded(&entries, "download");
        assert!(!set.contains("item2"));
    }

    /// A failure of the whole item (empty `file`) blocks it until a later
    /// run writes entries for its files.
    #[test]
    fn items_fully_downloaded_item_failure_is_superseded_by_file_entries() {
        let entries = vec![
            JoblogEntry::new("download", "item1", "").error("metadata 503", 0),
            JoblogEntry::new("download", "item1", "a.txt").ok(100, 10),
            JoblogEntry::new("download", "item2", "a.txt").ok(100, 10),
            JoblogEntry::new("download", "item2", "").error("no disk has room", 0),
            JoblogEntry::new("download", "item3", "").error("metadata 503", 0),
        ];
        let set = items_fully_downloaded(&entries, "download");
        assert!(set.contains("item1"));
        assert!(!set.contains("item2"));
        assert!(!set.contains("item3"));
    }

    #[test]
    fn items_fully_downloaded_filters_by_op() {
        let entries = vec![
            JoblogEntry::new("upload", "item1", "a.txt").ok(100, 10),
            JoblogEntry::new("download", "item2", "a.txt").ok(100, 10),
        ];
        let set = items_fully_downloaded(&entries, "download");
        assert!(!set.contains("item1"));
        assert!(set.contains("item2"));
    }

    #[test]
    fn items_fully_downloaded_later_success_supersedes_failure() {
        // Run 1 errored on a.txt; run 2 re-downloaded it successfully.
        // The item should be skipped on resume.
        let entries = vec![
            JoblogEntry::new("download", "item1", "a.txt").error("503", 3),
            JoblogEntry::new("download", "item1", "b.txt").ok(200, 20),
            JoblogEntry::new("download", "item1", "a.txt").ok(100, 10),
        ];
        let set = items_fully_downloaded(&entries, "download");
        assert!(set.contains("item1"));
    }

    #[test]
    fn items_fully_downloaded_latest_error_still_blocks() {
        // Run 1 succeeded on a.txt; run 2 erred on a.txt. Item stays blocked.
        let entries = vec![
            JoblogEntry::new("download", "item1", "a.txt").ok(100, 10),
            JoblogEntry::new("download", "item1", "b.txt").ok(200, 20),
            JoblogEntry::new("download", "item1", "a.txt").error("503", 3),
        ];
        let set = items_fully_downloaded(&entries, "download");
        assert!(!set.contains("item1"));
    }

    #[test]
    fn ai_summarize_includes_qa_entries() {
        let entries = vec![
            JoblogEntry::new("ai-qa", "item1", "").ai_ok(
                vec![],
                Some(JoblogTokens {
                    prompt: 500,
                    completion: 100,
                }),
                200,
            ),
            JoblogEntry::new("ai-qa", "item2", "").ai_error("network error", 0),
            JoblogEntry::new("ai-qa", "item3", "").skipped(),
        ];
        let summary = ai_summarize(&entries).unwrap();
        assert_eq!(summary.items_analyzed, 1);
        assert_eq!(summary.items_with_changes, 0); // QA has empty changes
        assert_eq!(summary.items_errored, 1);
        assert_eq!(summary.items_skipped, 1);
        assert_eq!(summary.prompt_tokens, 500);
        assert_eq!(summary.completion_tokens, 100);
    }
}
